//! Declarations of the Darwin system library facts the PAL uses. No other file
//! declares an OS symbol, constant or layout for this backend.
//! `tests/sys_apple.rs` checks all of them against the `libc` crate.

#![allow(non_camel_case_types, non_upper_case_globals)]
// Miri substitutes the thread-local and lock building blocks, which leaves
// their bindings unused.
#![cfg_attr(miri, allow(dead_code))]

use core::ffi::{c_char, c_int, c_long, c_void};

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
compile_error!("src/pal/sys/apple.rs has no bindings for this architecture");

pub(crate) use core::ffi::c_ulong;
pub(crate) type ssize_t = isize;
pub(crate) type pthread_key_t = c_ulong;

pub(crate) const EINTR: c_int = 4;
pub(crate) const EAGAIN: c_int = 35;
#[cfg(any(test, rimalloc_errno))]
pub(crate) const ENOMEM: c_int = 12;
pub(crate) const EINVAL: c_int = 22;

pub(crate) const PROT_NONE: c_int = 0x00;
pub(crate) const PROT_READ: c_int = 0x01;
pub(crate) const PROT_WRITE: c_int = 0x02;
pub(crate) const MAP_PRIVATE: c_int = 0x02;
pub(crate) const MAP_ANONYMOUS: c_int = 0x1000;
pub(crate) const MAP_NORESERVE: c_int = 0x0040;
pub(crate) const MAP_FAILED: *mut c_void = core::ptr::without_provenance_mut(usize::MAX);
pub(crate) const MADV_DONTNEED: c_int = 4;
pub(crate) const MADV_FREE: c_int = 5;
pub(crate) const MADV_FREE_REUSABLE: c_int = 7;
pub(crate) const MADV_FREE_REUSE: c_int = 8;

pub(crate) type clockid_t = core::ffi::c_uint;
pub(crate) const CLOCK_MONOTONIC: clockid_t = 6;
pub(crate) const RUSAGE_SELF: c_int = 0;
pub(crate) const _SC_PAGESIZE: c_int = 29;

pub(crate) const MACH_TASK_BASIC_INFO: c_int = 20;
/// `sizeof(mach_task_basic_info) / sizeof(natural_t)`.
pub(crate) const MACH_TASK_BASIC_INFO_COUNT: u32 = 12;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct time_value_t {
    pub(crate) seconds: c_int,
    pub(crate) microseconds: c_int,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct mach_task_basic_info {
    pub(crate) virtual_size: u64,
    pub(crate) resident_size: u64,
    pub(crate) resident_size_max: u64,
    pub(crate) user_time: time_value_t,
    pub(crate) system_time: time_value_t,
    pub(crate) policy: c_int,
    pub(crate) suspend_count: c_int,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct timeval {
    pub(crate) tv_sec: c_long,
    pub(crate) tv_usec: c_int,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct timespec {
    pub(crate) tv_sec: c_long,
    pub(crate) tv_nsec: c_long,
}

#[repr(C)]
#[allow(clippy::struct_field_names)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct rusage {
    pub(crate) ru_utime: timeval,
    pub(crate) ru_stime: timeval,
    pub(crate) ru_maxrss: c_long,
    pub(crate) ru_ixrss: c_long,
    pub(crate) ru_idrss: c_long,
    pub(crate) ru_isrss: c_long,
    pub(crate) ru_minflt: c_long,
    pub(crate) ru_majflt: c_long,
    pub(crate) ru_nswap: c_long,
    pub(crate) ru_inblock: c_long,
    pub(crate) ru_oublock: c_long,
    pub(crate) ru_msgsnd: c_long,
    pub(crate) ru_msgrcv: c_long,
    pub(crate) ru_nsignals: c_long,
    pub(crate) ru_nvcsw: c_long,
    pub(crate) ru_nivcsw: c_long,
}

// A `no_std` binary links no C library by default, so name it here.
#[link(name = "System")]
unsafe extern "C" {
    pub(crate) fn __error() -> *mut c_int;
    pub(crate) fn abort() -> !;

    pub(crate) fn mmap(
        addr: *mut c_void,
        len: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        offset: i64,
    ) -> *mut c_void;
    pub(crate) fn munmap(addr: *mut c_void, len: usize) -> c_int;
    pub(crate) fn mprotect(addr: *mut c_void, len: usize, prot: c_int) -> c_int;
    pub(crate) fn madvise(addr: *mut c_void, len: usize, advice: c_int) -> c_int;

    pub(crate) fn write(fd: c_int, buf: *const c_void, count: usize) -> ssize_t;
    pub(crate) fn sysconf(name: c_int) -> c_long;
    pub(crate) fn clock_gettime(clk_id: clockid_t, tp: *mut timespec) -> c_int;
    pub(crate) fn getrusage(who: c_int, usage: *mut rusage) -> c_int;
    pub(crate) fn sched_yield() -> c_int;
    pub(crate) fn arc4random_buf(buf: *mut c_void, nbytes: usize);

    pub(crate) fn pthread_key_create(
        key: *mut pthread_key_t,
        dtor: Option<unsafe extern "C" fn(*mut c_void)>,
    ) -> c_int;
    pub(crate) fn pthread_key_delete(key: pthread_key_t) -> c_int;
    pub(crate) fn pthread_getspecific(key: pthread_key_t) -> *mut c_void;
    pub(crate) fn pthread_setspecific(key: pthread_key_t, value: *const c_void) -> c_int;
    #[cfg(not(rimalloc_osx_interpose))]
    pub(crate) fn pthread_atfork(
        prepare: Option<extern "C" fn()>,
        parent: Option<extern "C" fn()>,
        child: Option<extern "C" fn()>,
    ) -> c_int;

    pub(crate) fn os_unfair_lock_lock(lock: *mut u32);
    pub(crate) fn os_unfair_lock_trylock(lock: *mut u32) -> bool;
    pub(crate) fn os_unfair_lock_unlock(lock: *mut u32);

    pub(crate) fn _NSGetEnviron() -> *mut *mut *mut c_char;
    pub(crate) fn issetugid() -> c_int;
    pub(crate) static mach_task_self_: u32;
    pub(crate) fn task_info(
        target_task: u32,
        flavor: c_int,
        task_info_out: *mut c_int,
        task_info_out_cnt: *mut u32,
    ) -> c_int;

    pub(crate) static __dso_handle: u8;
    pub(crate) fn __cxa_atexit(
        function: extern "C" fn(*mut c_void),
        arg: *mut c_void,
        dso_handle: *const c_void,
    ) -> c_int;
}

/// The calling thread's `errno` slot.
#[inline]
pub(crate) fn errno_location() -> *mut c_int {
    // SAFETY: libSystem returns this thread's writable errno slot.
    unsafe { __error() }
}

/// The process environment block.
#[inline]
pub(crate) fn environ_block() -> *mut *mut c_char {
    // SAFETY: `_NSGetEnviron` returns the address of the process `environ`.
    unsafe { *_NSGetEnviron() }
}
