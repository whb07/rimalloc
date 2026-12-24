//! Building blocks shared by the Unix backends (Linux, Android, macOS,
//! FreeBSD).
//!
//! Included into each Unix backend so it sees that backend's `sys` module.

#[cfg(not(target_os = "android"))]
use core::ffi::CStr;
use core::ffi::{c_int, c_void};
use core::mem::MaybeUninit;
use core::ptr::{self, NonNull};
#[cfg(not(miri))]
use core::sync::atomic::AtomicI32;
#[cfg(all(
    not(miri),
    any(target_os = "linux", target_os = "android", target_os = "freebsd")
))]
use core::sync::atomic::AtomicU32;
use core::sync::atomic::{AtomicU64, Ordering};

use super::sys;
#[cfg(not(miri))]
use rimalloc_core::__raw::internal::{DEBUG_MODE, SECURE_MODE};
#[cfg(not(miri))]
use rimalloc_core::{
    CommitMode, CommitOutcome, DecommitOutcome, MemConfig, OsError, PageAccess, ProcessInfo,
};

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

#[cfg(not(miri))]
/// Converts the calling thread's `errno` after a failed syscall into a
/// non-zero [`OsError`].
#[inline]
pub(crate) fn last_os_error() -> OsError {
    match last_errno() {
        0 => OsError::new(sys::EINVAL),
        err => OsError::new(err),
    }
}

#[cfg(not(miri))]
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

#[cfg(not(miri))]
/// Returns the shared POSIX memory configuration using the host's page size.
pub(crate) fn mem_init_config() -> MemConfig {
    // SAFETY: `sysconf` takes scalar query identifiers.
    let psize = unsafe { sys::sysconf(sys::_SC_PAGESIZE) };
    let page_size = match usize::try_from(psize) {
        Ok(psize) if psize > 0 => psize,
        _ => MemConfig::DEFAULT.page_size(),
    };
    MemConfig::new(
        page_size,
        page_size,
        rimalloc_core::__raw::config::MAX_VA_BITS,
    )
    .with_can_decommit(true)
    .with_overcommit(true)
    .with_partial_free(true)
}

#[cfg(not(miri))]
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

#[cfg(not(miri))]
/// # Safety
///
/// `addr..addr + size` must be a range the backend mapped.
#[inline]
pub(crate) unsafe fn madvise(addr: NonNull<u8>, size: usize, advice: c_int) -> Result<(), OsError> {
    os_result(|| unsafe { sys::madvise(addr.as_ptr().cast::<c_void>(), size, advice) })
}

#[cfg(not(miri))]
/// # Safety
///
/// `addr..addr + size` must be a range the backend mapped.
#[inline]
pub(crate) unsafe fn mprotect(addr: NonNull<u8>, size: usize, prot: c_int) -> Result<(), OsError> {
    os_result(|| unsafe { sys::mprotect(addr.as_ptr().cast::<c_void>(), size, prot) })
}

#[cfg(not(miri))]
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

#[cfg(not(miri))]
/// # Safety
///
/// `start..start + size` must be a range the backend mapped.
#[inline]
pub(crate) unsafe fn commit(start: NonNull<u8>, size: usize) -> Result<CommitOutcome, OsError> {
    unsafe { mprotect(start, size, sys::PROT_READ | sys::PROT_WRITE) }?;
    Ok(CommitOutcome { is_zero: false })
}

#[cfg(not(miri))]
#[inline]
pub(crate) const fn commit_prot(mode: CommitMode) -> c_int {
    match mode {
        CommitMode::Commit => sys::PROT_READ | sys::PROT_WRITE,
        CommitMode::ReserveOnly => sys::PROT_NONE,
    }
}

#[cfg(not(miri))]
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

#[cfg(not(miri))]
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
    let protected =
        (DEBUG_MODE || SECURE_MODE) && unsafe { mprotect(start, size, sys::PROT_NONE) }.is_ok();
    Ok(DecommitOutcome {
        needs_recommit: protected,
    })
}

#[cfg(not(miri))]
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

