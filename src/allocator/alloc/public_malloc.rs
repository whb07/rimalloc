use core::ffi::c_void;
use core::ptr;

use crate::allocator::init::_mi_theap_default;
use crate::types::mi_theap_t;

use super::mi_theap_malloc_zero_fast;

/// # Safety
/// `theap` must be null, one of the allocator's static empty/wrong-thread
/// sentinels, or a live aligned allocator current-thread heap whose `heap`
/// pointer field is initialized and readable.
#[inline]
pub unsafe extern "C" fn mi_theap_malloc(theap: *mut mi_theap_t, size: usize) -> *mut c_void {
    unsafe { mi_theap_malloc_zero_fast(theap, size, false) }
        .map_or(ptr::null_mut(), crate::core_types::AllocatedBlock::as_c_void)
}

/// Allocate `size` bytes from the current thread's default heap.
///
/// A nonnull result is allocator-owned and may be released with `mi_free`.
#[inline]
pub extern "C" fn mi_malloc(size: usize) -> *mut c_void {
    unsafe { mi_theap_malloc(_mi_theap_default(), size) }
}
