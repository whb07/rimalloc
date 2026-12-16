//! Heap-owned OS abandoned-page list helpers.
//!
//! Non-arena abandoned pages use `Page.next/prev` as a per-heap list while
//! `HeapMeta::os_abandoned_pages_lock` is held. Keep that raw list protocol
//! local to this module.

use core::ptr::{self, NonNull};

use crate::internal::intrusive::{self, IntrusiveLinks};
use crate::types::{HeapPtr, Page, PagePtr};

struct OsAbandonedLinks;

impl IntrusiveLinks for OsAbandonedLinks {
    type Node = Page;

    #[inline(always)]
    unsafe fn prev_slot(node: NonNull<Page>) -> *mut *mut Page {
        unsafe { ptr::addr_of_mut!((*node.as_ptr()).prev) }
    }

    #[inline(always)]
    unsafe fn next_slot(node: NonNull<Page>) -> *mut *mut Page {
        unsafe { ptr::addr_of_mut!((*node.as_ptr()).next) }
    }
}

/// # Safety
/// `heap` must wrap valid heap metadata, and `page` must be an abandoned non-arena
/// page whose list links are currently clear.
pub(crate) unsafe fn push_front(heap: HeapPtr, page: PagePtr) {
    unsafe {
        let _guard = heap.os_abandoned_pages_lock().lock();
        let head = ptr::addr_of_mut!((*heap.as_ptr()).os_abandoned_pages);
        intrusive::push_front::<OsAbandonedLinks>(head, page.as_non_null());
    }
}

/// # Safety
/// `heap` must wrap valid heap metadata, and `page` must be linked in that
/// heap's OS abandoned-page list or have already-clear list links.
pub(super) unsafe fn remove(heap: HeapPtr, page: PagePtr) {
    unsafe {
        let _guard = heap.os_abandoned_pages_lock().lock();
        let head = ptr::addr_of_mut!((*heap.as_ptr()).os_abandoned_pages);
        intrusive::unlink::<OsAbandonedLinks>(head, page.as_non_null());
    }
}

/// # Safety
/// `heap` must wrap valid heap metadata and the caller must exclude concurrent
/// list mutations for the lifetime of the returned iterator. Each page's `next`
/// link is read before it is yielded, so the caller may unlink and release the
/// yielded page during iteration.
pub(super) unsafe fn iter_snapshot(heap: HeapPtr) -> impl Iterator<Item = PagePtr> {
    let head = unsafe {
        let _guard = heap.os_abandoned_pages_lock().lock();
        (*heap.as_ptr()).os_abandoned_pages
    };
    unsafe { intrusive::iter::<OsAbandonedLinks>(head) }.map(PagePtr::from_non_null)
}

/// # Safety
/// `heap` must wrap valid heap metadata.
pub(super) unsafe fn is_empty(heap: HeapPtr) -> bool {
    unsafe {
        let _guard = heap.os_abandoned_pages_lock().lock();
        (*heap.as_ptr()).os_abandoned_pages.is_null()
    }
}

/// # Safety
/// `heap` must wrap valid heap metadata. `target` is treated strictly as an
/// opaque address identity and is never dereferenced.
pub(super) unsafe fn contains(heap: HeapPtr, target: PagePtr) -> bool {
    unsafe {
        let _guard = heap.os_abandoned_pages_lock().lock();
        intrusive::iter::<OsAbandonedLinks>((*heap.as_ptr()).os_abandoned_pages)
            .any(|node| node == target.as_non_null())
    }
}
