use core::ffi::c_void;
use core::ptr;

use crate::allocator::init::_mi_theap_default;
use crate::core_types::BorrowedHeap;
use crate::types::{mi_heap_t, mi_theap_t};

use super::{mi_heap_malloc_typed, mi_theap_malloc_zero_fast};

/// # Safety
/// `theap` must be null, one of the allocator's static empty/wrong-thread
/// sentinels, or a live aligned allocator current-thread heap whose `heap`
/// pointer field is initialized and readable.
#[inline]
pub unsafe extern "C" fn mi_theap_malloc(theap: *mut mi_theap_t, size: usize) -> *mut c_void {
    unsafe { mi_theap_malloc_zero_fast(theap, size, false, ptr::null_mut()) }
}

/// Allocate `size` bytes from the current thread's default heap.
///
/// A nonnull result is allocator-owned and may be released with `mi_free`.
#[inline]
pub extern "C" fn mi_malloc(size: usize) -> *mut c_void {
    unsafe { mi_theap_malloc(_mi_theap_default(), size) }
}

/// # Safety
/// If nonnull, `heap` must identify live initialized current-thread heap
/// metadata with a stable association to its thread heap.
#[inline]
pub unsafe extern "C" fn mi_heap_malloc(heap: *mut mi_heap_t, size: usize) -> *mut c_void {
    let Some(heap) = (unsafe { BorrowedHeap::from_allocation_raw(heap) }) else {
        return ptr::null_mut();
    };
    let Ok(layout) = crate::core_types::LayoutRequest::malloc(size) else {
        return core::ptr::null_mut();
    };
    unsafe { mi_heap_malloc_typed(heap, layout) }
}
