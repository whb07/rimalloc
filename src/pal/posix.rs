//! Building blocks shared by the Unix backends (Linux, Android, macOS,
//! FreeBSD).
//!
//! Included into each Unix backend so it sees that backend's `sys` module.

#[cfg(not(target_os = "android"))]
use core::ffi::CStr;
use core::ffi::{c_int, c_void};
use core::mem::MaybeUninit;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicI32, AtomicU64, Ordering};

use super::sys;
use crate::internal::{MI_DEBUG, MI_SECURE};
#[cfg(not(miri))]
use crate::pal::contract::ProcessInfo;
use crate::pal::contract::{
    CommitMode, CommitOutcome, DecommitOutcome, OsError, OsMemConfig, PageAccess,
};
use crate::types::{ThreadHeap};

/// Saves and restores the calling thread's `errno` on drop.
pub(crate) struct PreserveErrno(c_int);

impl PreserveErrno {
    #[inline]
    pub(crate) fn enter() -> Self {
        Self(last_errno())
    }
}

impl Drop for PreserveErrno {
    #[inline]
    fn drop(&mut self) {
        set_errno(self.0);
    }
}

#[inline]
pub(crate) fn last_errno() -> c_int {
    // SAFETY: the slot belongs to the calling thread.
    unsafe { *sys::errno_location() }
}

#[inline]
pub(crate) fn set_errno(err: c_int) {
    // SAFETY: the slot belongs to the calling thread.
    unsafe { *sys::errno_location() = err };
}

/// Converts the calling thread's `errno` after a failed syscall into a
/// non-zero [`OsError`].
#[inline]
pub(crate) fn last_os_error() -> OsError {
    match last_errno() {
        0 => OsError::new(sys::EINVAL),
        err => OsError::new(err),
    }
}

/// Runs a C library call that returns 0 or -1 with `errno`, returning
/// `Result<(), OsError>` while leaving the caller's `errno` unchanged: `free`
/// reaches these calls and must not modify `errno`.
#[inline]
pub(crate) fn os_result(call: impl FnOnce() -> c_int) -> Result<(), OsError> {
    let _preserve = PreserveErrno::enter();
    if call() == 0 {
        Ok(())
    } else {
        Err(last_os_error())
    }
}

/// Fills in the page size and allocation granularity, which every POSIX system
/// reports the same way.
pub(crate) fn mem_init_page_size(config: &mut OsMemConfig) {
    // SAFETY: `sysconf` takes scalar query identifiers.
    let psize = unsafe { sys::sysconf(sys::_SC_PAGESIZE) };
    let Ok(psize) = usize::try_from(psize) else {
        return;
    };
    if psize == 0 {
        return;
    }
    config.page_size = psize;
    config.alloc_granularity = psize;
}

/// # Safety
///
/// `addr..addr + size` must be a range the backend mapped.
#[inline]
pub(crate) unsafe fn free(addr: NonNull<u8>, size: usize) -> Result<(), OsError> {
    if size == 0 {
        return Ok(());
    }
    os_result(|| unsafe { sys::munmap(addr.as_ptr().cast::<c_void>(), size) })
}

/// # Safety
///
/// `addr..addr + size` must be a range the backend mapped.
#[inline]
pub(crate) unsafe fn madvise(
    addr: NonNull<u8>,
    size: usize,
    advice: c_int,
) -> Result<(), OsError> {
    os_result(|| unsafe { sys::madvise(addr.as_ptr().cast::<c_void>(), size, advice) })
}

/// # Safety
///
/// `addr..addr + size` must be a range the backend mapped.
#[inline]
pub(crate) unsafe fn mprotect(
    addr: NonNull<u8>,
    size: usize,
    prot: c_int,
) -> Result<(), OsError> {
    os_result(|| unsafe { sys::mprotect(addr.as_ptr().cast::<c_void>(), size, prot) })
}

/// Anonymous `mmap`, trying an optional placement hint first.
///
/// # Safety
///
/// `size` must be a positive multiple of the OS page size.
#[inline]
pub(crate) unsafe fn mmap_anonymous(
    hint: Option<NonNull<u8>>,
    size: usize,
    protect_flags: c_int,
    flags: c_int,
    fd: c_int,
) -> Result<NonNull<u8>, OsError> {
    let try_map = |addr: *mut c_void| -> Option<NonNull<u8>> {
        let p = unsafe { sys::mmap(addr, size, protect_flags, flags, fd, 0) };
        if p == sys::MAP_FAILED {
            None
        } else {
            NonNull::new(p.cast::<u8>())
        }
    };
    if let Some(hint) = hint
        && let Some(mapped) = try_map(hint.as_ptr().cast::<c_void>())
    {
        return Ok(mapped);
    }
    try_map(ptr::null_mut()).ok_or_else(last_os_error)
}

/// # Safety
///
/// `start..start + size` must be a range the backend mapped.
#[inline]
pub(crate) unsafe fn commit(start: NonNull<u8>, size: usize) -> Result<CommitOutcome, OsError> {
    unsafe { mprotect(start, size, sys::PROT_READ | sys::PROT_WRITE) }?;
    Ok(CommitOutcome { is_zero: false })
}