#[cfg(not(miri))]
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
pub(crate) fn clock_now_ms(clock: sys::clockid_t) -> Option<u64> {
    let _preserve = PreserveErrno::enter();
    let mut t = MaybeUninit::<sys::timespec>::uninit();
    // SAFETY: `t` is writable storage for one `timespec`.
    if unsafe { sys::clock_gettime(clock, t.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: a successful `clock_gettime` initialized `t`.
    let t = unsafe { t.assume_init() };
    let secs = u64::try_from(t.tv_sec).ok()?;
    let nsec_ms = (t.tv_nsec.max(0) as u64) / 1_000_000;
    Some(secs.saturating_mul(1000).saturating_add(nsec_ms))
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
    // As Windows counts them: with and without reading from disk.
    pinfo.page_faults = (usage.ru_minflt + usage.ru_majflt) as usize;
    Some(usage)
}

/// Fills `pinfo` from `getrusage` on platforms (Linux, FreeBSD) whose
/// `ru_maxrss` is reported in KiB.
#[cfg(all(
    not(miri),
    any(target_os = "linux", target_os = "android", target_os = "freebsd")
))]
#[inline]
pub(crate) fn process_info_kib(mut pinfo: ProcessInfo) -> ProcessInfo {
    if let Some(usage) = process_info_rusage(&mut pinfo) {
        pinfo.peak_rss = (usage.ru_maxrss as usize).saturating_mul(1024);
    }
    pinfo
}

#[inline]
pub(crate) fn write_stderr(bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    let _preserve = PreserveErrno::enter();
    let mut remaining = bytes;
    while !remaining.is_empty() {
        let n = unsafe { sys::write(2, remaining.as_ptr().cast::<c_void>(), remaining.len()) };
        if n < 0 {
            if last_errno() == sys::EINTR {
                continue;
            }
            break;
        }
        if n == 0 {
            break;
        }
        remaining = remaining.get(n as usize..).unwrap_or(&[]);
    }
}

#[cfg(all(
    not(miri),
    any(target_os = "linux", target_os = "android", target_os = "freebsd")
))]
pub(crate) struct SysWait;

// SAFETY: `sys::futex_wait` sleeps while `*word == expected` and `futex_wake`
// wakes one waiter; both preserve `errno` and never allocate or unwind.
#[cfg(all(
    not(miri),
    any(target_os = "linux", target_os = "android", target_os = "freebsd")
))]
unsafe impl rimalloc_core::parts::WaitWord for SysWait {
    #[inline]
    fn wait(word: &AtomicU32, expected: u32) {
        // SAFETY: `word` lives inside a live `LockWord`.
        unsafe { sys::futex_wait(word.as_ptr(), expected) };
    }

    #[inline]
    fn wake_one(word: &AtomicU32) {
        // SAFETY: `word` lives inside a live `LockWord`.
        unsafe { sys::futex_wake(word.as_ptr(), 1) };
    }
}

/// Returns `true` when the process is executing with elevated privileges
/// (setuid/setgid/capabilities) so environment-driven tuning must be ignored.
#[inline]
pub(crate) fn is_secure_execution() -> bool {
    #[cfg(miri)]
    {
        false
    }
    #[cfg(all(not(miri), any(target_os = "macos", target_os = "freebsd")))]
    {
        // SAFETY: `issetugid` takes no arguments, never allocates, and never
        // modifies `errno`.
        unsafe { sys::issetugid() != 0 }
    }
    #[cfg(all(not(miri), any(target_os = "linux", target_os = "android")))]
    {
        let _preserve = PreserveErrno::enter();
        // SAFETY: `getauxval` reads the kernel auxiliary vector without
        // allocating or unwinding; `PreserveErrno` keeps caller `errno`
        // untouched if a libc sets `ENOENT`.
        unsafe { sys::getauxval(sys::AT_SECURE) != 0 }
    }
}

/// Looks `name` up in the environment block directly, case-insensitively: the
/// C library's `getenv` may allocate or not be ready this early. A privileged
/// process ignores the variable.
#[cfg(not(target_os = "android"))]
#[inline]
pub(crate) fn getenv(name: &CStr, result: &mut [u8]) -> Result<Option<usize>, ()> {
    let name_bytes = name.to_bytes();
    if name_bytes.is_empty() {
        return Ok(None);
    }
    let env = sys::environ_block();
    if env.is_null() {
        return Ok(None);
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
            if is_secure_execution() {
                return Ok(None);
            }
            let value = &entry[name_bytes.len() + 1..];
            if value.len() > result.len() {
                return Err(());
            }
            result[..value.len()].copy_from_slice(value);
            return Ok(Some(value.len()));
        }
    }
    Ok(None)
}

/// Zero-extends 32-bit `pthread_key_t` (including signed Android/FreeBSD `i32`)
/// into `u64` without sign-extending negative values into the sentinel range.
#[inline(always)]
#[allow(clippy::unnecessary_cast)]
const fn encode_pthread_key(key: sys::pthread_key_t) -> u64 {
    if size_of::<sys::pthread_key_t>() == 4 {
        (key as u32) as u64
    } else {
        key as u64
    }
}

/// Atomic slot owning a single lazily or once-created `pthread_key_t`.
///
/// Uses `u64::MAX` as the uninitialized sentinel (unreachable for 32-bit keys
/// and guarded against for 64-bit keys) and creates keys lock-free via CAS so
/// a concurrent `fork()` can never observe a held lock.
pub(crate) struct PthreadKey(AtomicU64);

