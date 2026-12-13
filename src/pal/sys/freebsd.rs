//! Declarations of the FreeBSD system library facts the PAL uses. No other
//! file declares an OS symbol, constant or layout for this backend
//! (PAL_SPEC.md section 9). `sys_freebsd.rs` checks them against the `libc`
//! crate.

#![allow(non_camel_case_types, non_upper_case_globals)]
// Miri substitutes the thread-local and lock building blocks, which leaves
// their bindings unused.
#![cfg_attr(miri, allow(dead_code))]

use core::ffi::{c_char, c_int, c_long, c_void};

#[cfg(not(target_arch = "x86_64"))]
compile_error!("src/pal/sys/freebsd.rs has no bindings for this architecture");

pub(crate) type c_ulong = u64;
pub(crate) type ssize_t = isize;
/// C `wchar_t`.
pub type c_wchar = i32;
pub(crate) type pthread_key_t = c_int;

pub(crate) const EINTR: c_int = 4;
pub(crate) const EAGAIN: c_int = 35;
pub(crate) const ENOMEM: c_int = 12;
pub(crate) const EFAULT: c_int = 14;
pub(crate) const EINVAL: c_int = 22;
pub(crate) const EOVERFLOW: c_int = 84;

pub(crate) const PROT_NONE: c_int = 0x00;
pub(crate) const PROT_READ: c_int = 0x01;
pub(crate) const PROT_WRITE: c_int = 0x02;
pub(crate) const MAP_PRIVATE: c_int = 0x02;
pub(crate) const MAP_ANONYMOUS: c_int = 0x1000;
pub(crate) const MAP_FAILED: *mut c_void = usize::MAX as *mut c_void;
pub(crate) const MADV_DONTNEED: c_int = 4;
pub(crate) const MADV_FREE: c_int = 5;

pub(crate) type clockid_t = c_int;
pub(crate) const CLOCK_MONOTONIC: clockid_t = 4;
pub(crate) const RUSAGE_SELF: c_int = 0;
pub(crate) const _SC_PAGESIZE: c_int = 47;
pub(crate) const _SC_PHYS_PAGES: c_int = 121;
pub(crate) const _PC_PATH_MAX: c_int = 5;
pub(crate) const RTLD_DEFAULT: *mut c_void = -2_isize as *mut c_void;

pub(crate) const UMTX_OP_WAIT_UINT_PRIVATE: c_int = 15;
pub(crate) const UMTX_OP_WAKE_PRIVATE: c_int = 16;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct timeval {
    pub(crate) tv_sec: i64,
    pub(crate) tv_usec: c_long,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct timespec {
    pub(crate) tv_sec: i64,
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

// A `no_std` binary links no C library by default, so name it here. The
// thread library provides the real `pthread` entry points.
#[link(name = "c")]
#[link(name = "pthread")]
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
    pub(crate) fn getenv(name: *const c_char) -> *const c_char;
    pub(crate) fn sysconf(name: c_int) -> c_long;
    pub(crate) fn pathconf(path: *const c_char, name: c_int) -> c_long;
    pub(crate) fn realpath(path: *const c_char, resolved: *mut c_char) -> *mut c_char;
    pub(crate) fn clock_gettime(clk_id: clockid_t, tp: *mut timespec) -> c_int;
    pub(crate) fn getrusage(who: c_int, usage: *mut rusage) -> c_int;
    pub(crate) fn sched_yield() -> c_int;
    pub(crate) fn arc4random_buf(buf: *mut c_void, nbytes: usize);
    pub(crate) fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;

    pub(crate) fn pthread_key_create(
        key: *mut pthread_key_t,
        dtor: Option<unsafe extern "C" fn(*mut c_void)>,
    ) -> c_int;
    pub(crate) fn pthread_key_delete(key: pthread_key_t) -> c_int;
    pub(crate) fn pthread_setspecific(key: pthread_key_t, value: *const c_void) -> c_int;
    pub(crate) fn pthread_atfork(
        prepare: Option<extern "C" fn()>,
        parent: Option<extern "C" fn()>,
        child: Option<extern "C" fn()>,
    ) -> c_int;

    pub(crate) fn _umtx_op(
        obj: *mut c_void,
        op: c_int,
        val: c_ulong,
        uaddr: *mut c_void,
        uaddr2: *mut c_void,
    ) -> c_int;

    pub(crate) static mut environ: *mut *mut c_char;
    #[link_name = "__stdoutp"]
    pub(crate) static mut stdout: *mut c_void;
    #[link_name = "__stderrp"]
    pub(crate) static mut stderr: *mut c_void;
}

/// The calling thread's `errno` slot.
#[inline]
pub(crate) fn errno_location() -> *mut c_int {
    // SAFETY: the C library returns this thread's writable errno slot.
    unsafe { __error() }
}

/// The process environment block.
#[inline]
pub(crate) fn environ_block() -> *mut *mut c_char {
    // SAFETY: reads the C library's `environ` pointer by value.
    unsafe { environ }
}

/// Sleeps while `*uaddr == expected`. May return early. `errno` is left as it
/// was: `free` reaches the lock that uses this.
///
/// # Safety
///
/// `uaddr` must point to a live word.
#[inline]
pub(crate) unsafe fn futex_wait(uaddr: *const u32, expected: u32) {
    unsafe {
        let saved = *__error();
        let _ = _umtx_op(
            uaddr.cast_mut().cast(),
            UMTX_OP_WAIT_UINT_PRIVATE,
            c_ulong::from(expected),
            core::ptr::null_mut(),
            core::ptr::null_mut(),
        );
        *__error() = saved;
    }
}

/// Wakes up to `count` threads sleeping on `uaddr`, leaving `errno` as it was.
///
/// # Safety
///
/// `uaddr` must point to a live word.
#[inline]
pub(crate) unsafe fn futex_wake(uaddr: *const u32, count: u32) {
    unsafe {
        let saved = *__error();
        let _ = _umtx_op(
            uaddr.cast_mut().cast(),
            UMTX_OP_WAKE_PRIVATE,
            c_ulong::from(count),
            core::ptr::null_mut(),
            core::ptr::null_mut(),
        );
        *__error() = saved;
    }
}