#[inline]
pub(crate) const fn commit_prot(mode: CommitMode) -> c_int {
    match mode {
        CommitMode::Commit => sys::PROT_READ | sys::PROT_WRITE,
        CommitMode::ReserveOnly => sys::PROT_NONE,
    }
}

/// # Safety
///
/// `start..start + size` must be a range the backend mapped.
#[inline]
pub(crate) unsafe fn protect(
    start: NonNull<u8>,
    size: usize,
    access: PageAccess,
) -> Result<(), OsError> {
    let prot = match access {
        PageAccess::NoAccess => sys::PROT_NONE,
        PageAccess::ReadWrite => sys::PROT_READ | sys::PROT_WRITE,
    };
    unsafe { mprotect(start, size, prot) }
}

/// Completes a Unix `decommit` after the backend's `madvise` call: reports
/// whether the caller must recommit and, in debug or high-secure builds,
/// guards successfully decommitted pages with `PROT_NONE`.
///
/// # Safety
///
/// `start..start + size` must be a range the backend mapped.
#[inline]
pub(crate) unsafe fn finish_decommit(
    start: NonNull<u8>,
    size: usize,
    res: Result<(), OsError>,
) -> Result<DecommitOutcome, OsError> {
    res?;
    let guarded = MI_DEBUG || MI_SECURE;
    if guarded {
        let _ = unsafe { mprotect(start, size, sys::PROT_NONE) };
    }
    Ok(DecommitOutcome {
        needs_recommit: guarded,
    })
}

#[inline]
pub(crate) unsafe fn madvise_retry_eagain(
    start: NonNull<u8>,
    size: usize,
    advice: c_int,
) -> Result<(), OsError> {
    loop {
        match unsafe { madvise(start, size, advice) } {
            Err(err) if err.code() == sys::EAGAIN => {}
            other => return other,
        }
    }
}

/// `MADV_FREE`, falling back for good to `MADV_DONTNEED` on a kernel without
/// it.
///
/// # Safety
///
/// `start..start + size` must be a range the backend mapped.
#[inline]
pub(crate) unsafe fn reset(start: NonNull<u8>, size: usize) -> Result<(), OsError> {
    static ADVICE: AtomicI32 = AtomicI32::new(sys::MADV_FREE);
    let advice = ADVICE.load(Ordering::Relaxed);
    match unsafe { madvise_retry_eagain(start, size, advice) } {
        Err(err) if err.code() == sys::EINVAL && advice == sys::MADV_FREE => {
            let res = unsafe { madvise_retry_eagain(start, size, sys::MADV_DONTNEED) };
            if res.is_ok() {
                ADVICE.store(sys::MADV_DONTNEED, Ordering::Release);
            }
            res
        }
        other => other,
    }
}

