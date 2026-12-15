//! Published meta-page stack helpers.

use core::ptr;
use core::sync::atomic::{AtomicPtr, Ordering};

use super::MetaPage;

static MI_META_PAGES: AtomicPtr<MetaPage> = AtomicPtr::new(ptr::null_mut());

#[inline]
pub(super) fn mi_meta_page_list_head() -> *mut MetaPage {
    MI_META_PAGES.load(Ordering::Acquire)
}

#[inline]
pub(super) fn mi_meta_page_list_changed_since(head: *mut MetaPage) -> bool {
    mi_meta_page_list_head() != head
}

/// # Safety
///
/// `mpage` must point to a live meta page from the published stack.
#[inline]
pub(super) unsafe fn mi_meta_page_next(mpage: *mut MetaPage) -> *mut MetaPage {
    unsafe { (*mpage).next }
}

/// # Safety
///
/// `mpage` must be a fully initialized meta page that has not yet been
/// published on the global meta-page stack.
#[inline]
pub(super) unsafe fn mi_meta_page_publish(mpage: *mut MetaPage) -> *mut MetaPage {
    unsafe {
        let mut old = mi_meta_page_list_head();
        loop {
            (*mpage).next = old;
            match MI_META_PAGES.compare_exchange_weak(
                old,
                mpage,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return mpage,
                Err(actual) => old = actual,
            }
        }
    }
}
