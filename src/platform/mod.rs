//! Primitive OS / platform layer declarations and inline helpers
//!
//! Mechanical translation of:
//! - `include/mimalloc/prim.h`
//! - `src/prim/osx/prim.c`

// Retains platform primitive declarations and compile-time knobs that are
// active only on selected operating systems.
#![allow(dead_code, non_camel_case_types, non_upper_case_globals)]

pub(crate) mod os;

#[cfg(target_os = "emscripten")]
pub mod emscripten;
#[cfg(mi_osx_interpose)]
mod macos;
#[cfg(all(not(windows), not(target_os = "emscripten"), not(target_os = "wasi")))]
pub mod unix;
#[cfg(target_os = "wasi")]
pub mod wasi;
#[cfg(windows)]
pub mod windows;

use core::ffi::{c_char, c_int};
use core::ptr;

#[cfg(any(miri, not(all(target_os = "linux", target_arch = "x86_64"))))]
use crate::allocator::init::_mi_theap_empty;
pub(crate) use crate::pal::_mi_prim_thread_id;
#[cfg(target_os = "emscripten")]
pub(crate) use crate::types::mi_msecs_t;
pub(crate) use crate::types::mi_process_info_t;
use crate::types::mi_theap_t;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct mi_os_mem_config_t {
    pub page_size: usize,
    pub large_page_size: usize,
    pub alloc_granularity: usize,
    pub physical_memory_in_kib: usize,
    pub virtual_address_bits: usize,
    pub has_overcommit: bool,
    pub has_partial_free: bool,
    pub has_virtual_reserve: bool,
    pub has_transparent_huge_pages: bool,
}

// Publishes `err` to the calling thread's errno slot; a no-op on targets
// without a supported errno accessor.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn mi_set_errno(err: c_int) {
    // SAFETY: this declaration matches the Linux/Android libc ABI.
    unsafe extern "C" {
        fn __errno_location() -> *mut c_int;
    }
    // SAFETY: `__errno_location` returns this thread's writable errno slot.
    unsafe { *__errno_location() = err };
}

#[cfg(target_vendor = "apple")]
pub(crate) fn mi_set_errno(err: c_int) {
    // SAFETY: this declaration matches the Apple libc ABI.
    unsafe extern "C" {
        fn __error() -> *mut c_int;
    }
    // SAFETY: `__error` returns this thread's writable errno slot.
    unsafe { *__error() = err };
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
pub(crate) fn mi_set_errno(_err: c_int) {}

#[cfg(target_os = "emscripten")]
pub(crate) use emscripten::{
    _mi_prim_alloc, _mi_prim_alloc_huge_os_pages, _mi_prim_commit, _mi_prim_decommit,
    _mi_prim_free, _mi_prim_getenv, _mi_prim_mem_init, _mi_prim_numa_node,
    _mi_prim_numa_node_count, _mi_prim_out_stderr, _mi_prim_process_info, _mi_prim_protect,
    _mi_prim_reset, _mi_prim_reuse, _mi_prim_thread_associate_default_theap,
    _mi_prim_thread_done_auto_done, _mi_prim_thread_init_auto_done,
    _mi_prim_thread_is_in_threadpool, _mi_prim_thread_yield,
};
#[cfg(all(not(windows), not(target_os = "emscripten"), not(target_os = "wasi")))]
pub(crate) use unix::{
    _mi_prim_alloc, _mi_prim_alloc_huge_os_pages, _mi_prim_clock_now, _mi_prim_commit,
    _mi_prim_decommit, _mi_prim_free, _mi_prim_getenv, _mi_prim_mem_init, _mi_prim_numa_node,
    _mi_prim_numa_node_count, _mi_prim_out_stderr, _mi_prim_process_info, _mi_prim_protect,
    _mi_prim_reset, _mi_prim_reuse, _mi_prim_thread_associate_default_theap,
    _mi_prim_thread_done_auto_done, _mi_prim_thread_init_auto_done,
    _mi_prim_thread_is_in_threadpool, _mi_prim_thread_yield,
};
// Miri does not register fork handlers, and macOS interpose uses libmalloc's
// zone introspection fork callbacks (see `_mi_auto_process_init`).
#[cfg(all(
    not(miri),
    not(windows),
    not(target_os = "emscripten"),
    not(target_os = "wasi"),
    not(mi_osx_interpose)
))]
pub(crate) use unix::_mi_prim_register_fork_handlers;
#[cfg(target_os = "wasi")]
pub(crate) use wasi::{
    _mi_prim_alloc, _mi_prim_alloc_huge_os_pages, _mi_prim_commit, _mi_prim_decommit,
    _mi_prim_free, _mi_prim_getenv, _mi_prim_mem_init, _mi_prim_numa_node,
    _mi_prim_numa_node_count, _mi_prim_out_stderr, _mi_prim_process_info, _mi_prim_protect,
    _mi_prim_reset, _mi_prim_reuse, _mi_prim_thread_associate_default_theap,
    _mi_prim_thread_done_auto_done, _mi_prim_thread_init_auto_done,
    _mi_prim_thread_is_in_threadpool, _mi_prim_thread_yield,
};
#[cfg(windows)]
pub(crate) use windows::{
    _mi_prim_alloc, _mi_prim_alloc_huge_os_pages, _mi_prim_commit, _mi_prim_decommit,
    _mi_prim_free, _mi_prim_getenv, _mi_prim_mem_init, _mi_prim_numa_node,
    _mi_prim_numa_node_count, _mi_prim_out_stderr, _mi_prim_process_info, _mi_prim_protect,
    _mi_prim_reset, _mi_prim_reuse, _mi_prim_thread_associate_default_theap,
    _mi_prim_thread_done_auto_done, _mi_prim_thread_init_auto_done,
    _mi_prim_thread_is_in_threadpool, _mi_prim_thread_yield,
};

