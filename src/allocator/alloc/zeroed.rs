use core::ffi::c_void;
use core::ptr;

#[cfg(any(
    test,
    feature = "bench",
    feature = "bench-diagnostics",
    all(mi_export_libc_aliases, not(mi_c_malloc_fast)),
    mi_export_msvc_aliases,
    mi_osx_interpose
))]
use crate::allocator::init::_mi_theap_default;
use crate::core_types::BorrowedHeap;
use crate::types::mi_heap_t;

#[cfg(any(
    test,
    all(mi_export_libc_aliases, not(mi_c_malloc_fast)),
    mi_export_msvc_aliases
))]
use super::calloc_request_or_report;
#[cfg(any(
    test,
    feature = "bench",
    feature = "bench-diagnostics",
    all(mi_export_libc_aliases, not(mi_c_malloc_fast)),
    mi_export_msvc_aliases,
    mi_osx_interpose
))]
use super::mi_theap_malloc_zero_fast;
use super::{malloc_layout_or_report, mi_heap_malloc_typed};

/// Allocate and zero `size` bytes from the current thread's default heap.
///
/// A nonnull result is allocator-owned and may be released with `mi_free`.
#[cfg(any(
    test,
    feature = "bench",
    feature = "bench-diagnostics",
    mi_osx_interpose
))]
#[inline]
pub extern "C" fn mi_zalloc(size: usize) -> *mut c_void {
    unsafe { mi_theap_malloc_zero_fast(_mi_theap_default(), size, true) }
        .map_or(ptr::null_mut(), crate::core_types::AllocatedBlock::as_c_void)
}

/// # Safety
/// `heap` must identify a live initialized heap owned by the current thread,
/// with a stable thread-heap association and exclusive access to local
/// allocation state.
#[inline]
pub unsafe extern "C" fn mi_heap_zalloc(heap: *mut mi_heap_t, size: usize) -> *mut c_void {
    let Some(heap) = (unsafe { BorrowedHeap::from_allocation_raw(heap) }) else {
        return ptr::null_mut();
    };
    let Some(layout) = malloc_layout_or_report(size, true) else {
        return ptr::null_mut();
    };
    unsafe { mi_heap_malloc_typed(heap, layout) }
}

/// Allocate and zero the checked product of `count * size` bytes from the
/// current thread's default heap.
///
/// A nonnull result is allocator-owned and may be released with `mi_free`.
#[cfg(any(
    test,
    all(mi_export_libc_aliases, not(mi_c_malloc_fast)),
    mi_export_msvc_aliases
))]
pub extern "C" fn mi_calloc(count: usize, size: usize) -> *mut c_void {
    let Some(req) = calloc_request_or_report(count, size) else {
        return core::ptr::null_mut();
    };
    unsafe { mi_theap_malloc_zero_fast(_mi_theap_default(), req.layout().requested().get(), true) }
        .map_or(ptr::null_mut(), crate::core_types::AllocatedBlock::as_c_void)
}
