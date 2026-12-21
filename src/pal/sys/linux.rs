//! Declarations of the Linux kernel and C library facts the PAL uses. No other
//! file declares an OS symbol, constant or layout for this backend.
//!
//! Kernel ABI facts are keyed by architecture, C library facts by environment
//! (glibc, musl, or Android's bionic) and architecture. A fact with no `cfg` holds on every combination the guard
//! below admits; `tests/sys_linux.rs` checks all of them against the `libc` crate.

#![allow(non_camel_case_types, non_upper_case_globals)]
// Miri substitutes the thread-local and lock building blocks, which leaves
// their bindings unused.
#![cfg_attr(miri, allow(dead_code))]

#[cfg(any(
    all(target_os = "linux", not(miri)),
    all(target_arch = "aarch64", target_feature = "lse")
))]
pub(crate) use core::ffi::c_ulong;
use core::ffi::{c_char, c_int, c_long, c_void};

// The combinations every fact below has been checked for. A new one adds its
// arms, and its name here, before it compiles.
#[cfg(not(any(
    all(
        target_os = "linux",
        any(target_env = "gnu", target_env = "musl"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "linux", target_env = "gnu", target_arch = "riscv64"),
    all(target_os = "android", target_arch = "aarch64")
)))]
compile_error!("src/pal/sys/linux.rs has no bindings for this architecture and C library");

pub(crate) type ssize_t = isize;
#[cfg(target_os = "linux")]
pub(crate) type pthread_key_t = core::ffi::c_uint;
#[cfg(target_os = "android")]
pub(crate) type pthread_key_t = c_int;

// Kernel: errno.
#[cfg(target_os = "linux")]
pub(crate) const EPERM: c_int = 1;
pub(crate) const EINTR: c_int = 4;
pub(crate) const EAGAIN: c_int = 11;
#[cfg(any(test, rimalloc_errno))]
pub(crate) const ENOMEM: c_int = 12;
pub(crate) const EINVAL: c_int = 22;
#[cfg(target_os = "linux")]
pub(crate) const ENOSYS: c_int = 38;

// Kernel: memory mapping.
pub(crate) const PROT_NONE: c_int = 0x00;
pub(crate) const PROT_READ: c_int = 0x01;
pub(crate) const PROT_WRITE: c_int = 0x02;
pub(crate) const MAP_PRIVATE: c_int = 0x02;
pub(crate) const MAP_ANONYMOUS: c_int = 0x20;
pub(crate) const MAP_NORESERVE: c_int = 0x4000;
pub(crate) const MAP_HUGETLB: c_int = 0x40000;
pub(crate) const MAP_HUGE_SHIFT: c_int = 26;
pub(crate) const MAP_HUGE_2MB: c_int = 21 << MAP_HUGE_SHIFT;
pub(crate) const MAP_FAILED: *mut c_void = core::ptr::without_provenance_mut(usize::MAX);
pub(crate) const MADV_DONTNEED: c_int = 4;
pub(crate) const MADV_FREE: c_int = 8;
pub(crate) const MADV_HUGEPAGE: c_int = 14;
pub(crate) const MADV_COLLAPSE: c_int = 25;
// Kernel: NUMA memory policy (`include/uapi/linux/mempolicy.h`).
#[cfg(target_os = "linux")]
pub(crate) const MPOL_DEFAULT: c_int = 0;
#[cfg(target_os = "linux")]
pub(crate) const MPOL_PREFERRED: c_int = 1;
#[cfg(target_os = "linux")]
pub(crate) const MPOL_BIND: c_int = 2;
#[cfg(target_os = "linux")]
pub(crate) const MPOL_INTERLEAVE: c_int = 3;
#[cfg(target_os = "linux")]
pub(crate) const MPOL_LOCAL: c_int = 4;
#[cfg(target_os = "linux")]
pub(crate) const MPOL_PREFERRED_MANY: c_int = 5;
#[cfg(target_os = "linux")]
pub(crate) const MPOL_WEIGHTED_INTERLEAVE: c_int = 6;
#[cfg(target_os = "linux")]
pub(crate) const MPOL_F_MEMS_ALLOWED: c_int = 1 << 2;
#[cfg(target_os = "linux")]
pub(crate) const MPOL_MODE_FLAGS: c_int = (1 << 13) | (1 << 14) | (1 << 15);