/// Returns the stable address of the statically initialized empty thread-heap
/// sentinel. The raw pointer is non-owning and grants no dereference rights.
#[inline]
pub fn __mi_theap_empty() -> *mut mi_theap_t {
    #[cfg(all(not(miri), target_os = "linux", target_arch = "x86_64"))]
    {
        let empty: *mut mi_theap_t;
        unsafe {
            core::arch::asm!(
                "lea {empty}, [rip + _mi_theap_empty]",
                empty = lateout(reg) empty,
                options(nostack, preserves_flags)
            );
        }
        empty
    }
    #[cfg(any(miri, not(all(target_os = "linux", target_arch = "x86_64"))))]
    core::ptr::addr_of_mut!(_mi_theap_empty)
}

/// # Safety
///
/// Must be called only by the process attach constructor or equivalent process
/// initialization path.
#[inline(never)]
pub unsafe extern "C" fn mi_process_attach() {
    unsafe { crate::internal::_mi_auto_process_init() }
}

/// # Safety
///
/// Must be called only by the process detach destructor or equivalent process
/// teardown path.
#[inline(never)]
pub unsafe extern "C" fn mi_process_detach() {
    unsafe { crate::internal::_mi_auto_process_done() }
}

#[cfg(all(target_family = "unix", not(miri)))]
#[used]
#[cfg_attr(
    target_vendor = "apple",
    unsafe(link_section = "__DATA,__mod_init_func,mod_init_funcs")
)]
#[cfg_attr(not(target_vendor = "apple"), unsafe(link_section = ".init_array"))]
// This loader section must contain only function pointers, without ASan global redzones.
#[cfg_attr(
    all(mi_sanitizer_runtime, target_vendor = "apple"),
    sanitize(address = "off")
)]
pub(crate) static _MI_PROCESS_ATTACH_CTOR: unsafe extern "C" fn() = {
    #[cfg(target_vendor = "apple")]
    {
        mi_process_attach_darwin
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        mi_process_attach
    }
};

