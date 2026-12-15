//! macOS: Darwin thread-specific data slots, `os_unfair_lock`, and libSystem
//! for everything else.

#[cfg(miri)]
#[path = "../lock/spin.rs"]
mod lock;
#[cfg(not(miri))]
#[path = "../lock/unfair.rs"]
mod lock;
#[path = "../posix.rs"]
mod posix;
#[path = "../sys/apple.rs"]
pub(crate) mod sys;
#[cfg(not(miri))]
#[path = "../tls/darwin_tsd.rs"]
mod tls;
#[cfg(miri)]
#[path = "../tls/std_tls.rs"]
mod tls;

use core::ffi::{CStr, c_int, c_void};
use core::ptr::NonNull;

use crate::pal::contract::{
    self, CommitOutcome, DecommitOutcome, OsAlloc, OsAllocRequest, OsError, OsMemConfig,
    PageAccess,
};
#[cfg(not(miri))]
use crate::pal::contract::ProcessInfo;
use crate::types::{ThreadHeap};

pub(crate) use lock::Lock;
#[cfg(any(
    test,
    mi_export_libc_aliases,
    mi_osx_interpose,
    mi_export_msvc_aliases
))]
pub(crate) use sys::{EINVAL, ENOMEM};
pub(crate) use tls::Tls;

#[cfg(all(test, not(miri)))]
pub(crate) use posix::thread_exit_key;

/// The `fd` argument of an anonymous `mmap` carries the VM tag on Darwin:
/// `VM_MAKE_TAG(id)` puts it in bits 24..31. Tags 1..99 are reserved by Apple
/// and the LLVM sanitizers; an out-of-range option falls back to 254.
pub(crate) const fn mmap_tag_fd(os_tag: i64) -> c_int {
    let tag = if os_tag >= 100 && os_tag <= 255 {
        os_tag as c_int
    } else {
        254
    };
    tag << 24
}

pub(crate) struct Os;

impl contract::Memory for Os {
    const FOREIGN_POINTERS: bool = true;
    const PAGEMAP_COMMIT_BY_DEFAULT: bool = true;

    fn mem_init(config: &mut OsMemConfig, _allow_thp: bool) {
        posix::mem_init_page_size(config);
        config.large_page_size = 0;
        config.has_overcommit = true;
        config.has_partial_free = true;
        config.has_virtual_reserve = true;
        config.has_transparent_huge_pages = false;
    }

    unsafe fn alloc(req: OsAllocRequest) -> Result<OsAlloc, OsError> {
        let protect_flags = match req.commit {
            crate::pal::CommitMode::Commit => sys::PROT_READ | sys::PROT_WRITE,
            crate::pal::CommitMode::ReserveOnly => sys::PROT_NONE,
        };
        let mut flags = sys::MAP_PRIVATE | sys::MAP_ANONYMOUS;
        if req.overcommit {
            flags |= sys::MAP_NORESERVE;
        }
        let ptr = unsafe {
            posix::mmap_anonymous(
                req.hint,
                req.size.get(),
                protect_flags,
                flags,
                mmap_tag_fd(req.os_tag),
            )
        }?;
        // macOS has no large pages to offer.
        Ok(OsAlloc {
            ptr,
            is_large: false,
            is_zero: true,
        })
    }

    unsafe fn free(addr: NonNull<u8>, size: usize) -> Result<(), OsError> {
        unsafe { posix::free(addr, size) }
    }

    unsafe fn commit(start: NonNull<u8>, size: usize) -> Result<CommitOutcome, OsError> {
        unsafe { posix::commit(start, size) }
    }

    unsafe fn decommit(start: NonNull<u8>, size: usize) -> Result<DecommitOutcome, OsError> {
        unsafe {
            // Darwin accounts these pages as reusable immediately, unlike MADV_DONTNEED.
            let res = posix::madvise(start, size, sys::MADV_FREE_REUSABLE)
                .or_else(|_| posix::madvise(start, size, sys::MADV_DONTNEED));
            posix::finish_decommit(start, size, res)
        }
    }

    unsafe fn reset(start: NonNull<u8>, size: usize) -> Result<(), OsError> {
        unsafe { posix::reset(start, size) }
    }

    unsafe fn reuse(start: NonNull<u8>, size: usize) -> Result<(), OsError> {
        unsafe { posix::madvise(start, size, sys::MADV_FREE_REUSE) }
    }

    unsafe fn protect(start: NonNull<u8>, size: usize, access: PageAccess) -> Result<(), OsError> {
        unsafe { posix::protect(start, size, access) }
    }
}

