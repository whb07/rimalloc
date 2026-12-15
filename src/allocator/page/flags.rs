//! Page flag and owner accessors.

use core::ffi::c_void;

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
            crate::types::MemId::Os { base, .. } => {
                base.is_some_and(|base| base.as_ptr() < page.cast_mut().cast::<c_void>())
            }
            _ => false,
        }
    }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn mi_page_is_in_full(page: *const Page) -> bool {
    unsafe { super::helpers::mi_page_flags(page) }.contains(crate::types::PageFlags::IN_FULL_QUEUE)
}

/// # Safety
/// `page` must point to mutable page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn mi_page_set_in_full(page: *mut Page, in_full: bool) {
    unsafe {
        crate::types::PagePtr::new_unchecked(page)
            .thread_id_cell()
            .set_flags(crate::types::PageFlags::IN_FULL_QUEUE, in_full);
    }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn mi_page_is_abandoned(page: *const Page) -> bool {
    let tid = unsafe { super::helpers::mi_page_xthread_id(page) };
    tid.is_abandoned() || tid.is_abandoned_mapped()
}

/// # Safety
/// `page` must be valid. `theap` must be null or a valid thread heap for this allocator.
#[inline]
pub(crate) unsafe fn mi_page_set_theap(page: *mut Page, theap: *mut ThreadHeap) {
    unsafe {
        let page_ptr = crate::types::PagePtr::new_unchecked(page);
        (*page).theap = theap;
        let owner = if !theap.is_null() {
            let tid = (*ThreadHeap::tld_local(theap)).thread_id;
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
        super::helpers::page_cas_owner(page_ptr, owner);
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
