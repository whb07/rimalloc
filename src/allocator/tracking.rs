//! Sanitizer and Valgrind memory tracking hooks.

#[cfg(any(feature = "track-valgrind", feature = "track-asan"))]
use core::ffi::c_void;

use crate::internal::alloc_debug_assert;

// Valgrind takes precedence when both tracking features are enabled.
pub const TRACK_VALGRIND: bool = cfg!(feature = "track-valgrind");
pub const TRACK_ASAN: bool = cfg!(all(feature = "track-asan", not(feature = "track-valgrind")));

pub const TRACK_ENABLED: bool = TRACK_VALGRIND || TRACK_ASAN;
// At most one tracking tool is active (checked by the all-features build).
const _: () = assert!(!(TRACK_VALGRIND && TRACK_ASAN));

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
pub(crate) unsafe fn track_malloc_size<T>(p: *const T, reqsize: usize, size: usize, zero: bool) {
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
pub(crate) unsafe fn track_free_size<T>(p: *const T, size: usize) {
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
pub(crate) unsafe fn track_mem_defined<T>(p: *const T, size: usize) {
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
pub(crate) unsafe fn track_mem_undefined<T>(p: *const T, size: usize) {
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
pub(crate) unsafe fn track_mem_noaccess<T>(p: *const T, size: usize) {
    #[cfg(any(feature = "track-valgrind", feature = "track-asan"))]
    unsafe {
        rimalloc_track_mem_noaccess_shim(p.cast_mut().cast::<c_void>(), size);
    }

    #[cfg(not(any(feature = "track-valgrind", feature = "track-asan")))]
    {
        let _ = (p, size);
    }
}

/// # Safety
///
/// `p` may be null. A non-null pointer must refer to a live allocation whose
/// usable size is at least `reqsize`.
#[inline]
pub(crate) unsafe fn track_malloc<T>(p: *const T, reqsize: usize, zero: bool) {
    if p.is_null() || (!cfg!(debug_assertions) && !TRACK_ENABLED) {
        return;
    }
    let usable = unsafe { crate::allocator::free::usable_size(p.cast()) };
    if crate::types::PADDING_ENABLED {
        alloc_debug_assert!(
            usable == reqsize
                || (reqsize == 0 && usable >= crate::types::RequestedSize::MIN_ZERO_SIZE)
        );
    } else {
        alloc_debug_assert!(usable >= reqsize);
    }
    if TRACK_ENABLED {
        unsafe { track_malloc_size(p, reqsize, usable, zero) };
    }
}
