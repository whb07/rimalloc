//! Subprocess heap-list membership helpers.
//!
//! `Subproc::heaps` owns an intrusive list of heap metadata linked through
//! `HeapMeta::next/prev`. Keep the lock-protected list protocol local here.

use core::ptr::{self, NonNull};
use core::sync::atomic::Ordering;

use crate::internal::intrusive::{self, IntrusiveLinks};
use crate::types::{HeapMeta, HeapPtr, SubprocPtr};

struct SubprocHeapLinks;

impl IntrusiveLinks for SubprocHeapLinks {
    type Node = HeapMeta;

    #[inline(always)]
    unsafe fn prev_slot(node: NonNull<HeapMeta>) -> *mut *mut HeapMeta {
        unsafe { ptr::addr_of_mut!((*node.as_ptr()).prev) }
    }

    #[inline(always)]
    unsafe fn next_slot(node: NonNull<HeapMeta>) -> *mut *mut HeapMeta {
        unsafe { ptr::addr_of_mut!((*node.as_ptr()).next) }
    }
}

/// # Safety
/// `subproc` must own initialized subprocess metadata, and `heap` must be a
/// freshly initialized heap whose subprocess list links are not yet published.
pub(super) unsafe fn push_front(subproc: SubprocPtr, heap: HeapPtr) {
    unsafe {
        {
            let _guard = subproc.heaps_lock().lock();
            let head = ptr::addr_of_mut!((*subproc.as_ptr()).heaps);
            intrusive::push_front::<SubprocHeapLinks>(head, heap.as_non_null());
        }

        subproc.heap_count_cell().fetch_add(1, Ordering::Relaxed);
        (*subproc.stats()).heaps.increase(1);
    }
}

/// # Safety
/// `subproc` must own initialized subprocess metadata, and `heap` must be linked
/// in that subprocess heap list.
pub(super) unsafe fn remove(subproc: SubprocPtr, heap: HeapPtr) {
    unsafe {
        subproc.heap_count_cell().fetch_sub(1, Ordering::Relaxed);
        (*subproc.stats()).heaps.decrease(1);

        let _guard = subproc.heaps_lock().lock();
        let head = ptr::addr_of_mut!((*subproc.as_ptr()).heaps);
        intrusive::unlink::<SubprocHeapLinks>(head, heap.as_non_null());
    }
}

/// Calls `visit` for each heap in `subproc.heaps` under `heaps_lock`, stopping
/// early if `visit` returns `false`.
///
/// # Safety
/// `subproc` must own initialized subprocess metadata, and `visit` must not
/// acquire `subproc.heaps_lock()` or unwind.
pub(crate) unsafe fn visit(subproc: SubprocPtr, visit: impl FnMut(HeapPtr) -> bool) -> bool {
    unsafe {
        let _guard = subproc.heaps_lock().lock();
        intrusive::iter::<SubprocHeapLinks>((*subproc.as_ptr()).heaps)
            .map(HeapPtr::from_non_null)
            .all(visit)
    }
}
