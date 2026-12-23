//! POSIX aligned-allocation helpers for C/libc interposition.

use super::finish_aligned;
use crate::pal::{ActivePal as P, EINVAL, ENOMEM};
use core::ffi::{c_int, c_void};
use core::mem::size_of;
#[cfg(any(test, rimalloc_export_libc_aliases))]
use core::ptr;
use rimalloc_core::__raw::alloc::aligned::alloc_aligned;
use rimalloc_core::__raw::ptr::ptr_is_aligned;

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
    debug_assert!(ptr_is_aligned(q, alignment));
    unsafe { *p = q };
    0
}

/// # Safety
///
/// The returned pointer, when non-null, must be released through
/// mimalloc-compatible free APIs.
pub(super) unsafe fn memalign(alignment: usize, size: usize) -> *mut c_void {
    let p = finish_aligned(unsafe { alloc_aligned::<P>(size, alignment) }, alignment);
    if !p.is_null() {
        debug_assert!(ptr_is_aligned(p, alignment));
    }
    p
}

/// # Safety
///
/// The returned pointer, when non-null, must be released through
/// mimalloc-compatible free APIs.
#[cfg(any(rimalloc_export_libc_aliases, rimalloc_osx_interpose))]
pub(super) unsafe fn valloc(size: usize) -> *mut c_void {
    unsafe {
        memalign(
            rimalloc_core::__raw::os::load_mem_config::<P>().page_size(),
            size,
        )
    }
}

/// # Safety
///
/// The returned pointer, when non-null, must be released through
/// mimalloc-compatible free APIs.
#[cfg(any(test, rimalloc_export_libc_aliases))]
pub(super) unsafe fn pvalloc(size: usize) -> *mut c_void {
    let psize = rimalloc_core::__raw::os::load_mem_config::<P>().page_size();
    debug_assert!(psize.is_power_of_two());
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
    use rimalloc_core::__raw::free::{free, usable_size};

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
        let psize = rimalloc_core::__raw::os::load_mem_config::<P>().page_size();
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

        // Rounding `usize::MAX` up to a page overflows: null with `ENOMEM`,
        // and the largest size that still rounds is refused the same way by
        // the allocation itself.
        for size in [usize::MAX, usize::MAX - psize + 1, usize::MAX - psize] {
            crate::pal::set_errno(0);
            assert!(unsafe { pvalloc(size) }.is_null(), "size {size:#x}");
            assert_eq!(crate::pal::get_errno(), ENOMEM, "size {size:#x}");
        }
    }
}
