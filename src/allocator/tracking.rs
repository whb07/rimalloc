//! Mechanical translation of `include/mimalloc/track.h`.

use core::ffi::c_void;

// Valgrind takes precedence when both tracking features are enabled.
pub const MI_TRACK_VALGRIND: bool = cfg!(feature = "track-valgrind");
pub const MI_TRACK_ASAN: bool = cfg!(all(feature = "track-asan", not(feature = "track-valgrind")));

pub const MI_TRACK_ENABLED: bool = MI_TRACK_VALGRIND || MI_TRACK_ASAN;
// At most one tracking tool is active (checked by the all-features build).
const _: () = assert!(!(MI_TRACK_VALGRIND && MI_TRACK_ASAN));

#[cfg(any(feature = "track-valgrind", feature = "track-asan"))]
unsafe extern "C" {
    fn _mi_track_malloc_size_shim(p: *mut c_void, reqsize: usize, size: usize, zero: bool);
    fn _mi_track_free_size_shim(p: *mut c_void, size: usize);
    fn _mi_track_mem_defined_shim(p: *mut c_void, size: usize);
    fn _mi_track_mem_undefined_shim(p: *mut c_void, size: usize);
    fn _mi_track_mem_noaccess_shim(p: *mut c_void, size: usize);
}

/// # Safety
///
/// `p..p + size` must describe the allocation that should be reported to the
/// enabled tracking backend. `reqsize` must be the requested user size.
#[inline]
pub(crate) unsafe fn mi_track_malloc_size(p: *mut c_void, reqsize: usize, size: usize, zero: bool) {
    #[cfg(any(feature = "track-valgrind", feature = "track-asan"))]
    unsafe {
        _mi_track_malloc_size_shim(p, reqsize, size, zero);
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
pub(crate) unsafe fn mi_track_free_size(p: *mut c_void, size: usize) {
    #[cfg(any(feature = "track-valgrind", feature = "track-asan"))]
    unsafe {
        _mi_track_free_size_shim(p, size);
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
pub(crate) unsafe fn mi_track_mem_defined(p: *mut c_void, size: usize) {
    #[cfg(any(feature = "track-valgrind", feature = "track-asan"))]
    unsafe {
        _mi_track_mem_defined_shim(p, size);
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
pub(crate) unsafe fn mi_track_mem_undefined(p: *mut c_void, size: usize) {
    #[cfg(any(feature = "track-valgrind", feature = "track-asan"))]
    unsafe {
        _mi_track_mem_undefined_shim(p, size);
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
pub(crate) unsafe fn mi_track_mem_noaccess(p: *mut c_void, size: usize) {
    #[cfg(any(feature = "track-valgrind", feature = "track-asan"))]
    unsafe {
        _mi_track_mem_noaccess_shim(p, size);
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
pub(crate) unsafe fn mi_track_align(p: *mut c_void, _alignedp: *mut c_void, offset: usize, _size: usize) {
    unsafe { mi_track_mem_noaccess(p, offset) };
}

/// # Safety
///
/// `p` may be null. A non-null pointer must refer to a live allocation whose
/// usable size is at least `reqsize`.
#[inline]
pub(crate) unsafe fn mi_track_malloc(p: *mut c_void, reqsize: usize, zero: bool) {
    if p.is_null() {
        return;
    }
    if crate::types::MI_PADDING {
        let usable = unsafe { crate::allocator::free::mi_usable_size(p.cast_const()) };
        crate::internal::mi_assert_internal!(
            usable == reqsize
                || (reqsize == 0 && usable >= crate::core_types::RequestedSize::MIN_ZERO_SIZE)
        );
        if MI_TRACK_ENABLED {
            unsafe { mi_track_malloc_size(p, reqsize, usable, zero) };
        }
    } else if MI_TRACK_ENABLED {
        let usable = unsafe { crate::allocator::free::mi_usable_size(p.cast_const()) };
        crate::internal::mi_assert_internal!(usable >= reqsize);
        unsafe { mi_track_malloc_size(p, reqsize, usable, zero) };
    } else {
        crate::internal::mi_assert_internal!(
            unsafe { crate::allocator::free::mi_usable_size(p.cast_const()) } >= reqsize
        );
    }
}