/// Mach-O has no terminator section that runs at exit, so register process
/// teardown with `__cxa_atexit` and `&__dso_handle`, as clang does for
/// `__attribute__((destructor))` so `dlclose` also runs and unregisters it.
#[cfg(all(target_vendor = "apple", not(miri)))]
unsafe extern "C" fn mi_process_attach_darwin() {
    unsafe extern "C" {
        static __dso_handle: u8;
        fn __cxa_atexit(
            function: extern "C" fn(*mut core::ffi::c_void),
            arg: *mut core::ffi::c_void,
            dso_handle: *const core::ffi::c_void,
        ) -> c_int;
    }
    extern "C" fn detach(_arg: *mut core::ffi::c_void) {
        // SAFETY: libc runs `__cxa_atexit` handlers once, during image unload or process exit.
        unsafe { mi_process_detach() }
    }
    // SAFETY: the loader runs this constructor once, before `main`, and `__dso_handle`
    // identifies this Mach-O image.
    unsafe {
        mi_process_attach();
        let _ = __cxa_atexit(
            detach,
            ptr::null_mut(),
            ptr::addr_of!(__dso_handle).cast::<core::ffi::c_void>(),
        );
    }
}

#[cfg(all(target_family = "unix", not(target_vendor = "apple"), not(miri)))]
#[used]
#[unsafe(link_section = ".fini_array")]
pub(crate) static _MI_PROCESS_DETACH_DTOR: unsafe extern "C" fn() = mi_process_detach;

#[cfg(mi_c_malloc_fast)]
core::arch::global_asm!(
    ".hidden _mi_is_redirected",
    ".type _mi_is_redirected,@function",
    "_mi_is_redirected:",
    "xor eax,eax",
    "ret",
    ".size _mi_is_redirected, .-_mi_is_redirected",
);

#[cfg(mi_c_malloc_fast)]
unsafe extern "C" {
    pub(crate) fn _mi_is_redirected() -> bool;
}

/// # Safety
///
/// Must be called only from allocator initialization paths that need to query
/// whether malloc symbols are redirected.
#[cfg(not(mi_c_malloc_fast))]
#[inline(never)]
pub unsafe extern "C" fn _mi_is_redirected() -> bool {
    false
}

#[inline(never)]
pub(crate) unsafe extern "C" fn _mi_allocator_init(message: *mut *const c_char) -> bool {
    if !message.is_null() {
        unsafe { *message = ptr::null() };
    }
    true
}

#[cfg(mi_c_malloc_fast)]
core::arch::global_asm!(
    ".hidden _mi_allocator_done",
    ".type _mi_allocator_done,@function",
    "_mi_allocator_done:",
    "ret",
    ".size _mi_allocator_done, .-_mi_allocator_done",
);

#[cfg(mi_c_malloc_fast)]
unsafe extern "C" {
    pub(crate) fn _mi_allocator_done();
}

#[cfg(not(mi_c_malloc_fast))]
#[inline(never)]
pub(crate) unsafe extern "C" fn _mi_allocator_done() {}

#[cfg(test)]
mod tests {
    #[cfg(all(target_os = "macos", not(miri)))]
    #[test]
    fn darwin_process_constructor_initializes_allocator() {
        assert!(!crate::internal::_mi_preloading());
    }

    #[cfg(all(target_vendor = "apple", not(miri)))]
    #[test]
    fn darwin_process_constructor_registers_teardown() {
        assert_eq!(
            super::_MI_PROCESS_ATTACH_CTOR as usize,
            super::mi_process_attach_darwin as *const () as usize
        );
    }

    #[cfg(all(target_family = "unix", not(target_vendor = "apple"), not(miri)))]
    #[test]
    fn elf_process_lifecycle_hooks_are_registered() {
        assert_eq!(
            super::_MI_PROCESS_ATTACH_CTOR as usize,
            super::mi_process_attach as *const () as usize
        );
        assert_eq!(
            super::_MI_PROCESS_DETACH_DTOR as usize,
            super::mi_process_detach as *const () as usize
        );
    }
}