#[inline]
pub(crate) fn clock_now_ms() -> Option<i64> {
    let mut t = MaybeUninit::<sys::timespec>::uninit();
    // SAFETY: `t` is writable storage for one `timespec`.
    if unsafe { sys::clock_gettime(sys::CLOCK_MONOTONIC, t.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: a successful `clock_gettime` initialized `t`.
    let t = unsafe { t.assume_init() };
    Some((t.tv_sec * 1000) + (t.tv_nsec / 1_000_000))
}

#[cfg(not(miri))]
#[inline]
#[allow(clippy::unnecessary_cast)] // `suseconds_t` is i32 on Apple, i64 on Linux/FreeBSD.
pub(crate) fn timeval_ms(tv: &sys::timeval) -> i64 {
    (tv.tv_sec * 1000) + (tv.tv_usec as i64 / 1000)
}

/// Fills in the times and page faults `getrusage` reports and returns the
/// usage record for the backend's own resident-size accounting.
#[cfg(not(miri))]
#[inline]
pub(crate) fn process_info_rusage(pinfo: &mut ProcessInfo) -> Option<sys::rusage> {
    let mut usage = sys::rusage::default();
    // SAFETY: `usage` is writable storage for one `rusage`.
    if unsafe { sys::getrusage(sys::RUSAGE_SELF, &raw mut usage) } != 0 {
        return None;
    }
    pinfo.utime = timeval_ms(&usage.ru_utime);
    pinfo.stime = timeval_ms(&usage.ru_stime);
    pinfo.page_faults = usage.ru_majflt as usize;
    Some(usage)
}

/// Fills `pinfo` from `getrusage` on platforms (Linux, FreeBSD) whose
/// `ru_maxrss` is reported in KiB.
#[cfg(all(not(miri), any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
#[inline]
pub(crate) fn process_info_kib(pinfo: &mut ProcessInfo) {
    if let Some(usage) = process_info_rusage(pinfo) {
        pinfo.peak_rss = (usage.ru_maxrss as usize).saturating_mul(1024);
    }
}

#[inline]
pub(crate) fn write_stderr(bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    let _preserve = PreserveErrno::enter();
    let mut written = 0usize;
    while written < bytes.len() {
        let n = unsafe {
            sys::write(
                2,
                bytes.as_ptr().add(written).cast::<c_void>(),
                bytes.len() - written,
            )
        };
        if n < 0 {
            if last_errno() == sys::EINTR {
                continue;
            }
            break;
        }
        if n == 0 {
            break;
        }
        written += n as usize;
    }
}

/// Looks `name` up in the environment block directly, case-insensitively: the
/// C library's `getenv` may allocate or not be ready this early.
#[cfg(not(target_os = "android"))]
#[inline]
pub(crate) fn getenv(name: &CStr, result: &mut [u8]) -> Option<usize> {
    let name_bytes = name.to_bytes();
    if name_bytes.is_empty() {
        return None;
    }
    let env = sys::environ_block();
    if env.is_null() {
        return None;
    }
    for i in 0..10_000usize {
        // SAFETY: `environ` is a null-terminated array of C strings.
        let s = unsafe { *env.add(i) };
        if s.is_null() {
            break;
        }
        let entry = unsafe { CStr::from_ptr(s) }.to_bytes();
        if entry.len() > name_bytes.len()
            && entry[name_bytes.len()] == b'='
            && entry[..name_bytes.len()].eq_ignore_ascii_case(name_bytes)
        {
            let value = &entry[name_bytes.len() + 1..];
            // Truncate like upstream's `_mi_strlcpy(result, value, size)`,
            // which keeps `size - 1` bytes, rather than dropping the value.
            let len = value.len().min(result.len().saturating_sub(1));
            result[..len].copy_from_slice(&value[..len]);
            return Some(len);
        }
    }
    None
}

/// Zero-extends 32-bit `pthread_key_t` (including signed Android/FreeBSD `i32`)
/// into `u64` without sign-extending negative values into the sentinel range.
#[inline(always)]
#[allow(clippy::unnecessary_cast)]
pub(crate) const fn encode_pthread_key(key: sys::pthread_key_t) -> u64 {
    if size_of::<sys::pthread_key_t>() == 4 {
        (key as u32) as u64
    } else {
        key as u64
    }
}

const PTHREAD_KEY_INVALID: u64 = u64::MAX;

/// The key whose destructor runs `_mi_thread_done` for an exiting thread.
static THREAD_EXIT_KEY: AtomicU64 = AtomicU64::new(PTHREAD_KEY_INVALID);

unsafe extern "C" fn thread_exit_destructor(value: *mut c_void) {
    if !value.is_null() {
        unsafe { crate::allocator::init::_mi_thread_done(value.cast::<ThreadHeap>()) };
    }
}

/// # Safety
///
/// Must be called once, during process initialization.
#[inline]
pub(crate) unsafe fn exit_hook_install() {
    unsafe {
        crate::internal::mi_assert_internal!(
            THREAD_EXIT_KEY.load(Ordering::Acquire) == PTHREAD_KEY_INVALID
        );
        let mut created: sys::pthread_key_t = 0;
        if sys::pthread_key_create(&raw mut created, Some(thread_exit_destructor)) == 0 {
            let encoded = encode_pthread_key(created);
            if encoded != PTHREAD_KEY_INVALID {
                THREAD_EXIT_KEY.store(encoded, Ordering::Release);
            }
        }
    }
}

/// # Safety
///
/// Must be called during process teardown.
#[cfg(not(miri))]
#[inline]
pub(crate) unsafe fn exit_hook_remove() {
    let key = THREAD_EXIT_KEY.swap(PTHREAD_KEY_INVALID, Ordering::AcqRel);
    if key != PTHREAD_KEY_INVALID {
        // SAFETY: `key` came from `pthread_key_create` and is invalidated
        // before deletion so concurrent threads cannot arm a deleted key.
        let _ = unsafe { sys::pthread_key_delete(key as sys::pthread_key_t) };
    }
}

/// # Safety
///
/// `theap`, when `Some`, must stay live until the calling thread exits or
/// re-arms the hook.
#[inline]
pub(crate) unsafe fn exit_hook_arm(theap: Option<NonNull<ThreadHeap>>) {
    let key = THREAD_EXIT_KEY.load(Ordering::Acquire);
    if key != PTHREAD_KEY_INVALID {
        let ptr = theap.map_or(ptr::null_mut(), |p| p.as_ptr().cast::<c_void>());
        // SAFETY: `key` was published by `exit_hook_install`.
        let _ = unsafe { sys::pthread_setspecific(key as sys::pthread_key_t, ptr) };
    }
}

#[cfg(all(test, not(miri)))]
pub(crate) fn thread_exit_key() -> sys::pthread_key_t {
    THREAD_EXIT_KEY.load(Ordering::Acquire) as sys::pthread_key_t
}

#[inline]
pub(crate) fn yield_now() {
    // SAFETY: `sched_yield` has no preconditions.
    let _ = unsafe { sys::sched_yield() };
}
