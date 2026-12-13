//! Checks every fact in `sys/linux.rs` against the `libc` crate (PAL_SPEC.md
//! gate G7). The checks are constant assertions, so building the tests for a
//! target verifies them.

use core::mem::{align_of, offset_of, size_of};

use crate::pal::backend::sys;

const _: () = {
    assert!(sys::EINTR == libc::EINTR);
    assert!(sys::EAGAIN == libc::EAGAIN);
    assert!(sys::ENOMEM == libc::ENOMEM);
    assert!(sys::EFAULT == libc::EFAULT);
    assert!(sys::EINVAL == libc::EINVAL);
    #[cfg(target_os = "linux")]
    assert!(sys::ENOSYS == libc::ENOSYS);
    assert!(sys::EOVERFLOW == libc::EOVERFLOW);
    assert!(sys::PROT_NONE == libc::PROT_NONE);
    assert!(sys::PROT_READ == libc::PROT_READ);
    assert!(sys::PROT_WRITE == libc::PROT_WRITE);
    assert!(sys::MAP_PRIVATE == libc::MAP_PRIVATE);
    assert!(sys::MAP_ANONYMOUS == libc::MAP_ANONYMOUS);
    assert!(sys::MAP_NORESERVE == libc::MAP_NORESERVE);
    assert!(sys::MAP_HUGETLB == libc::MAP_HUGETLB);
    assert!(sys::MAP_HUGE_SHIFT == libc::MAP_HUGE_SHIFT);
    // The `libc` crate has no named huge-page sizes for bionic; they are the
    // kernel's `log2(size) << MAP_HUGE_SHIFT`.
    assert!(sys::MAP_HUGE_2MB == 21 << libc::MAP_HUGE_SHIFT);
    assert!(sys::MAP_HUGE_1GB == 30 << libc::MAP_HUGE_SHIFT);
    assert!(sys::MADV_DONTNEED == libc::MADV_DONTNEED);
    assert!(sys::MADV_FREE == libc::MADV_FREE);
    assert!(sys::MADV_HUGEPAGE == libc::MADV_HUGEPAGE);
    // The `libc` crate defines `MADV_COLLAPSE` on glibc only; musl and bionic
    // omit it, and the value is the kernel's on every architecture.
    #[cfg(target_env = "gnu")]
    assert!(sys::MADV_COLLAPSE == libc::MADV_COLLAPSE);
    #[cfg(not(target_env = "gnu"))]
    assert!(sys::MADV_COLLAPSE == 25);
    assert!(sys::MPOL_PREFERRED == libc::MPOL_PREFERRED as sys::c_ulong);
    assert!(sys::O_RDONLY == libc::O_RDONLY);
    assert!(sys::O_CLOEXEC == libc::O_CLOEXEC);
    assert!(sys::R_OK == libc::R_OK);
    assert!(sys::CLOCK_MONOTONIC == libc::CLOCK_MONOTONIC);
    #[cfg(target_os = "linux")]
    assert!(sys::GRND_NONBLOCK == libc::GRND_NONBLOCK);
    assert!(sys::RUSAGE_SELF == libc::RUSAGE_SELF);
    assert!(sys::FUTEX_WAIT_PRIVATE == libc::FUTEX_WAIT | libc::FUTEX_PRIVATE_FLAG);
    assert!(sys::FUTEX_WAKE_PRIVATE == libc::FUTEX_WAKE | libc::FUTEX_PRIVATE_FLAG);
    assert!(sys::SYS_futex == libc::SYS_futex);
    assert!(sys::SYS_mbind == libc::SYS_mbind);
    assert!(sys::SYS_getcpu == libc::SYS_getcpu);
    #[cfg(target_os = "linux")]
    assert!(sys::SYS_getrandom == libc::SYS_getrandom);
    assert!(sys::_SC_PAGESIZE == libc::_SC_PAGESIZE);
    assert!(sys::_SC_PHYS_PAGES == libc::_SC_PHYS_PAGES);
    assert!(sys::_PC_PATH_MAX == libc::_PC_PATH_MAX);
    assert!(size_of::<sys::c_ulong>() == size_of::<libc::c_ulong>());
    assert!(size_of::<sys::ssize_t>() == size_of::<libc::ssize_t>());
    assert!(size_of::<sys::c_wchar>() == size_of::<libc::wchar_t>());
    assert!(align_of::<sys::c_wchar>() == align_of::<libc::wchar_t>());
    assert!(size_of::<sys::pthread_key_t>() == size_of::<libc::pthread_key_t>());
    assert!(align_of::<sys::pthread_key_t>() == align_of::<libc::pthread_key_t>());
    assert!(size_of::<sys::timeval>() == size_of::<libc::timeval>());
    assert!(align_of::<sys::timeval>() == align_of::<libc::timeval>());
    assert!(offset_of!(sys::timeval, tv_sec) == offset_of!(libc::timeval, tv_sec));
    assert!(offset_of!(sys::timeval, tv_usec) == offset_of!(libc::timeval, tv_usec));
    assert!(size_of::<sys::timespec>() == size_of::<libc::timespec>());
    assert!(align_of::<sys::timespec>() == align_of::<libc::timespec>());
    assert!(offset_of!(sys::timespec, tv_sec) == offset_of!(libc::timespec, tv_sec));
    assert!(offset_of!(sys::timespec, tv_nsec) == offset_of!(libc::timespec, tv_nsec));
    assert!(size_of::<sys::rusage>() == size_of::<libc::rusage>());
    assert!(align_of::<sys::rusage>() == align_of::<libc::rusage>());
    assert!(offset_of!(sys::rusage, ru_utime) == offset_of!(libc::rusage, ru_utime));
    assert!(offset_of!(sys::rusage, ru_stime) == offset_of!(libc::rusage, ru_stime));
    assert!(offset_of!(sys::rusage, ru_maxrss) == offset_of!(libc::rusage, ru_maxrss));
    assert!(offset_of!(sys::rusage, ru_majflt) == offset_of!(libc::rusage, ru_majflt));
    assert!(offset_of!(sys::rusage, ru_nivcsw) == offset_of!(libc::rusage, ru_nivcsw));
};

/// Pointer-valued constants cannot be compared in a constant.
#[test]
fn pointer_constants_match_libc() {
    assert_eq!(sys::MAP_FAILED, libc::MAP_FAILED);
    assert_eq!(sys::RTLD_DEFAULT, libc::RTLD_DEFAULT);
}

/// The direct `futex` call reports errors in its result and leaves `errno`
/// alone, which is what lets `free` take the lock built on it.
#[test]
fn futex_leaves_errno_untouched() {
    let word = core::sync::atomic::AtomicU32::new(1);
    // SAFETY: `word` is a live futex word; a wait on a value it does not hold
    // returns `EAGAIN` at once, and a wake with no waiters returns zero.
    unsafe {
        *sys::errno_location() = 12345;
        assert_eq!(
            sys::futex(word.as_ptr(), sys::FUTEX_WAIT_PRIVATE, 2),
            -(sys::EAGAIN as isize)
        );
        assert_eq!(sys::futex(word.as_ptr(), sys::FUTEX_WAKE_PRIVATE, 1), 0);
        assert_eq!(*sys::errno_location(), 12345);
        *sys::errno_location() = 0;
    }
}
