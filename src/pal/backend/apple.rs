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

use core::ffi::{c_char, c_int, c_void};
use core::ptr;

use crate::allocator::options::{mi_option_get, mi_option_t};
use crate::internal::{MI_DEBUG, MI_SECURE};
use crate::os::{_mi_os_has_overcommit, _mi_os_page_size_typed};
use crate::pal::contract::{self, mi_os_mem_config_t};
use crate::types::{mi_msecs_t, mi_process_info_t, mi_theap_t};

pub(crate) use lock::Lock;
pub use sys::c_wchar;
pub(crate) use sys::{EAGAIN, EFAULT, EINVAL, ENOMEM, EOVERFLOW};
pub(crate) use tls::Tls;

#[cfg(all(test, not(miri)))]
pub(crate) use posix::thread_exit_key;

/// What a spinlock waiter does between attempts.
#[cfg(miri)]
#[inline]
fn relax() {
    core::hint::spin_loop();
}

/// The `fd` argument of an anonymous `mmap` carries the VM tag on Darwin:
/// `VM_MAKE_TAG(id)` puts it in bits 24..31. Tags 1..99 are reserved by Apple
/// and the LLVM sanitizers; an out-of-range option falls back to 254.
pub(crate) fn mmap_tag_fd() -> c_int {
    let mut os_tag = mi_option_get(mi_option_t::mi_option_os_tag);
    if !(100..=255).contains(&os_tag) {
        os_tag = 254;
    }
    (os_tag as c_int) << 24
}

pub(crate) struct Os;

impl contract::Memory for Os {
    const FOREIGN_POINTERS: bool = true;
    const PAGEMAP_COMMIT_BY_DEFAULT: bool = true;

    unsafe fn mem_init(config: *mut mi_os_mem_config_t) {
        if config.is_null() {
            return;
        }
        // SAFETY: the caller keeps the nonnull `config` writable.
        unsafe {
            posix::mem_init_page_size(config);
            (*config).large_page_size = 0;
            (*config).has_overcommit = true;
            (*config).has_partial_free = true;
            (*config).has_virtual_reserve = true;
            (*config).has_transparent_huge_pages = false;
        }
    }

    unsafe fn alloc(
        hint_addr: *mut c_void,
        size: usize,
        try_alignment: usize,
        commit: bool,
        allow_large: bool,
        is_large: *mut bool,
        is_zero: *mut bool,
        addr: *mut *mut c_void,
    ) -> c_int {
        unsafe {
            crate::internal::mi_assert_internal!(
                size > 0 && size.is_multiple_of(_mi_os_page_size_typed().get())
            );
            crate::internal::mi_assert_internal!(commit || !allow_large);
            crate::internal::mi_assert_internal!(try_alignment > 0);
            if !is_zero.is_null() {
                *is_zero = true;
            }
            // macOS has no large pages to offer.
            if !is_large.is_null() {
                *is_large = false;
            }
            let protect_flags = if commit {
                sys::PROT_READ | sys::PROT_WRITE
            } else {
                sys::PROT_NONE
            };
            let mut flags = sys::MAP_PRIVATE | sys::MAP_ANONYMOUS;
            if _mi_os_has_overcommit() {
                flags |= sys::MAP_NORESERVE;
            }
            let p = posix::mmap_aligned(
                hint_addr,
                size,
                try_alignment,
                protect_flags,
                flags,
                mmap_tag_fd(),
            );
            if !addr.is_null() {
                *addr = p;
            }
            if p.is_null() { posix::last_errno() } else { 0 }
        }
    }

    unsafe fn free(addr: *mut c_void, size: usize) -> c_int {
        unsafe { posix::free(addr, size) }
    }

    unsafe fn commit(start: *mut c_void, size: usize, is_zero: *mut bool) -> c_int {
        unsafe { posix::commit(start, size, is_zero) }
    }

    unsafe fn decommit(start: *mut c_void, size: usize, needs_recommit: *mut bool) -> c_int {
        unsafe {
            // Darwin accounts these pages as reusable immediately, unlike MADV_DONTNEED.
            let mut err = posix::madvise(start, size, sys::MADV_FREE_REUSABLE);
            if err != 0 {
                err = posix::madvise(start, size, sys::MADV_DONTNEED);
            }
            if !needs_recommit.is_null() {
                if MI_DEBUG == 0 && MI_SECURE <= 2 {
                    *needs_recommit = false;
                } else {
                    *needs_recommit = true;
                    let _ = posix::mprotect(start, size, sys::PROT_NONE);
                }
            }
            err
        }
    }

