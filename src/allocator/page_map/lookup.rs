//! Page-map pointer lookup helpers.

use super::*;

/// # Safety
///
/// `p` may be null or arbitrary. The page map must be initialized and not
/// concurrently destroyed while this lookup runs.
#[inline(never)]
pub(crate) unsafe fn _mi_safe_ptr_page(p: *const c_void) -> *mut Page {
    unsafe { _mi_safe_ptr_page_registered(p) }
        .map(PagePtr::as_ptr)
        .unwrap_or(ptr::null_mut())
}

/// # Safety
///
/// `p` may be null or arbitrary. The page map must be initialized and not
/// concurrently destroyed while this lookup runs.
#[inline(always)]
pub(crate) unsafe fn _mi_safe_ptr_page_registered(p: *const c_void) -> Option<PagePtr> {
    if p.is_null() {
        return None;
    }
    let location = PageMapLocation::from_ptr(p)?;
    let idx = location.index();
    let sub_idx = location.sub_index();
    // Acquire on `mi_page_map_commit` synchronizes with `_mi_page_map_init`'s
    // Release store after `_mi_page_map`, `PAGE_MAP_COUNT`, and `sub0` have
    // all been initialized.
    if !mi_page_map_commit_status(idx).is_committed() {
        return None;
    }
    if idx.get() >= PAGE_MAP_COUNT.load(Ordering::Acquire) {
        return None;
    }
    let sub = unsafe { _mi_page_map_at(idx) };
    if sub.is_null() {
        return None;
    }
    PagePtr::new(unsafe { crate::allocator::page_map::_mi_page_map_sub_load(sub, sub_idx) })
}

/// # Safety
///
/// `p` may be null or arbitrary. The page map must be initialized and not
/// concurrently destroyed while this lookup runs.
pub(crate) unsafe fn mi_is_in_heap_region(p: *const c_void) -> bool {
    !unsafe { _mi_safe_ptr_page(p) }.is_null()
}
