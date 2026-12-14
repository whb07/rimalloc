//! Heap-owned OS abandoned-page list helpers.
//!
//! Non-arena abandoned pages use `mi_page_t.next/prev` as a per-heap list while
//! `mi_heap_t::os_abandoned_pages_lock` is held. Keep that raw list protocol
//! local to this module.

use super::*;

#[inline(always)]
unsafe fn lock<'a>(heap: HeapPtr) -> &'a crate::internal::atomic::AllocLock {
    unsafe { heap.os_abandoned_pages_lock() }
}

#[inline(always)]
unsafe fn head(heap: HeapPtr) -> Option<PagePtr> {
    unsafe { PagePtr::new((*heap.as_ptr()).os_abandoned_pages) }
}

#[inline(always)]
unsafe fn set_head(heap: HeapPtr, page: Option<PagePtr>) {
    unsafe {
        (*heap.as_ptr()).os_abandoned_pages =
            page.map(PagePtr::as_ptr).unwrap_or(ptr::null_mut());
    }
}

#[inline(always)]
pub(super) unsafe fn page_next(page: PagePtr) -> Option<PagePtr> {
    unsafe { PagePtr::new((*page.as_ptr()).next) }
}

#[inline(always)]
unsafe fn set_page_next(page: PagePtr, next: Option<PagePtr>) {
    unsafe {
        (*page.as_ptr()).next = next.map(PagePtr::as_ptr).unwrap_or(ptr::null_mut());
    }
}

#[inline(always)]
unsafe fn page_prev(page: PagePtr) -> Option<PagePtr> {
    unsafe { PagePtr::new((*page.as_ptr()).prev) }
}

#[inline(always)]
unsafe fn set_page_prev(page: PagePtr, prev: Option<PagePtr>) {
    unsafe {
        (*page.as_ptr()).prev = prev.map(PagePtr::as_ptr).unwrap_or(ptr::null_mut());
    }
}

/// # Safety
/// `heap` must wrap valid heap metadata, and `page` must be an abandoned non-arena
/// page whose list links are currently clear.
pub(super) unsafe fn push_front(heap: HeapPtr, page: PagePtr) {
    unsafe {
        let _guard = lock(heap).lock();
        let first = head(heap);
        set_page_prev(page, None);
        set_page_next(page, first);
        if let Some(first) = first {
            set_page_prev(first, Some(page));
        }
        set_head(heap, Some(page));
    }
}

/// # Safety
/// `heap` must wrap valid heap metadata, and `page` must be linked in that
/// heap's OS abandoned-page list or have already-clear list links.
pub(super) unsafe fn remove(heap: HeapPtr, page: PagePtr) {
    unsafe {
        let _guard = lock(heap).lock();
        let prev = page_prev(page);
        let next = page_next(page);
        if let Some(prev) = prev {
            set_page_next(prev, next);
        }
        if let Some(next) = next {
            set_page_prev(next, prev);
        }
        if head(heap) == Some(page) {
            set_head(heap, next);
        }
        set_page_next(page, None);
        set_page_prev(page, None);
    }
}

/// # Safety
/// `heap` must wrap valid heap metadata. The returned page is a snapshot of
/// the list head after acquiring and releasing the heap abandoned-page lock.
pub(super) unsafe fn first_snapshot(heap: HeapPtr) -> Option<PagePtr> {
    unsafe {
        let _guard = lock(heap).lock();
        head(heap)
    }
}

/// # Safety
/// `heap` must wrap valid heap metadata.
pub(super) unsafe fn is_empty(heap: HeapPtr) -> bool {
    unsafe {
        let _guard = lock(heap).lock();
        head(heap).is_none()
    }
}

/// # Safety
/// `heap` must wrap valid heap metadata. `target` is treated strictly as an
/// opaque address identity and is never dereferenced.
pub(super) unsafe fn contains(heap: HeapPtr, target: PagePtr) -> bool {
    unsafe {
        let _guard = lock(heap).lock();
        let mut cur = head(heap);
        let mut found = false;
        while let Some(page) = cur {
            if page == target {
                found = true;
                break;
            }
            cur = page_next(page);
        }
        found
    }
}
