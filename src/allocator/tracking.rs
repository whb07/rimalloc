//! Mechanical translation of `include/mimalloc/track.h`.

use core::ffi::c_void;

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
pub(crate) unsafe fn track_malloc_size(p: *mut c_void, reqsize: usize, size: usize, zero: bool) {
    #[cfg(any(feature = "track-valgrind", feature = "track-asan"))]
    unsafe {
        rimalloc_track_malloc_size_shim(p, reqsize, size, zero);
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
pub(crate) unsafe fn track_free_size(p: *mut c_void, size: usize) {
    #[cfg(any(feature = "track-valgrind", feature = "track-asan"))]
    unsafe {
        rimalloc_track_free_size_shim(p, size);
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
pub(crate) unsafe fn track_mem_defined(p: *mut c_void, size: usize) {
    #[cfg(any(feature = "track-valgrind", feature = "track-asan"))]
    unsafe {
        rimalloc_track_mem_defined_shim(p, size);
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
pub(crate) unsafe fn track_mem_undefined(p: *mut c_void, size: usize) {
    #[cfg(any(feature = "track-valgrind", feature = "track-asan"))]
    unsafe {
        rimalloc_track_mem_undefined_shim(p, size);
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
pub(crate) unsafe fn track_mem_noaccess(p: *mut c_void, size: usize) {
    #[cfg(any(feature = "track-valgrind", feature = "track-asan"))]
    unsafe {
        rimalloc_track_mem_noaccess_shim(p, size);
    }

    #[cfg(not(any(feature = "track-valgrind", feature = "track-asan")))]
    {
        let _ = (p, size);
    }
}

/// # Safety
///
/// `p..p + offset` must describe the leading inaccessible part of an aligned
/// allocation reported to the tracking backend.
#[inline]
pub(crate) unsafe fn track_align(
    p: *mut c_void,
    _alignedp: *mut c_void,
    offset: usize,
    _size: usize,
) {
    unsafe { track_mem_noaccess(p, offset) };
}

/// # Safety
///
/// `p` may be null. A non-null pointer must refer to a live allocation whose
/// usable size is at least `reqsize`.
#[inline]
pub(crate) unsafe fn track_malloc(p: *mut c_void, reqsize: usize, zero: bool) {
    if p.is_null() || (!cfg!(debug_assertions) && !TRACK_ENABLED) {
        return;
    }
    let usable = unsafe { crate::allocator::free::usable_size(p.cast_const()) };
    if crate::types::PADDING_ENABLED {
        crate::internal::alloc_debug_assert!(
            usable == reqsize
                || (reqsize == 0 && usable >= crate::types::RequestedSize::MIN_ZERO_SIZE)
        );
    } else {
        crate::internal::alloc_debug_assert!(usable >= reqsize);
    }
    if TRACK_ENABLED {
        unsafe { track_malloc_size(p, reqsize, usable, zero) };
    }
}