    unsafe fn reset(start: *mut c_void, size: usize) -> c_int {
        unsafe { posix::reset(start, size) }
    }

    unsafe fn reuse(start: *mut c_void, size: usize) -> c_int {
        unsafe { posix::madvise(start, size, sys::MADV_FREE_REUSE) }
    }

    unsafe fn protect(start: *mut c_void, size: usize, protect: bool) -> c_int {
        unsafe { posix::protect(start, size, protect) }
    }

    /// macOS has no huge OS pages.
    unsafe fn alloc_huge_os_pages(
        _hint_addr: *mut c_void,
        _size: usize,
        _numa_node: c_int,
        is_zero: *mut bool,
        addr: *mut *mut c_void,
    ) -> c_int {
        unsafe {
            if !is_zero.is_null() {
                *is_zero = true;
            }
            if !addr.is_null() {
                *addr = ptr::null_mut();
            }
        }
        sys::ENOMEM
    }
}

impl contract::Threads for Os {
    unsafe fn exit_hook_install() {
        unsafe { posix::exit_hook_install() };
    }

    unsafe fn exit_hook_remove() {
        unsafe { posix::exit_hook_remove() };
    }

    unsafe fn exit_hook_arm(theap: *mut mi_theap_t) {
        unsafe { posix::exit_hook_arm(theap) };
    }

    fn yield_now() {
        posix::yield_now();
    }
}

impl contract::Services for Os {
    const RANDOM_BUF_DURING_HEAP_INIT: bool = false;

    fn abort() -> ! {
        // SAFETY: `abort` has no preconditions.
        unsafe { sys::abort() }
    }

    fn clock_now_ms() -> Option<mi_msecs_t> {
        posix::clock_now_ms()
    }

    unsafe fn random_buf(buf: *mut c_void, buf_len: usize) -> bool {
        if buf_len != 0 {
            unsafe { sys::arc4random_buf(buf, buf_len) };
        }
        true
    }

    unsafe fn out_stderr(msg: *const c_char) {
        unsafe { posix::out_stderr(msg) };
    }

    fn is_stdio_stream(stream: *mut c_void) -> bool {
        // SAFETY: reads libSystem's `FILE*` globals by value.
        stream == unsafe { sys::stdout } || stream == unsafe { sys::stderr }
    }

    unsafe fn getenv(name: *const c_char, result: *mut c_char, result_size: usize) -> bool {
        unsafe { posix::getenv(name, result, result_size) }
    }

    unsafe fn c_getenv(name: *const c_char) -> *const c_char {
        unsafe { sys::getenv(name) }
    }

    unsafe fn process_info(pinfo: *mut mi_process_info_t) {
        if pinfo.is_null() {
            return;
        }
        // SAFETY: the caller keeps the nonnull `pinfo` writable.
        unsafe {
            let Some(usage) = posix::process_info_rusage(pinfo) else {
                return;
            };
            // `mach_task_basic_info` is 48 bytes (`12 * u32`); `resident_size` (`u64`) is at bytes 8..16.
            let mut buf = [0u64; 6];
            let mut count = sys::MACH_TASK_BASIC_INFO_COUNT;
            if sys::task_info(
                sys::mach_task_self_,
                sys::MACH_TASK_BASIC_INFO,
                buf.as_mut_ptr().cast::<c_int>(),
                &raw mut count,
            ) == 0
            {
                (*pinfo).current_rss = buf[1] as usize;
            }
            // Darwin reports the peak resident size in bytes.
            (*pinfo).peak_rss = usage.ru_maxrss as usize;
        }
    }

    fn set_errno(err: c_int) {
        posix::set_errno(err);
    }

    unsafe fn realpath(name: *const c_char, resolved: *mut c_char) -> *mut c_char {
        unsafe { sys::realpath(name, resolved) }
    }

    fn path_max() -> isize {
        posix::path_max()
    }

    fn cxx_get_new_handler() -> *mut c_void {
        posix::cxx_get_new_handler()
    }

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
// `__attribute__((destructor))` so `dlclose` also runs and unregisters it.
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
            ptr::null_mut(),
            ptr::addr_of!(sys::__dso_handle).cast::<c_void>(),
        );
    }
}
