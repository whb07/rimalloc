//! Page flag and owner accessors.

use core::ffi::c_void;
use core::ptr;

use crate::types::{Page, ThreadHeap};

use super::MI_LARGE_MAX_OBJ_SIZE;

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn mi_page_is_huge(page: *const Page) -> bool {
    unsafe {
        if !crate::allocator::page::mi_page_is_singleton(page) {
            return false;
        }
        if crate::allocator::page::mi_page_block_size(page) > MI_LARGE_MAX_OBJ_SIZE {
            return true;
        }
        match (*page).memid {
            crate::types::MemId::Os { base, .. } => base
                .is_some_and(|base| base.as_ptr() < page.cast_mut().cast::<c_void>()),
            _ => false,
        }
    }
}

/// # Safety
/// `page` must point to mutable page metadata owned by this allocator.
#[inline]
unsafe fn mi_page_flags_set_typed(
    page: crate::types::PagePtr,
    set: bool,
    flag: crate::types::PageFlags,
) -> bool {
    unsafe {
        let atomic_tid = page.thread_id_cell();
        let old = atomic_tid.set_flags(flag, set);
        old.flags().contains(flag)
    }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn mi_page_is_in_full(page: *const Page) -> bool {
    unsafe {
        crate::types::PageFlags::from_low_bits(crate::allocator::page::mi_page_flags(page))
            .contains(crate::types::PageFlags::IN_FULL_QUEUE)
    }
}

/// # Safety
/// `page` must point to mutable page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn mi_page_set_in_full(page: *mut Page, in_full: bool) {
    unsafe {
        let page_ptr = crate::types::PagePtr::new_unchecked(page);
        let was_in_full = mi_page_flags_set_typed(
            page_ptr,
            in_full,
            crate::types::PageFlags::IN_FULL_QUEUE,
        );
        if was_in_full != in_full {
            let theap = (*page).theap;
            crate::internal::mi_assert_internal!(!theap.is_null());
            if !theap.is_null() {
                let size = Page::capacity_count(page).as_usize()
                    * crate::allocator::page::mi_page_block_size(page);
                if in_full {
                    (*theap).pages_full_size += size;
                } else {
                    crate::internal::mi_assert_internal!(size <= (*theap).pages_full_size);
                    (*theap).pages_full_size -= size;
                }
            }
        }
    }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn mi_page_is_abandoned(page: *const Page) -> bool {
    unsafe {
        let page = crate::types::PagePtr::new_unchecked(page.cast_mut());
        let atomic_tid = page.thread_id_cell();
        let tid = atomic_tid.load();
        tid.is_abandoned() || tid.is_abandoned_mapped()
    }
}

/// # Safety
/// `page` must be valid. `theap` must be null or a valid thread heap for this allocator.
#[inline]
pub(crate) unsafe fn mi_page_set_theap(page: *mut Page, theap: *mut ThreadHeap) {
    unsafe {
        let page = crate::types::PagePtr::new_unchecked(page);
        let owner = if theap.is_null() {
            None
        } else {
            let theap = crate::types::ThreadHeapPtr::new_unchecked(theap);
            Some(crate::types::ThreadHeapLocal::new_unchecked(theap))
        };
        mi_page_set_theap_typed(page, owner);
    }
}

/// # Safety
/// `page` must be valid. `owner` must be the local owner for `page`, or `None`
/// when transitioning the page to abandoned ownership.
#[inline]
unsafe fn mi_page_set_theap_typed(
    page: crate::types::PagePtr,
    owner: Option<crate::types::ThreadHeapLocal>,
) {
    unsafe {
        let theap = owner
            .map(|owner| owner.ptr().as_ptr())
            .unwrap_or(ptr::null_mut());
        (*page.as_ptr()).theap = theap;
        let owner = if let Some(owner) = owner {
            let tid = (*ThreadHeap::tld_local(owner.ptr().as_ptr())).thread_id;
            let thread_id = crate::types::ThreadId::new(tid).unwrap_or_else(|| {
                crate::internal::mi_assert_internal!(false);
                // SAFETY: local thread-heap ownership requires TLD initialization
                // with a real platform thread id, never a page-owner sentinel.
                crate::types::ThreadId::new_unchecked(tid)
            });
            crate::types::PageOwnerId::Thread(thread_id)
        } else {
            crate::types::PageOwnerId::Abandoned
        };

        let atomic_tid = page.thread_id_cell();
        let mut xtid_old = atomic_tid.load();
        loop {
            let xtid = xtid_old.with_owner(owner);
            if atomic_tid.compare_exchange_owner(&mut xtid_old, xtid) {
                break;
            }
        }
    }
}

/// # Safety
/// `page` must be valid and must not be abandoned.
#[inline]
pub(crate) unsafe fn mi_page_theap(page: *const Page) -> *mut ThreadHeap {
    unsafe {
        crate::internal::mi_assert_internal!(!mi_page_is_abandoned(page));
        crate::internal::mi_assert_internal!(!(*page).theap.is_null());
        (*page).theap
    }
}
