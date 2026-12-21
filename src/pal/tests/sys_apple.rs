//! Checks every fact in `sys/apple.rs` against the `libc` crate.
//! The checks are constant assertions, so building the tests for a
//! target verifies them.

use core::mem::{align_of, offset_of, size_of};

use crate::pal::backend::sys;

const _: () = {
    assert!(sys::EINTR == libc::EINTR);
    assert!(sys::EAGAIN == libc::EAGAIN);
    assert!(sys::ENOMEM == libc::ENOMEM);
    assert!(sys::EINVAL == libc::EINVAL);
    assert!(sys::PROT_NONE == libc::PROT_NONE);
    assert!(sys::PROT_READ == libc::PROT_READ);
    assert!(sys::PROT_WRITE == libc::PROT_WRITE);
    assert!(sys::MAP_PRIVATE == libc::MAP_PRIVATE);
    assert!(sys::MAP_ANONYMOUS == libc::MAP_ANON);
    assert!(sys::MAP_NORESERVE == libc::MAP_NORESERVE);
    assert!(sys::MADV_DONTNEED == libc::MADV_DONTNEED);
    assert!(sys::MADV_FREE == libc::MADV_FREE);
    assert!(sys::MADV_FREE_REUSABLE == libc::MADV_FREE_REUSABLE);
    assert!(sys::MADV_FREE_REUSE == libc::MADV_FREE_REUSE);
    assert!(sys::CLOCK_MONOTONIC == libc::CLOCK_MONOTONIC);
    assert!(sys::RUSAGE_SELF == libc::RUSAGE_SELF);
    assert!(sys::_SC_PAGESIZE == libc::_SC_PAGESIZE);
    assert!(sys::MACH_TASK_BASIC_INFO as u32 == libc::MACH_TASK_BASIC_INFO);
    assert!(sys::MACH_TASK_BASIC_INFO_COUNT == libc::MACH_TASK_BASIC_INFO_COUNT);
    assert!(size_of::<sys::c_ulong>() == size_of::<libc::c_ulong>());
    assert!(size_of::<sys::ssize_t>() == size_of::<libc::ssize_t>());
    assert!(size_of::<sys::pthread_key_t>() == size_of::<libc::pthread_key_t>());
    assert!(align_of::<sys::pthread_key_t>() == align_of::<libc::pthread_key_t>());
    assert!(size_of::<u32>() == size_of::<libc::os_unfair_lock>());
    assert!(align_of::<u32>() == align_of::<libc::os_unfair_lock>());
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
    assert!(size_of::<sys::time_value_t>() == size_of::<libc::time_value_t>());
    assert!(align_of::<sys::time_value_t>() == align_of::<libc::time_value_t>());
    assert!(size_of::<sys::mach_task_basic_info>() == size_of::<libc::mach_task_basic_info>());
    assert!(
        offset_of!(sys::mach_task_basic_info, virtual_size)
            == offset_of!(libc::mach_task_basic_info, virtual_size)
    );
    assert!(
        offset_of!(sys::mach_task_basic_info, resident_size)
            == offset_of!(libc::mach_task_basic_info, resident_size)
    );
    assert!(
        offset_of!(sys::mach_task_basic_info, resident_size_max)
            == offset_of!(libc::mach_task_basic_info, resident_size_max)
    );
    assert!(
        offset_of!(sys::mach_task_basic_info, user_time)
            == offset_of!(libc::mach_task_basic_info, user_time)
    );
    assert!(
        offset_of!(sys::mach_task_basic_info, system_time)
            == offset_of!(libc::mach_task_basic_info, system_time)
    );
    assert!(
        offset_of!(sys::mach_task_basic_info, policy)
            == offset_of!(libc::mach_task_basic_info, policy)
    );
    assert!(
        offset_of!(sys::mach_task_basic_info, suspend_count)
            == offset_of!(libc::mach_task_basic_info, suspend_count)
    );
};

/// Pointer-valued constants cannot be compared in a constant.
#[test]
fn pointer_constants_match_libc() {
    assert_eq!(sys::MAP_FAILED, libc::MAP_FAILED);
    let _: unsafe extern "C" fn() -> core::ffi::c_int = sys::issetugid;
    let _: unsafe extern "C" fn() -> core::ffi::c_int = libc::issetugid;
}
