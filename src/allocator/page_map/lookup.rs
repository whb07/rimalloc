//! Page-map pointer lookup helpers.

use super::*;

/// # Safety
///
/// `p` may be null or arbitrary. The page map must be initialized and not
/// concurrently destroyed while this lookup runs.
#[inline(never)]
pub(crate) unsafe extern "C" fn _mi_safe_ptr_page(p: *const c_void) -> *mut mi_page_t {
    unsafe { _mi_safe_ptr_page_registered(p) }
        .map(|registered| registered.page().as_ptr())
        .unwrap_or(ptr::null_mut())
}

/// # Safety
///
/// `p` may be null or arbitrary. The page map must be initialized and not
/// concurrently destroyed while this lookup runs.
#[inline(always)]
pub(crate) unsafe fn _mi_safe_ptr_page_registered(p: *const c_void) -> Option<RegisteredPageRange> {
    if p.is_null() {
        return None;
    }
    // With an address base the location itself is bounded to the mapped span.
    if !crate::pal::HAS_ADDRESS_BASE && p >= unsafe { mi_page_map_max_address } {
        return None;
    }
    let Some(location) = PageMapLocation::from_ptr(p) else {
        crate::internal::mi_assert_internal!(crate::pal::HAS_ADDRESS_BASE);
        return None;
    };
    let idx = location.index();
    let sub_idx = location.sub_index();
    if !mi_page_map_commit_status(idx).is_committed() {
        return None;
    }
    let sub = unsafe { _mi_page_map_at(idx) };
    if sub.is_null() {
        return None;
    }
    let page = PagePtr::new(unsafe { crate::internal::_mi_page_map_sub_load(sub, sub_idx) })?;
    let slice_count = unsafe { SliceCount::from_usize_const(1).unwrap_unchecked() };
    Some(unsafe { RegisteredPageRange::new_unchecked(page, idx, sub_idx, slice_count) })
}

/// # Safety
///
/// `p` may be null or arbitrary. The page map must be initialized and not
/// concurrently destroyed while this lookup runs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_is_in_heap_region(p: *const c_void) -> bool {
    !unsafe { _mi_safe_ptr_page(p) }.is_null()
}
