//! Checks every fact in `sys/linux.rs` against the `libc` crate (PAL_SPEC.md
//! gate G7).

use core::ffi::c_int;
use core::mem::{align_of, offset_of, size_of};

use crate::pal::backend::sys;

#[test]
fn constants_match_libc() {
    assert_eq!(sys::EINTR, libc::EINTR);
    assert_eq!(sys::EAGAIN, libc::EAGAIN);
    assert_eq!(sys::ENOMEM, libc::ENOMEM);
    assert_eq!(sys::EFAULT, libc::EFAULT);
    assert_eq!(sys::EINVAL, libc::EINVAL);
    assert_eq!(sys::ENOSYS, libc::ENOSYS);
    assert_eq!(sys::EOVERFLOW, libc::EOVERFLOW);

    assert_eq!(sys::PROT_NONE, libc::PROT_NONE);
    assert_eq!(sys::PROT_READ, libc::PROT_READ);
    assert_eq!(sys::PROT_WRITE, libc::PROT_WRITE);
    assert_eq!(sys::MAP_PRIVATE, libc::MAP_PRIVATE);
    assert_eq!(sys::MAP_ANONYMOUS, libc::MAP_ANONYMOUS);
    assert_eq!(sys::MAP_NORESERVE, libc::MAP_NORESERVE);
    assert_eq!(sys::MAP_HUGETLB, libc::MAP_HUGETLB);
    assert_eq!(sys::MAP_HUGE_SHIFT, libc::MAP_HUGE_SHIFT);
    assert_eq!(sys::MAP_HUGE_2MB, libc::MAP_HUGE_2MB);
    assert_eq!(sys::MAP_HUGE_1GB, libc::MAP_HUGE_1GB);
    assert_eq!(sys::MAP_FAILED, libc::MAP_FAILED);
    assert_eq!(sys::MADV_DONTNEED, libc::MADV_DONTNEED);
    assert_eq!(sys::MADV_FREE, libc::MADV_FREE);
    assert_eq!(sys::MADV_HUGEPAGE, libc::MADV_HUGEPAGE);
    // The `libc` crate has no `MADV_COLLAPSE` for musl; the value is the
    // kernel's on every architecture.
    assert_eq!(sys::MADV_COLLAPSE, 25);
    assert_eq!(sys::MPOL_PREFERRED, libc::MPOL_PREFERRED as sys::c_ulong);

    assert_eq!(sys::O_RDONLY, libc::O_RDONLY);
    assert_eq!(sys::O_CLOEXEC, libc::O_CLOEXEC);
    assert_eq!(sys::R_OK, libc::R_OK);
    assert_eq!(sys::CLOCK_MONOTONIC, libc::CLOCK_MONOTONIC as c_int);
    assert_eq!(sys::GRND_NONBLOCK, libc::GRND_NONBLOCK);
    assert_eq!(sys::RUSAGE_SELF, libc::RUSAGE_SELF);

    assert_eq!(sys::FUTEX_WAIT_PRIVATE, libc::FUTEX_WAIT | libc::FUTEX_PRIVATE_FLAG);
    assert_eq!(sys::FUTEX_WAKE_PRIVATE, libc::FUTEX_WAKE | libc::FUTEX_PRIVATE_FLAG);
    assert_eq!(sys::SYS_futex, libc::SYS_futex);
    assert_eq!(sys::SYS_mbind, libc::SYS_mbind);
    assert_eq!(sys::SYS_getcpu, libc::SYS_getcpu);
    assert_eq!(sys::SYS_getrandom, libc::SYS_getrandom);

    assert_eq!(sys::_SC_PAGESIZE, libc::_SC_PAGESIZE);
    assert_eq!(sys::_SC_PHYS_PAGES, libc::_SC_PHYS_PAGES);
    assert_eq!(sys::_PC_PATH_MAX, libc::_PC_PATH_MAX);
    assert_eq!(sys::RTLD_DEFAULT, libc::RTLD_DEFAULT);
}

#[test]
fn types_and_layouts_match_libc() {
    assert_eq!(size_of::<sys::c_ulong>(), size_of::<libc::c_ulong>());
    assert_eq!(size_of::<sys::ssize_t>(), size_of::<libc::ssize_t>());
    assert_eq!(size_of::<sys::c_wchar>(), size_of::<libc::wchar_t>());
    assert_eq!(align_of::<sys::c_wchar>(), align_of::<libc::wchar_t>());
    assert_eq!(size_of::<sys::pthread_key_t>(), size_of::<libc::pthread_key_t>());
    assert_eq!(align_of::<sys::pthread_key_t>(), align_of::<libc::pthread_key_t>());

    assert_eq!(size_of::<sys::timeval>(), size_of::<libc::timeval>());
    assert_eq!(align_of::<sys::timeval>(), align_of::<libc::timeval>());
    assert_eq!(offset_of!(sys::timeval, tv_sec), offset_of!(libc::timeval, tv_sec));
    assert_eq!(offset_of!(sys::timeval, tv_usec), offset_of!(libc::timeval, tv_usec));

    assert_eq!(size_of::<sys::timespec>(), size_of::<libc::timespec>());
    assert_eq!(align_of::<sys::timespec>(), align_of::<libc::timespec>());
    assert_eq!(offset_of!(sys::timespec, tv_sec), offset_of!(libc::timespec, tv_sec));
    assert_eq!(offset_of!(sys::timespec, tv_nsec), offset_of!(libc::timespec, tv_nsec));

    assert_eq!(size_of::<sys::rusage>(), size_of::<libc::rusage>());
    assert_eq!(align_of::<sys::rusage>(), align_of::<libc::rusage>());
    assert_eq!(offset_of!(sys::rusage, ru_utime), offset_of!(libc::rusage, ru_utime));
    assert_eq!(offset_of!(sys::rusage, ru_stime), offset_of!(libc::rusage, ru_stime));
    assert_eq!(offset_of!(sys::rusage, ru_maxrss), offset_of!(libc::rusage, ru_maxrss));
    assert_eq!(offset_of!(sys::rusage, ru_majflt), offset_of!(libc::rusage, ru_majflt));
    assert_eq!(offset_of!(sys::rusage, ru_nivcsw), offset_of!(libc::rusage, ru_nivcsw));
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