// Kernel: files, clocks, entropy, resource usage.
pub(crate) const O_RDONLY: c_int = 0;
pub(crate) const O_CLOEXEC: c_int = 0x80000;
pub(crate) type clockid_t = c_int;
/// The monotonic clock as of the last timer tick (1 to 10 ms ago): read without
/// the time stamp counter, for a quarter of the cost.
pub(crate) const CLOCK_MONOTONIC_COARSE: clockid_t = 6;
#[cfg(target_os = "linux")]
pub(crate) const GRND_NONBLOCK: core::ffi::c_uint = 1;
pub(crate) const RUSAGE_SELF: c_int = 0;

// Kernel: auxiliary vector, for builds that need a CPU feature checked.
#[cfg(all(target_arch = "aarch64", target_feature = "lse"))]
pub(crate) const AT_HWCAP: c_ulong = 16;
#[cfg(all(target_arch = "aarch64", target_feature = "lse"))]
pub(crate) const HWCAP_ATOMICS: c_ulong = 1 << 8;

// Kernel: futex operations.
pub(crate) const FUTEX_WAIT_PRIVATE: c_int = 128;
pub(crate) const FUTEX_WAKE_PRIVATE: c_int = 1 | 128;

// Kernel: system call numbers.
#[cfg(target_arch = "x86_64")]
pub(crate) const SYS_futex: c_long = 202;
#[cfg(target_os = "linux")]
#[cfg(target_arch = "x86_64")]
pub(crate) const SYS_mbind: c_long = 237;
#[cfg(target_os = "linux")]
#[cfg(target_arch = "x86_64")]
pub(crate) const SYS_get_mempolicy: c_long = 239;
#[cfg(target_os = "linux")]
#[cfg(target_arch = "x86_64")]
pub(crate) const SYS_getcpu: c_long = 309;
#[cfg(target_os = "linux")]
#[cfg(target_arch = "x86_64")]
pub(crate) const SYS_getrandom: c_long = 318;
// aarch64 and riscv64 share the kernel's generic system call table.
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
pub(crate) const SYS_futex: c_long = 98;
#[cfg(target_os = "linux")]
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
pub(crate) const SYS_mbind: c_long = 235;
#[cfg(target_os = "linux")]
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
pub(crate) const SYS_get_mempolicy: c_long = 236;
#[cfg(target_os = "linux")]
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
pub(crate) const SYS_getcpu: c_long = 168;
#[cfg(target_os = "linux")]
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
pub(crate) const SYS_getrandom: c_long = 278;

// C library: glibc and musl agree on these for every architecture; bionic
// numbers `sysconf` names differently.
#[cfg(target_os = "linux")]
pub(crate) const _SC_PAGESIZE: c_int = 30;
#[cfg(target_os = "android")]
pub(crate) const _SC_PAGESIZE: c_int = 39;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct timeval {
    pub(crate) tv_sec: c_long,
    pub(crate) tv_usec: c_long,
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
    /// musl reserves sixteen further words after the kernel's fields.
    #[cfg(target_env = "musl")]
    __reserved: [c_long; 16],
}

// A `no_std` binary links no C library by default, so name it here. glibc
// before 2.34 keeps the pthread and dl entry points in separate libraries.
#[link(name = "c")]
#[cfg_attr(target_env = "gnu", link(name = "pthread"), link(name = "dl"))]
#[cfg_attr(target_os = "android", link(name = "dl"))]
unsafe extern "C" {
    #[cfg_attr(target_os = "android", link_name = "__errno")]
    pub(crate) fn __errno_location() -> *mut c_int;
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

    pub(crate) fn open(path: *const c_char, oflag: c_int, ...) -> c_int;
    pub(crate) fn read(fd: c_int, buf: *mut c_void, count: usize) -> ssize_t;
    pub(crate) fn write(fd: c_int, buf: *const c_void, count: usize) -> ssize_t;
    pub(crate) fn close(fd: c_int) -> c_int;

    #[cfg(target_os = "android")]
    pub(crate) fn getenv(name: *const c_char) -> *const c_char;
    pub(crate) fn sysconf(name: c_int) -> c_long;
    pub(crate) fn clock_gettime(clk_id: clockid_t, tp: *mut timespec) -> c_int;
    pub(crate) fn getrusage(who: c_int, usage: *mut rusage) -> c_int;
    pub(crate) fn sched_yield() -> c_int;
    #[cfg(target_os = "linux")]
    pub(crate) fn sched_getcpu() -> c_int;
    #[cfg(all(target_arch = "aarch64", target_feature = "lse"))]
    pub(crate) fn getauxval(kind: c_ulong) -> c_ulong;
    #[cfg(target_os = "linux")]
    pub(crate) fn syscall(num: c_long, ...) -> c_long;

    pub(crate) fn pthread_key_create(
        key: *mut pthread_key_t,
        dtor: Option<unsafe extern "C" fn(*mut c_void)>,
    ) -> c_int;
    pub(crate) fn pthread_key_delete(key: pthread_key_t) -> c_int;
    pub(crate) fn pthread_setspecific(key: pthread_key_t, value: *const c_void) -> c_int;

    #[cfg(target_os = "linux")]
    pub(crate) static environ: rimalloc_core::__raw::atomic::SyncCell<*mut *mut c_char>;
}

