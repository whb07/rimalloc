use core::ffi::c_void;
use core::ptr;

use crate::allocator::init::_mi_theap_default;
use crate::core_types::{BorrowedHeap, ThreadHeapLocal};
use crate::types::mi_heap_t;

use super::{
    _mi_theap_malloc_zero_typed, calloc_request_or_report, malloc_layout_or_report,
    mi_heap_borrowed_theap_local, mi_theap_malloc_zero_fast,
};

/// # Safety
/// `theap` must remain a live current-thread heap with exclusive access to its
/// local allocation state. `layout` must be the validated zeroing layout.
pub(super) unsafe fn mi_theap_zalloc_typed(
    theap: ThreadHeapLocal,
    layout: crate::core_types::LayoutRequest,
) -> *mut c_void {
    unsafe { _mi_theap_malloc_zero_typed(theap, layout, ptr::null_mut()) }
}

/// Allocate and zero `size` bytes from the current thread's default heap.
///
/// A nonnull result is allocator-owned and may be released with `mi_free`.
pub extern "C" fn mi_zalloc(size: usize) -> *mut c_void {
    unsafe { mi_theap_malloc_zero_fast(_mi_theap_default(), size, true, ptr::null_mut()) }
}

/// # Safety
/// `heap` must identify a live initialized heap owned by the current thread,
/// with a stable thread-heap association and exclusive access to local
/// allocation state.
pub unsafe extern "C" fn mi_heap_zalloc(heap: *mut mi_heap_t, size: usize) -> *mut c_void {
    let Some(heap) = (unsafe { BorrowedHeap::from_allocation_raw(heap) }) else {
        return ptr::null_mut();
    };
    let Some(layout) = malloc_layout_or_report(size, true) else {
        return ptr::null_mut();
    };
    let Some(theap) = (unsafe { mi_heap_borrowed_theap_local(heap) }) else {
        return ptr::null_mut();
    };
    unsafe { mi_theap_zalloc_typed(theap, layout) }
}

/// Allocate and zero the checked product of `count * size` bytes from the
/// current thread's default heap.
///
/// A nonnull result is allocator-owned and may be released with `mi_free`.
#[allow(dead_code)]
pub extern "C" fn mi_calloc(count: usize, size: usize) -> *mut c_void {
    if let Some(req) = calloc_request_or_report(count, size) {
        unsafe {
            mi_theap_malloc_zero_fast(
                _mi_theap_default(),
                req.layout().requested().get(),
                true,
                ptr::null_mut(),
            )
        }
    } else {
        core::ptr::null_mut()
    }
}
