//! Sanitizer and Valgrind memory tracking hooks.

#[cfg(any(feature = "track-valgrind", feature = "track-asan"))]
use core::ffi::c_void;

use crate::allocator::config::PADDING_ENABLED;
use crate::allocator::free;
use crate::allocator::scalar::RequestedSize;
use crate::internal::{TRACK_ENABLED, alloc_debug_assert};
use crate::pal::Pal;

#[cfg(any(feature = "track-valgrind", feature = "track-asan"))]
unsafe extern "C" {
    fn rimalloc_track_malloc_size_shim(p: *mut c_void, reqsize: usize, size: usize, zero: bool);
    fn rimalloc_track_free_size_shim(p: *mut c_void, size: usize);
    fn rimalloc_track_mem_defined_shim(p: *mut c_void, size: usize);
    fn rimalloc_track_mem_undefined_shim(p: *mut c_void, size: usize);
    fn rimalloc_track_mem_noaccess_shim(p: *mut c_void, size: usize);
}

/// # Safety
///
/// `p..p + size` must describe the allocation that should be reported to the
/// enabled tracking backend. `reqsize` must be the requested user size.
#[inline]
pub(crate) unsafe fn malloc_size<T>(p: *const T, reqsize: usize, size: usize, zero: bool) {
    #[cfg(any(feature = "track-valgrind", feature = "track-asan"))]
    unsafe {
        rimalloc_track_malloc_size_shim(p.cast_mut().cast::<c_void>(), reqsize, size, zero);
    }

    #[cfg(not(any(feature = "track-valgrind", feature = "track-asan")))]
    {
        let _ = (p, reqsize, size, zero);
    }
}

/// # Safety
///
/// `p..p + size` must describe the allocation being released from the enabled
/// tracking backend.
#[inline]
pub unsafe fn free_size<T>(p: *const T, size: usize) {
    #[cfg(any(feature = "track-valgrind", feature = "track-asan"))]
    unsafe {
        rimalloc_track_free_size_shim(p.cast_mut().cast::<c_void>(), size);
    }

    #[cfg(not(any(feature = "track-valgrind", feature = "track-asan")))]
    {
        let _ = (p, size);
    }
}

/// # Safety
///
/// `p..p + size` must be a valid tracked memory range to mark as defined.
#[inline]
pub unsafe fn mem_defined<T>(p: *const T, size: usize) {
    #[cfg(any(feature = "track-valgrind", feature = "track-asan"))]
    unsafe {
        rimalloc_track_mem_defined_shim(p.cast_mut().cast::<c_void>(), size);
    }

    #[cfg(not(any(feature = "track-valgrind", feature = "track-asan")))]
    {
        let _ = (p, size);
    }
}

/// # Safety
///
/// `p..p + size` must be a valid tracked memory range to mark as undefined.
#[inline]
pub(crate) unsafe fn mem_undefined<T>(p: *const T, size: usize) {
    #[cfg(any(feature = "track-valgrind", feature = "track-asan"))]
    unsafe {
        rimalloc_track_mem_undefined_shim(p.cast_mut().cast::<c_void>(), size);
    }

    #[cfg(not(any(feature = "track-valgrind", feature = "track-asan")))]
    {
        let _ = (p, size);
    }
}

/// # Safety
///
/// `p..p + size` must be a valid tracked memory range to mark as inaccessible.
#[inline]
pub(crate) unsafe fn mem_noaccess<T>(p: *const T, size: usize) {
    #[cfg(any(feature = "track-valgrind", feature = "track-asan"))]
    unsafe {
        rimalloc_track_mem_noaccess_shim(p.cast_mut().cast::<c_void>(), size);
    }

    #[cfg(not(any(feature = "track-valgrind", feature = "track-asan")))]
    {
        let _ = (p, size);
    }
}

/// Under tracking with padding, a block's bytes past the requested size stay
/// inaccessible. Opens `req_size..end` of `block` for the allocator's own
/// writes; [`poison_slack`] closes it again.
///
/// # Safety
///
/// `block..block + end` must be memory of an exclusively owned block.
#[inline(always)]
pub(crate) unsafe fn unpoison_slack(block: *mut u8, req_size: usize, end: usize) {
    if TRACK_ENABLED && PADDING_ENABLED && end > req_size {
        unsafe { mem_undefined(block.add(req_size), end - req_size) };
    }
}

/// # Safety
///
/// As for [`unpoison_slack`].
#[inline(always)]
pub(crate) unsafe fn poison_slack(block: *mut u8, req_size: usize, end: usize) {
    if TRACK_ENABLED && PADDING_ENABLED && end > req_size {
        unsafe { mem_noaccess(block.add(req_size), end - req_size) };
    }
}

/// # Safety
///
/// `p` may be null. A non-null pointer must refer to a live allocation whose
/// usable size is at least `reqsize`.
#[inline]
pub(crate) unsafe fn malloc<P: Pal, T>(p: *const T, reqsize: usize, zero: bool) {
    if p.is_null() || (!cfg!(debug_assertions) && !TRACK_ENABLED) {
        return;
    }
    let usable = unsafe { free::usable_size::<P>(p.cast()) };
    if PADDING_ENABLED {
        alloc_debug_assert!(
            usable == reqsize || (reqsize == 0 && usable >= RequestedSize::MIN_ZERO_SIZE)
        );
    } else {
        alloc_debug_assert!(usable >= reqsize);
    }
    if TRACK_ENABLED {
        unsafe { malloc_size(p, reqsize, usable, zero) };
    }
}
