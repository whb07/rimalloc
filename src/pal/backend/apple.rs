//! macOS: Darwin thread-specific data slots, `os_unfair_lock`, and libSystem
//! for everything else.

#[cfg(not(miri))]
#[path = "../lock/unfair.rs"]
mod lock;
#[cfg(miri)]
#[path = "../miri_memory.rs"]
mod miri_memory;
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

#[cfg(not(miri))]
use core::ffi::c_void;
use core::ffi::{CStr, c_int};
#[cfg(not(miri))]
use core::ptr::NonNull;

use crate::pal::contract;
#[cfg(not(miri))]
use crate::pal::contract::{
    CommitOutcome, DecommitOutcome, MemConfig, OsAlloc, OsAllocRequest, OsError, PageAccess,
    ProcessInfo,
};
#[cfg(miri)]
use crate::pal::parts::SpinLock;

#[cfg(any(test, rimalloc_errno))]
pub(crate) use sys::{EINVAL, ENOMEM};

#[cfg(any(test, rimalloc_errno_get))]
#[inline(always)]
pub(crate) fn get_errno() -> c_int {
    posix::last_errno()
}

#[cfg(any(test, rimalloc_errno))]
#[inline(always)]
pub(crate) fn set_errno(err: c_int) {
    posix::set_errno(err);
}

#[cfg(all(test, not(miri)))]
pub(crate) use posix::thread_exit_key;

pub(crate) struct HostPal;

// SAFETY: composes Darwin TSD TLS, POSIX/Miri memory, os_unfair_lock (SpinLock
// under Miri), POSIX threads, and libSystem services.
unsafe impl contract::Pal for HostPal {
    type Tls = tls::Tls;
    type Memory = Os;
    #[cfg(not(miri))]
    type Lock = lock::Lock;
    #[cfg(miri)]
    type Lock = SpinLock<Os>;
    type Threads = Os;
    type Services = Os;
    const SIMD_ZERO: bool = true;
}

/// The `fd` argument of an anonymous `mmap` carries the VM tag on Darwin:
/// `VM_MAKE_TAG(id)` puts it in bits 24..31. Tags 1..99 are reserved by Apple
/// and the LLVM sanitizers; an out-of-range option falls back to 254.
#[cfg(not(miri))]
pub(crate) const fn mmap_tag_fd(os_tag: i64) -> c_int {
    let tag = if os_tag >= 100 && os_tag <= 255 {
        os_tag as c_int
    } else {
        254
    };
    tag << 24
}

pub(crate) struct Os;

#[cfg(not(miri))]
// SAFETY: anonymous `mmap` returns exclusively owned, page-aligned, zeroed
// memory; `free`/`decommit`/`reset`/`protect` preserve `errno` and never unwind.
unsafe impl contract::Memory for Os {
    const OS_ALLOC_AVAILABLE: bool = true;
    const HAS_VIRTUAL_RESERVE: bool = true;
    const SUPPORTS_ALIGNED_HINT: bool = true;
    const FOREIGN_POINTERS: bool = true;
    const ADDRESS_BASE: bool = false;
    const PAGEMAP_COMMIT_BY_DEFAULT: bool = true;

    fn mem_config() -> MemConfig {
        posix::mem_init_config()
    }

    unsafe fn alloc(req: OsAllocRequest) -> Result<OsAlloc, OsError> {
        let protect_flags = posix::commit_prot(req.commit);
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

// SAFETY: Darwin libSystem services never allocate from this allocator or unwind.
unsafe impl contract::Services for Os {
    const RANDOM_BUF_DURING_HEAP_INIT: bool = false;

    fn abort() -> ! {
        // SAFETY: `abort` has no preconditions.
        unsafe { sys::abort() }
    }

    fn clock_now_ms() -> Option<i64> {
        posix::clock_now_ms(sys::CLOCK_MONOTONIC)
    }

    // Miri has no `arc4random_buf` on macOS; the core then seeds itself weakly.
    #[cfg(not(miri))]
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

    fn getenv(name: &CStr, result: &mut [u8]) -> Result<Option<usize>, ()> {
        // SAFETY: `issetugid` takes no arguments, never allocates, and never
        // modifies `errno`.
        #[cfg(not(miri))]
        if unsafe { sys::issetugid() != 0 } {
            return Ok(None);
        }
        posix::getenv(name, result)
    }

    #[cfg(not(miri))]
    fn process_info(mut pinfo: ProcessInfo) -> ProcessInfo {
        let Some(usage) = posix::process_info_rusage(&mut pinfo) else {
            return pinfo;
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
        pinfo
    }

    const HAS_FORK: bool = true;

    #[cfg(not(rimalloc_osx_interpose))]
    fn register_fork_handlers(
        prepare: extern "C" fn(),
        parent: extern "C" fn(),
        child: extern "C" fn(),
    ) {
        // SAFETY: the handlers are plain functions that live for the whole process.
        let _ = unsafe { sys::pthread_atfork(Some(prepare), Some(parent), Some(child)) };
    }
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
#[cfg_attr(rimalloc_sanitizer_runtime, sanitize(address = "off"))]
pub(crate) static PROCESS_ATTACH: unsafe extern "C" fn() = process_attach;

#[cfg(not(miri))]
unsafe extern "C" fn process_attach() {
    extern "C" fn detach(_arg: *mut c_void) {
        // SAFETY: libc runs `__cxa_atexit` handlers once, during image unload or process exit.
        unsafe { crate::pal::process_detach() }
    }
    // SAFETY: the loader runs this constructor once, before `main`, and `__dso_handle`
    // identifies this Mach-O image.
    unsafe {
        crate::pal::process_attach();
        let _ = sys::__cxa_atexit(
            detach,
            core::ptr::null_mut(),
            (&raw const sys::__dso_handle).cast::<c_void>(),
        );
    }
}