impl PthreadKey {
    const UNINIT: u64 = u64::MAX;

    pub(crate) const fn uninit() -> Self {
        Self(AtomicU64::new(Self::UNINIT))
    }

    #[inline(always)]
    pub(crate) fn load(&self) -> Option<sys::pthread_key_t> {
        let key = self.0.load(Ordering::Acquire);
        (key != Self::UNINIT).then_some(key as sys::pthread_key_t)
    }

    /// Creates and publishes a key with `dtor` if none is published yet,
    /// returning the published key (or `None` if creation fails).
    #[inline(never)]
    pub(crate) fn create_with(
        &self,
        dtor: Option<unsafe extern "C" fn(*mut c_void)>,
    ) -> Option<sys::pthread_key_t> {
        if let Some(existing) = self.load() {
            return Some(existing);
        }
        let mut created: sys::pthread_key_t = 0;
        // SAFETY: `created` is writable; racing speculatively and deleting the
        // loser on CAS avoids holding a lock across a concurrent `fork()`.
        if unsafe { sys::pthread_key_create(&raw mut created, dtor) } != 0 {
            return None;
        }
        let encoded = encode_pthread_key(created);
        if encoded == Self::UNINIT {
            // SAFETY: `created` was just allocated above and is unpublished.
            let _ = unsafe { sys::pthread_key_delete(created) };
            return None;
        }
        match self
            .0
            .compare_exchange(Self::UNINIT, encoded, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => Some(created),
            Err(winner) => {
                // SAFETY: another thread published `winner` first; discard our
                // unpublished key.
                let _ = unsafe { sys::pthread_key_delete(created) };
                (winner != Self::UNINIT).then_some(winner as sys::pthread_key_t)
            }
        }
    }

    #[inline]
    pub(crate) fn set_if_initialized(&self, value: *const c_void) {
        if let Some(key) = self.load() {
            // SAFETY: `key` was published by `create_with` and remains valid.
            let _ = unsafe { sys::pthread_setspecific(key, value) };
        }
    }

    /// Invalidates and deletes the published key, if any.
    #[cfg(not(miri))]
    #[inline]
    pub(crate) fn delete(&self) {
        let key = self.0.swap(Self::UNINIT, Ordering::AcqRel);
        if key != Self::UNINIT {
            // SAFETY: `key` came from `pthread_key_create` and is invalidated
            // before deletion so concurrent threads cannot use a deleted key.
            let _ = unsafe { sys::pthread_key_delete(key as sys::pthread_key_t) };
        }
    }
}

/// The key whose destructor runs `on_exit` for an exiting thread.
static THREAD_EXIT_KEY: PthreadKey = PthreadKey::uninit();

#[cfg(not(miri))]
pub(crate) fn remove_exit_hook() {
    THREAD_EXIT_KEY.delete();
}

/// glibc registers through `__register_atfork` instead.
#[cfg(not(any(miri, target_env = "gnu", rimalloc_osx_interpose)))]
pub(crate) fn register_fork_handlers(
    prepare: extern "C" fn(),
    parent: extern "C" fn(),
    child: extern "C" fn(),
) {
    // SAFETY: the handlers are plain functions that live for the whole process.
    let _ = unsafe { sys::pthread_atfork(Some(prepare), Some(parent), Some(child)) };
}

// SAFETY: `pthread_key_create` invokes `on_exit` with the armed non-null token
// on thread exit before TLS teardown completes, without unwinding.
unsafe impl rimalloc_core::Threads for super::Os {
    #[inline]
    unsafe fn exit_hook_install(on_exit: unsafe extern "C" fn(*mut c_void)) {
        debug_assert!(THREAD_EXIT_KEY.load().is_none());
        if THREAD_EXIT_KEY.create_with(Some(on_exit)).is_none() {
            write_stderr(b"rimalloc: fatal: unable to allocate pthread thread-exit key\n");
            // SAFETY: `abort` has no preconditions; Obligation 3 cannot be
            // upheld without the thread-exit destructor key.
            unsafe { sys::abort() };
        }
    }

    #[inline]
    unsafe fn exit_hook_arm(token: Option<NonNull<c_void>>) {
        let ptr = token.map_or(ptr::null_mut(), NonNull::as_ptr);
        THREAD_EXIT_KEY.set_if_initialized(ptr);
    }

    #[inline]
    fn yield_now() {
        // SAFETY: `sched_yield` has no preconditions.
        let _ = unsafe { sys::sched_yield() };
    }
}

#[cfg(all(test, not(miri)))]
pub(crate) fn thread_exit_key() -> sys::pthread_key_t {
    THREAD_EXIT_KEY
        .load()
        .expect("thread exit key must be initialized")
}
