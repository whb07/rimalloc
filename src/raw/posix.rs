//! POSIX aligned-allocation helpers for C/libc interposition.

#[cfg(any(test, rimalloc_export_libc_aliases, rimalloc_osx_interpose))]
use super::finish_aligned;
use crate::allocator::alloc::aligned::alloc_aligned;
use crate::allocator::ptr::ptr_is_aligned;
use crate::internal::alloc_debug_assert;
use crate::pal::{ActivePal as P, EINVAL, ENOMEM};
use core::ffi::{c_int, c_void};
use core::mem::size_of;
#[cfg(any(test, rimalloc_export_libc_aliases))]
use core::ptr;

/// # Safety
///
/// `p` must be valid for writing one pointer. On success the written pointer
/// must be released through mimalloc-compatible free APIs.
pub(super) unsafe fn posix_memalign(p: *mut *mut c_void, alignment: usize, size: usize) -> c_int {
    if p.is_null() {
        return EINVAL;
    }
    if !alignment.is_multiple_of(size_of::<*mut c_void>()) {
        return EINVAL;
    }
    if !alignment.is_power_of_two() {
        return EINVAL;
    }
    // The alignment is valid here, so a null result is overflow or out of
    // memory. `posix_memalign` reports through its result and leaves `errno`
    // as it was, whatever the OS calls underneath did to it.
    let saved_errno = crate::pal::get_errno();
    let q = unsafe { alloc_aligned::<P>(size, alignment) };
    crate::pal::set_errno(saved_errno);
    if q.is_null() {
        return ENOMEM;
    }
    alloc_debug_assert!(ptr_is_aligned(q, alignment));
    unsafe { *p = q };
    0
}

/// # Safety
///
/// The returned pointer, when non-null, must be released through
/// mimalloc-compatible free APIs.
#[cfg(any(test, rimalloc_export_libc_aliases, rimalloc_osx_interpose))]
pub(super) unsafe fn memalign(alignment: usize, size: usize) -> *mut c_void {
    let p = finish_aligned(unsafe { alloc_aligned::<P>(size, alignment) }, alignment);
    if !p.is_null() {
        alloc_debug_assert!(ptr_is_aligned(p, alignment));
    }
    p
}

/// # Safety
///
/// The returned pointer, when non-null, must be released through
/// mimalloc-compatible free APIs.
#[cfg(any(rimalloc_export_libc_aliases, rimalloc_osx_interpose))]
pub(super) unsafe fn valloc(size: usize) -> *mut c_void {
    unsafe { memalign(crate::allocator::os::page_size::<P>(), size) }
}

/// # Safety
///
/// The returned pointer, when non-null, must be released through
/// mimalloc-compatible free APIs.
#[cfg(any(test, rimalloc_export_libc_aliases))]
pub(super) unsafe fn pvalloc(size: usize) -> *mut c_void {
    let psize = crate::allocator::os::page_size::<P>();
    alloc_debug_assert!(psize.is_power_of_two());
    let mask = psize - 1;
    let Some(asize) = size.max(1).checked_add(mask).map(|v| v & !mask) else {
        crate::pal::set_errno(ENOMEM);
        return ptr::null_mut();
    };
    unsafe { memalign(psize, asize) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::allocator::free::{free, usable_size};

    #[test]
    fn posix_memalign_enforces_alignment_and_rejects_invalid_alignments() {
        for exp in 3..=14 {
            let align = 1usize << exp;
            let mut out = ptr::null_mut();
            let rc = unsafe { posix_memalign(&mut out, align, align * 2) };
            assert_eq!(rc, 0);
            assert!(!out.is_null());
            assert_eq!((out as usize) % align, 0);
            assert!(unsafe { usable_size::<P>(out) } >= align * 2);
            unsafe { free::<P>(out) };
        }

        let sentinel = ptr::without_provenance_mut::<c_void>(0x1234);
        crate::pal::set_errno(42);
        let expected_42 = crate::pal::get_errno();
        for bad_align in [0usize, 1, 2, 3, 4, 12, 24, 48] {
            if bad_align >= size_of::<*mut c_void>() && bad_align.is_power_of_two() {
                continue;
            }
            let mut out = sentinel;
            assert_eq!(unsafe { posix_memalign(&mut out, bad_align, 64) }, EINVAL);
            assert_eq!(crate::pal::get_errno(), expected_42);
            assert_eq!(out, sentinel);
        }

        // POSIX requires `posix_memalign` to return error numbers directly
        // without modifying `errno` on either success or failure.
        crate::pal::set_errno(37);
        let expected_37 = crate::pal::get_errno();
        let mut out = ptr::null_mut();
        assert_eq!(unsafe { posix_memalign(&mut out, 64, 128) }, 0);
        assert_eq!(crate::pal::get_errno(), expected_37);
        unsafe { free::<P>(out) };

        let mut fail_out = sentinel;
        crate::pal::set_errno(37);
        assert_eq!(
            unsafe { posix_memalign(&mut fail_out, 64, usize::MAX - 16) },
            ENOMEM
        );
        assert_eq!(crate::pal::get_errno(), expected_37);
        assert_eq!(fail_out, sentinel);

        // Also verify an OS-level OOM (past layout validation, reaching `mmap`)
        // leaves `errno` untouched.
        if cfg!(not(miri)) {
            let mut oom_out = sentinel;
            crate::pal::set_errno(37);
            assert_eq!(
                unsafe { posix_memalign(&mut oom_out, 64, 1usize << 50) },
                ENOMEM
            );
            assert_eq!(crate::pal::get_errno(), expected_37);
            assert_eq!(oom_out, sentinel);
        }
    }

    #[test]
    fn pvalloc_zero_allocates_one_page_and_overflow_sets_enomem() {
        let psize = crate::allocator::os::page_size::<P>();
        let p = unsafe { pvalloc(0) };
        assert!(!p.is_null());
        assert_eq!((p as usize) % psize, 0);
        assert!(unsafe { usable_size::<P>(p) } >= psize);
        unsafe { free::<P>(p) };

        let p1 = unsafe { pvalloc(1) };
        assert!(!p1.is_null());
        assert_eq!((p1 as usize) % psize, 0);
        assert!(unsafe { usable_size::<P>(p1) } >= psize);
        unsafe { free::<P>(p1) };

        let overflow = unsafe { pvalloc(usize::MAX) };
        assert!(overflow.is_null());
    }
}
