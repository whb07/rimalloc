//! Hidden Rust entry points for the macOS malloc-zone shim in
//! `src/macos_interpose.c`.
//!
//! libmalloc and dyld hand the shim pointers owned by every zone in the
//! process. These calls classify ownership with one checked page-map lookup
//! and leave foreign pointers for the shim to return to libmalloc.

use core::ffi::{c_int, c_void};

#[unsafe(no_mangle)]
pub extern "C" fn __rimalloc_macos_malloc(size: usize) -> *mut c_void {
    let p = crate::allocator::alloc::mi_malloc(size);
    if p.is_null() {
        crate::pal::set_errno(crate::pal::ENOMEM);
    }
    p
}

#[unsafe(no_mangle)]
pub extern "C" fn __rimalloc_macos_zalloc(size: usize) -> *mut c_void {
    let p = crate::allocator::alloc::mi_zalloc(size);
    if p.is_null() {
        crate::pal::set_errno(crate::pal::ENOMEM);
    }
    p
}

/// # Safety
/// `p` may be null or a live allocation owned by this allocator.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __rimalloc_macos_realloc(p: *mut c_void, size: usize) -> *mut c_void {
    let newp = unsafe { crate::allocator::alloc::mi_realloc(p, size) };
    if newp.is_null() {
        crate::pal::set_errno(crate::pal::ENOMEM);
    }
    newp
}

/// Frees `p` and returns true when this allocator owns it; returns false and
/// leaves `p` untouched otherwise.
///
/// # Safety
/// `p` may be null or arbitrary. A pointer owned by this allocator must be a
/// live allocation that is not concurrently freed or reallocated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __rimalloc_macos_free_owned(p: *mut c_void) -> bool {
    unsafe { crate::allocator::free::mi_free_if_owned(p) }
}

/// # Safety
/// `p` may be null or a live allocation owned by this allocator.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __rimalloc_macos_free(p: *mut c_void) {
    unsafe { crate::allocator::free::mi_free(p) }
}

/// # Safety
/// Returned memory must be released through this allocator.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __rimalloc_macos_valloc(size: usize) -> *mut c_void {
    unsafe { crate::raw::posix::mi_valloc(size) }
}

/// # Safety
/// `p` must be valid for writing one pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __rimalloc_macos_posix_memalign(
    p: *mut *mut c_void,
    alignment: usize,
    size: usize,
) -> c_int {
    unsafe { crate::raw::posix::mi_posix_memalign(p, alignment, size) }
}

/// # Safety
/// `alignment` must be valid for aligned allocation.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __rimalloc_macos_malloc_aligned(
    size: usize,
    alignment: usize,
) -> *mut c_void {
    unsafe { crate::raw::posix::mi_memalign(alignment, size) }
}

#[unsafe(no_mangle)]
pub extern "C" fn __rimalloc_macos_good_size(size: usize) -> usize {
    crate::allocator::page::bins::mi_good_size(size)
}

/// Returns the usable size of the allocation that starts at `p`, or 0 when
/// this allocator did not return `p`, as `malloc_size` and a zone's `size`
/// callback require.
///
/// # Safety
/// `p` may be null or arbitrary.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __rimalloc_macos_size(p: *const c_void) -> usize {
    unsafe { crate::allocator::free::mi_allocation_size(p) }
}

/// Returns true when `p` points to an allocation owned by this allocator
/// (including zero-usable-size guarded allocations), and false for foreign
/// pointers, page metadata, or invalid offsets.
///
/// # Safety
/// `p` may be null or arbitrary.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __rimalloc_macos_owns(p: *const c_void) -> bool {
    unsafe { crate::allocator::free::mi_allocation_is_owned(p) }
}

/// # Safety
/// Must not race with allocator teardown.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __rimalloc_macos_collect(force: bool) {
    unsafe { crate::allocator::thread_heap::mi_collect(force) }
}

/// # Safety
/// `p` may be null or arbitrary.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __rimalloc_macos_in_heap_region(p: *const c_void) -> bool {
    unsafe { crate::allocator::page_map::lookup::mi_is_in_heap_region(p) }
}

/// # Safety
/// Must not race with allocator teardown.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __rimalloc_macos_stats_print() {
    crate::allocator::stats::mi_subproc_stats_print()
}

/// # Safety
/// Called from the Mach-O process constructor.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __rimalloc_macos_process_init() {
    unsafe { crate::allocator::init::mi_process_init() }
}

/// Quiesces allocator locks for libmalloc's `_malloc_fork_prepare` callback
/// (`zone->introspect->force_lock`), which runs after libSystem's own fork
/// prepare handlers so allocator locks cannot invert with `libobjc`/`dyld`.
#[unsafe(no_mangle)]
pub extern "C" fn __rimalloc_macos_fork_prepare() {
    crate::internal::atomic::_mi_fork_prepare();
}

/// Reopens allocator locks in libmalloc's `_malloc_fork_parent` and
/// `_malloc_fork_child` callbacks (`force_unlock` and `reinit_lock`).
#[unsafe(no_mangle)]
pub extern "C" fn __rimalloc_macos_fork_reopen() {
    crate::internal::atomic::_mi_fork_reopen();
}

#[cfg(target_vendor = "apple")]
core::arch::global_asm!(
    ".private_extern ___rimalloc_macos_malloc",
    ".private_extern ___rimalloc_macos_zalloc",
    ".private_extern ___rimalloc_macos_realloc",
    ".private_extern ___rimalloc_macos_free_owned",
    ".private_extern ___rimalloc_macos_free",
    ".private_extern ___rimalloc_macos_valloc",
    ".private_extern ___rimalloc_macos_posix_memalign",
    ".private_extern ___rimalloc_macos_malloc_aligned",
    ".private_extern ___rimalloc_macos_good_size",
    ".private_extern ___rimalloc_macos_size",
    ".private_extern ___rimalloc_macos_owns",
    ".private_extern ___rimalloc_macos_collect",
    ".private_extern ___rimalloc_macos_in_heap_region",
    ".private_extern ___rimalloc_macos_stats_print",
    ".private_extern ___rimalloc_macos_process_init",
    ".private_extern ___rimalloc_macos_fork_prepare",
    ".private_extern ___rimalloc_macos_fork_reopen",
);