// glibc's shared object exports `pthread_atfork` only on its older
// architectures. Elsewhere (aarch64, for one) it exists only in
// `libc_nonshared.a`, which a `no_std` cdylib does not link, so glibc builds
// make the call that wrapper makes.
#[cfg(target_env = "gnu")]
unsafe extern "C" {
    pub(crate) static __dso_handle: *mut c_void;
    pub(crate) fn __register_atfork(
        prepare: Option<extern "C" fn()>,
        parent: Option<extern "C" fn()>,
        child: Option<extern "C" fn()>,
        dso_handle: *mut c_void,
    ) -> c_int;
}

#[cfg(target_os = "android")]
unsafe extern "C" {
    pub(crate) fn arc4random_buf(buf: *mut c_void, nbytes: usize);
    pub(crate) fn pthread_getspecific(key: pthread_key_t) -> *mut c_void;
}

#[cfg(any(target_env = "musl", target_os = "android"))]
unsafe extern "C" {
    pub(crate) fn pthread_atfork(
        prepare: Option<extern "C" fn()>,
        parent: Option<extern "C" fn()>,
        child: Option<extern "C" fn()>,
    ) -> c_int;
}

/// The calling thread's `errno` slot.
#[inline]
pub(crate) fn errno_location() -> *mut c_int {
    // SAFETY: the C library returns this thread's writable errno slot.
    unsafe { __errno_location() }
}

/// The process environment block.
#[cfg(target_os = "linux")]
#[inline]
pub(crate) fn environ_block() -> *mut *mut c_char {
    // SAFETY: reads the C library's `environ` pointer through an interior-mutable
    // `UnsafeCell` wrapper so concurrent C `setenv`/`putenv` updates cannot
    // violate Rust's immutability assumptions on `Freeze` statics.
    unsafe { environ.as_ptr().read() }
}

/// `futex(uaddr, op, val, NULL)` made directly, so the calling thread's `errno`
/// is never written: `free` reaches the lock that uses this, and `free` must
/// leave `errno` alone. Returns the kernel's result, a negative error number on
/// failure.
///
/// # Safety
///
/// `uaddr` must point to a live futex word.
#[inline]
pub(crate) unsafe fn futex(uaddr: *const u32, op: c_int, val: u32) -> isize {
    let result: isize;
    #[cfg(target_arch = "x86_64")]
    // SAFETY: the Linux x86-64 system call convention; the kernel clobbers
    // only `rcx` and `r11`. The timeout argument is null.
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") SYS_futex as isize => result,
            in("rdi") uaddr,
            in("rsi") op as isize,
            in("rdx") val as usize,
            in("r10") 0_usize,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    #[cfg(target_arch = "riscv64")]
    // SAFETY: the Linux riscv64 system call convention. The timeout argument
    // is null.
    unsafe {
        core::arch::asm!(
            "ecall",
            in("a7") SYS_futex as isize,
            inlateout("a0") uaddr as isize => result,
            in("a1") op as isize,
            in("a2") val as usize,
            in("a3") 0_usize,
            options(nostack),
        );
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: the Linux aarch64 system call convention. The timeout argument
    // is null.
    unsafe {
        core::arch::asm!(
            "svc 0",
            in("x8") SYS_futex as isize,
            inlateout("x0") uaddr as isize => result,
            in("x1") op as isize,
            in("x2") val as usize,
            in("x3") 0_usize,
            options(nostack),
        );
    }
    result
}

/// Sleeps while `*uaddr == expected`. May return early.
///
/// # Safety
///
/// `uaddr` must point to a live futex word.
#[inline]
pub(crate) unsafe fn futex_wait(uaddr: *const u32, expected: u32) {
    let _ = unsafe { futex(uaddr, FUTEX_WAIT_PRIVATE, expected) };
}

/// Wakes up to `count` threads sleeping on `uaddr`.
///
/// # Safety
///
/// `uaddr` must point to a live futex word.
#[inline]
pub(crate) unsafe fn futex_wake(uaddr: *const u32, count: u32) {
    let _ = unsafe { futex(uaddr, FUTEX_WAKE_PRIVATE, count) };
}