impl contract::Threads for Os {
    unsafe fn exit_hook_install() {
        unsafe { posix::exit_hook_install() };
    }

    #[cfg(not(miri))]
    unsafe fn exit_hook_remove() {
        unsafe { posix::exit_hook_remove() };
    }

    unsafe fn exit_hook_arm(theap: Option<NonNull<ThreadHeap>>) {
        unsafe { posix::exit_hook_arm(theap) };
    }

    fn yield_now() {
        posix::yield_now();
    }
}

impl contract::Services for Os {
    type IrqState = ();

    const RANDOM_BUF_DURING_HEAP_INIT: bool = false;

    fn abort() -> ! {
        // SAFETY: `abort` has no preconditions.
        unsafe { sys::abort() }
    }

    fn clock_now_ms() -> Option<i64> {
        posix::clock_now_ms()
    }

    fn random_buf(buf: &mut [u8]) -> bool {
        if !buf.is_empty() {
            // SAFETY: `buf` is writable for `buf.len()` bytes.
            unsafe { sys::arc4random_buf(buf.as_mut_ptr().cast::<c_void>(), buf.len()) };
        }
        true
    }

    fn write_stderr(msg: &[u8]) {
        posix::write_stderr(msg);
    }

    fn getenv(name: &CStr, result: &mut [u8]) -> Option<usize> {
        posix::getenv(name, result)
    }

    #[cfg(not(miri))]
    fn process_info(pinfo: &mut ProcessInfo) {
        let Some(usage) = posix::process_info_rusage(pinfo) else {
            return;
        };
        let mut info = sys::mach_task_basic_info::default();
        let mut count = sys::MACH_TASK_BASIC_INFO_COUNT;
        // SAFETY: `info` has the exact layout and count for `MACH_TASK_BASIC_INFO`.
        if unsafe {
            sys::task_info(
                sys::mach_task_self_,
                sys::MACH_TASK_BASIC_INFO,
                (&raw mut info).cast::<c_int>(),
                &raw mut count,
            )
        } == 0
        {
            pinfo.current_rss = info.resident_size as usize;
        }
        // Darwin reports the peak resident size in bytes.
        pinfo.peak_rss = usage.ru_maxrss as usize;
    }

    #[cfg(any(test, mi_export_libc_aliases, mi_osx_interpose))]
    fn get_errno() -> c_int {
        posix::last_errno()
    }

    #[cfg(any(
        test,
        mi_export_libc_aliases,
        mi_osx_interpose,
        mi_export_msvc_aliases
    ))]
    fn set_errno(err: c_int) {
        posix::set_errno(err);
    }

    fn register_fork_handlers(
        prepare: extern "C" fn(),
        parent: extern "C" fn(),
        child: extern "C" fn(),
    ) {
        // SAFETY: the handlers are plain functions that live for the whole process.
        let _ = unsafe { sys::pthread_atfork(Some(prepare), Some(parent), Some(child)) };
    }

    #[inline(always)]
    fn irq_enter() {}

    #[inline(always)]
    unsafe fn irq_exit(_state: ()) {}
}

// The loader runs the allocator's process hooks through this section. Mach-O
// has no terminator section that runs at exit, so teardown is registered with
// `__cxa_atexit` and `&__dso_handle`, as clang does for
// `__attribute__((destructor))`. Unloading a `cdylib` with `dlclose` before
// `fork` is unsupported because libSystem's `pthread_atfork` does not
// unregister handlers on image unload.
#[cfg(not(miri))]
#[used]
#[unsafe(link_section = "__DATA,__mod_init_func,mod_init_funcs")]
// This loader section must contain only function pointers, without ASan global redzones.
#[cfg_attr(mi_sanitizer_runtime, sanitize(address = "off"))]
pub(crate) static PROCESS_ATTACH: unsafe extern "C" fn() = process_attach;

#[cfg(not(miri))]
unsafe extern "C" fn process_attach() {
    extern "C" fn detach(_arg: *mut c_void) {
        // SAFETY: libc runs `__cxa_atexit` handlers once, during image unload or process exit.
        unsafe { crate::pal::mi_process_detach() }
    }
    // SAFETY: the loader runs this constructor once, before `main`, and `__dso_handle`
    // identifies this Mach-O image.
    unsafe {
        crate::pal::mi_process_attach();
        let _ = sys::__cxa_atexit(
            detach,
            core::ptr::null_mut(),
            (&raw const sys::__dso_handle).cast::<c_void>(),
        );
    }
}
