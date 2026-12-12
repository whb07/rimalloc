//! Checks every hand-written C library fact used on a gated hosted target
//! against the `libc` crate (PAL_SPEC.md gate G7).

use core::mem::{align_of, offset_of, size_of};

use super::*;

#[test]
fn constants_match_libc() {
    assert_eq!(R_OK, libc::R_OK);
    assert_eq!(RUSAGE_SELF, libc::RUSAGE_SELF);
    assert_eq!(MADV_DONTNEED, libc::MADV_DONTNEED);
    assert_eq!(MADV_FREE, libc::MADV_FREE);
    assert_eq!(MAP_ANONYMOUS, libc::MAP_ANON);
    assert_eq!(MAP_NORESERVE, libc::MAP_NORESERVE);
    assert_eq!(MAP_PRIVATE, libc::MAP_PRIVATE);
    assert_eq!(MAP_FAILED, libc::MAP_FAILED);
    assert_eq!(PROT_NONE, libc::PROT_NONE);
    assert_eq!(PROT_READ, libc::PROT_READ);
    assert_eq!(PROT_WRITE, libc::PROT_WRITE);
    assert_eq!(O_RDONLY, libc::O_RDONLY);
    assert_eq!(O_CLOEXEC, libc::O_CLOEXEC);
    assert_eq!(EINTR, libc::EINTR);
    assert_eq!(ENOSYS, libc::ENOSYS);
    assert_eq!(crate::types::EAGAIN, libc::EAGAIN);
    assert_eq!(crate::types::ENOMEM, libc::ENOMEM);
    assert_eq!(crate::types::EFAULT, libc::EFAULT);
    assert_eq!(crate::types::EINVAL, libc::EINVAL);
    assert_eq!(crate::types::EOVERFLOW, libc::EOVERFLOW);
    assert_eq!(crate::internal::atomic::EFAULT, libc::EFAULT);
    assert_eq!(_SC_PAGESIZE, libc::_SC_PAGESIZE);
    assert_eq!(_SC_PHYS_PAGES, libc::_SC_PHYS_PAGES);
    assert_eq!(CLOCK_REALTIME, libc::CLOCK_REALTIME as c_int);
    assert_eq!(CLOCK_MONOTONIC, libc::CLOCK_MONOTONIC as c_int);
}

#[cfg(target_os = "linux")]
#[test]
fn linux_constants_match_libc() {
    assert_eq!(GRND_NONBLOCK as c_uint, libc::GRND_NONBLOCK);
    assert_eq!(MPOL_PREFERRED, libc::MPOL_PREFERRED as c_ulong);
    assert_eq!(MADV_HUGEPAGE, libc::MADV_HUGEPAGE);
    assert_eq!(MADV_COLLAPSE, 25);
    assert_eq!(MAP_HUGETLB, libc::MAP_HUGETLB);
    assert_eq!(MAP_HUGE_SHIFT, libc::MAP_HUGE_SHIFT);
    assert_eq!(MAP_HUGE_2MB, libc::MAP_HUGE_2MB);
    assert_eq!(MAP_HUGE_1GB, libc::MAP_HUGE_1GB);
    assert_eq!(SYS_MBind, libc::SYS_mbind);
    assert_eq!(SYS_Getcpu, libc::SYS_getcpu);
    assert_eq!(SYS_Getrandom, libc::SYS_getrandom);
}

#[cfg(target_os = "macos")]
#[test]
fn darwin_constants_match_libc() {
    assert_eq!(MADV_FREE_REUSABLE, libc::MADV_FREE_REUSABLE);
    assert_eq!(MADV_FREE_REUSE, libc::MADV_FREE_REUSE);
}

#[test]
fn types_and_layouts_match_libc() {
    assert_eq!(size_of::<c_ulong>(), size_of::<libc::c_ulong>());
    assert_eq!(size_of::<ssize_t>(), size_of::<libc::ssize_t>());
    assert_eq!(size_of::<pthread_key_t>(), size_of::<libc::pthread_key_t>());
    assert_eq!(align_of::<pthread_key_t>(), align_of::<libc::pthread_key_t>());

    assert_eq!(size_of::<mi_timeval>(), size_of::<libc::timeval>());
    assert_eq!(align_of::<mi_timeval>(), align_of::<libc::timeval>());
    assert_eq!(offset_of!(mi_timeval, tv_sec), offset_of!(libc::timeval, tv_sec));
    assert_eq!(offset_of!(mi_timeval, tv_usec), offset_of!(libc::timeval, tv_usec));

    assert_eq!(size_of::<timespec>(), size_of::<libc::timespec>());
    assert_eq!(align_of::<timespec>(), align_of::<libc::timespec>());
    assert_eq!(offset_of!(timespec, tv_sec), offset_of!(libc::timespec, tv_sec));
    assert_eq!(offset_of!(timespec, tv_nsec), offset_of!(libc::timespec, tv_nsec));

    assert_eq!(size_of::<rusage>(), size_of::<libc::rusage>());
    assert_eq!(align_of::<rusage>(), align_of::<libc::rusage>());
    assert_eq!(offset_of!(rusage, ru_utime), offset_of!(libc::rusage, ru_utime));
    assert_eq!(offset_of!(rusage, ru_stime), offset_of!(libc::rusage, ru_stime));
    assert_eq!(offset_of!(rusage, ru_maxrss), offset_of!(libc::rusage, ru_maxrss));
    assert_eq!(offset_of!(rusage, ru_minflt), offset_of!(libc::rusage, ru_minflt));
    assert_eq!(offset_of!(rusage, ru_majflt), offset_of!(libc::rusage, ru_majflt));
    assert_eq!(offset_of!(rusage, ru_nivcsw), offset_of!(libc::rusage, ru_nivcsw));
}

/// The pthread mutex is the release-profile Linux lock; its storage must cover
/// the C library's `pthread_mutex_t` on every environment and architecture.
#[cfg(all(target_os = "linux", not(debug_assertions)))]
#[test]
fn linux_pthread_mutex_layout_matches_libc() {
    use crate::internal::atomic::pthread_mutex_t;
    assert_eq!(size_of::<pthread_mutex_t>(), size_of::<libc::pthread_mutex_t>());
    assert_eq!(align_of::<pthread_mutex_t>(), align_of::<libc::pthread_mutex_t>());
}
