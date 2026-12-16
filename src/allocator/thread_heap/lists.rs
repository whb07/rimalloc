//! Thread-heap intrusive list helpers.
//!
//! Each initialized thread heap is linked into both its owning heap's list
//! (`hnext/hprev`) and its TLD's list (`tnext/tprev`). Keep the lock-protected
//! list protocols local to this module.

use core::ptr::{self, NonNull};

use crate::internal::alloc_debug_assert;
use crate::internal::intrusive::{self, IntrusiveLinks};
use crate::types::{HeapPtr, ThreadHeap, ThreadHeapPtr, TldPtr};

struct HeapThreadLinks;

impl IntrusiveLinks for HeapThreadLinks {
    type Node = ThreadHeap;

    #[inline(always)]
    unsafe fn prev_slot(node: NonNull<ThreadHeap>) -> *mut *mut ThreadHeap {
        unsafe { ptr::addr_of_mut!((*node.as_ptr()).hprev) }
    }

    #[inline(always)]
    unsafe fn next_slot(node: NonNull<ThreadHeap>) -> *mut *mut ThreadHeap {
        unsafe { ptr::addr_of_mut!((*node.as_ptr()).hnext) }
    }
}

struct TldThreadLinks;

impl IntrusiveLinks for TldThreadLinks {
    type Node = ThreadHeap;

    #[inline(always)]
    unsafe fn prev_slot(node: NonNull<ThreadHeap>) -> *mut *mut ThreadHeap {
        unsafe { ptr::addr_of_mut!((*node.as_ptr()).tprev) }
    }

    #[inline(always)]
    unsafe fn next_slot(node: NonNull<ThreadHeap>) -> *mut *mut ThreadHeap {
        unsafe { ptr::addr_of_mut!((*node.as_ptr()).tnext) }
    }
}

/// Links `theap` at the front of `tld.theaps` under `tld.theaps_lock` and, if
/// another thread heap was already present, splits its RNG state while still
/// holding the lock so a concurrent `heap_destroy` cannot free the previous
/// head before the split reads it.
///
/// # Safety
/// `tld` must own initialized TLD metadata, and `theap` must be initialized
/// with clear TLD-list links.
pub(super) unsafe fn push_tld_front_and_split_random(
    tld: TldPtr,
    theap: ThreadHeapPtr,
    nonce: u64,
) -> Option<crate::internal::random::RandomCtx> {
    unsafe {
        let _guard = tld.thread_heaps_lock().lock();
        let head = ptr::addr_of_mut!((*tld.as_ptr()).theaps);
        let prev = intrusive::push_front::<TldThreadLinks>(head, theap.as_non_null())?;
        // SAFETY: `tld.theaps_lock` prevents any concurrent unlink/free of
        // `prev`, and `prev` is an initialized thread heap belonging to `tld`.
        Some((*prev.as_ptr()).random.split(nonce))
    }
}

/// # Safety
/// `heap` must own initialized heap metadata, and `theap` must be initialized
/// with clear heap-list links.
pub(super) unsafe fn push_heap_front(heap: HeapPtr, theap: ThreadHeapPtr) {
    unsafe {
        let _guard = heap.thread_heaps_lock().lock();
        let head = ptr::addr_of_mut!((*heap.as_ptr()).theaps);
        intrusive::push_front::<HeapThreadLinks>(head, theap.as_non_null());
    }
}

/// # Safety
/// `heap` must own initialized heap metadata, `heap.thread_heaps_lock()` must
/// already be held, and `theap` must be linked in that heap's thread-heap list.
pub(super) unsafe fn remove_from_heap(heap: HeapPtr, theap: ThreadHeapPtr) {
    unsafe {
        alloc_debug_assert!(
            !(*theap.as_ptr()).hprev.is_null() || heap.thread_heaps() == Some(theap)
        );
        let head = ptr::addr_of_mut!((*heap.as_ptr()).theaps);
        intrusive::unlink::<HeapThreadLinks>(head, theap.as_non_null());
    }
}

/// # Safety
/// `tld` must own initialized TLD metadata, `tld.thread_heaps_lock()` must
/// already be held, and `theap` must be linked in that TLD's thread-heap list.
pub(super) unsafe fn remove_from_tld(tld: TldPtr, theap: ThreadHeapPtr) {
    unsafe {
        alloc_debug_assert!(
            !(*theap.as_ptr()).tprev.is_null() || tld.thread_heaps() == Some(theap)
        );
        let head = ptr::addr_of_mut!((*tld.as_ptr()).theaps);
        intrusive::unlink::<TldThreadLinks>(head, theap.as_non_null());
    }
}

/// Iterate over thread heaps linked into `heap` (`hnext` links).
///
/// Snapshots each node's `hnext` before yielding so callers may unlink and
/// release the yielded node during traversal.
///
/// # Safety
/// `heap` must own initialized heap metadata, and the caller must hold
/// `heap.thread_heaps_lock()`.
#[inline(always)]
pub(super) unsafe fn iter_heap(heap: HeapPtr) -> impl Iterator<Item = ThreadHeapPtr> {
    unsafe { intrusive::iter::<HeapThreadLinks>((*heap.as_ptr()).theaps) }
        .map(ThreadHeapPtr::from_non_null)
}

/// Iterate over thread heaps linked into `tld` (`tnext` links).
///
/// Snapshots each node's `tnext` before yielding so callers may unlink and
/// release the yielded node during traversal.
///
/// # Safety
/// `tld` must own initialized TLD metadata, and the caller must hold
/// `tld.thread_heaps_lock()`.
#[inline(always)]
pub(super) unsafe fn iter_tld(tld: TldPtr) -> impl Iterator<Item = ThreadHeapPtr> {
    unsafe { intrusive::iter::<TldThreadLinks>((*tld.as_ptr()).theaps) }
        .map(ThreadHeapPtr::from_non_null)
}
