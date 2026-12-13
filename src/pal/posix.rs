//! The POSIX calls the hosted Unix backends share, written against the
//! selected backend's `sys` bindings. Anything that differs between systems
//! stays in the backend file.

use core::ffi::{CStr, c_char, c_int, c_void};
use core::mem::MaybeUninit;
use core::ptr;
use core::sync::atomic::{AtomicI32, AtomicU64, Ordering};

use super::sys;
use crate::internal::{MI_DEBUG, MI_SECURE};
use crate::os::_mi_os_get_aligned_hint;
use crate::pal::contract::mi_os_mem_config_t;
use crate::types::{mi_msecs_t, mi_process_info_t, mi_theap_t};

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

/// Runs a C library call that returns 0 or -1 with `errno`, and returns its
/// error code while leaving the caller's `errno` unchanged: `free` reaches
/// these calls and must not modify `errno`.
#[inline]
pub(crate) fn os_status(call: impl FnOnce() -> c_int) -> c_int {
    let saved = last_errno();
    if call() == 0 {
        return 0;
    }
    let err = last_errno();
    set_errno(saved);
    err
}

/// Fills in the page size and physical memory, which every POSIX system
/// reports the same way.
///
/// # Safety
///
/// `config` must point to writable configuration storage.
pub(crate) unsafe fn mem_init_page_size(config: *mut mi_os_mem_config_t) {
    // SAFETY: `sysconf` takes scalar query identifiers.
    let psize = unsafe { sys::sysconf(sys::_SC_PAGESIZE) };
    let Ok(psize) = usize::try_from(psize) else {
        return;
    };
    if psize == 0 {
        return;
    }
    // SAFETY: the caller keeps `config` writable.
    unsafe {
        (*config).page_size = psize;
        (*config).alloc_granularity = psize;
    }
    // SAFETY: as above.
    let pphys = unsafe { sys::sysconf(sys::_SC_PHYS_PAGES) };
    let psize_in_kib = psize / 1024;
    if pphys > 0
        && psize_in_kib > 0
        && let Ok(pphys) = usize::try_from(pphys)
        && let Some(total) = pphys.checked_mul(psize_in_kib)
    {
        // SAFETY: the caller keeps `config` writable.
        unsafe { (*config).physical_memory_in_kib = total };
    }
}

/// # Safety
///
/// `addr..addr + size` must be a range the backend mapped.
#[inline]
pub(crate) unsafe fn free(addr: *mut c_void, size: usize) -> c_int {
    if size == 0 {
        return 0;
    }
    os_status(|| unsafe { sys::munmap(addr, size) })
}

/// # Safety
///
/// `addr..addr + size` must be a range the backend mapped.
#[inline]
pub(crate) unsafe fn madvise(addr: *mut c_void, size: usize, advice: c_int) -> c_int {
    os_status(|| unsafe { sys::madvise(addr, size, advice) })
}

/// # Safety
///
/// `addr..addr + size` must be a range the backend mapped.
#[inline]
pub(crate) unsafe fn mprotect(addr: *mut c_void, size: usize, prot: c_int) -> c_int {
    os_status(|| unsafe { sys::mprotect(addr, size, prot) })
}

/// Anonymous `mmap`; null on failure, with `errno` set.
///
/// # Safety
///
/// `addr` is only a placement hint.
#[inline]
pub(crate) unsafe fn mmap(
    addr: *mut c_void,
    size: usize,
    protect_flags: c_int,
    flags: c_int,
    fd: c_int,
) -> *mut c_void {
    let p = unsafe { sys::mmap(addr, size, protect_flags, flags, fd, 0) };
    if p == sys::MAP_FAILED {
        ptr::null_mut()
    } else {
        p
    }
}

/// `mmap` at an aligned address hint when the caller gave none.
///
/// # Safety
///
/// `addr` is only a placement hint.
#[inline(never)]
pub(crate) unsafe fn mmap_aligned(
    addr: *mut c_void,
    size: usize,
    try_alignment: usize,
    protect_flags: c_int,
    flags: c_int,
    fd: c_int,
) -> *mut c_void {
    if addr.is_null() && try_alignment > 1 {
        let hint = unsafe { _mi_os_get_aligned_hint(try_alignment, size) };
        if !hint.is_null() {
            let p = unsafe { mmap(hint, size, protect_flags, flags, fd) };
            // Preserve ownership even if the OS ignored the alignment hint;
            // the outer aligned allocator releases it before over-reserving.
            if !p.is_null() {
                return p;
            }
        }
    }
    unsafe { mmap(addr, size, protect_flags, flags, fd) }
}

/// # Safety
///
/// `start..start + size` must be a range the backend mapped. `is_zero`, when
/// non-null, must be writable.
#[inline]
pub(crate) unsafe fn commit(start: *mut c_void, size: usize, is_zero: *mut bool) -> c_int {
    if !is_zero.is_null() {
        unsafe { *is_zero = false };
    }
    unsafe { mprotect(start, size, sys::PROT_READ | sys::PROT_WRITE) }
}

/// # Safety
///
/// `start..start + size` must be a range the backend mapped.
#[inline]
pub(crate) unsafe fn protect(start: *mut c_void, size: usize, protect: bool) -> c_int {
    let prot = if protect {
        sys::PROT_NONE
    } else {
        sys::PROT_READ | sys::PROT_WRITE
    };
    unsafe { mprotect(start, size, prot) }
}

/// Completes a Unix `decommit` after the backend's `madvise` call: reports
/// whether the caller must recommit and, in debug or high-secure builds,
/// guards successfully decommitted pages with `PROT_NONE`.
///
/// # Safety
///
/// `start..start + size` must be a range the backend mapped. `needs_recommit`,
/// when non-null, must be writable.
#[inline]
pub(crate) unsafe fn finish_decommit(
    start: *mut c_void,
    size: usize,
    err: c_int,
    needs_recommit: *mut bool,
) -> c_int {
    if !needs_recommit.is_null() {
        if err != 0 || (MI_DEBUG == 0 && MI_SECURE <= 2) {
            unsafe { *needs_recommit = false };
        } else {
            unsafe { *needs_recommit = true };
            let _ = unsafe { mprotect(start, size, sys::PROT_NONE) };
        }
    }
    err
}

#[inline]
pub(crate) unsafe fn madvise_retry_eagain(start: *mut c_void, size: usize, advice: c_int) -> c_int {
    let mut err = unsafe { madvise(start, size, advice) };
    while err == sys::EAGAIN {
        err = unsafe { madvise(start, size, advice) };
    }
    err
}

/// `MADV_FREE`, falling back for good to `MADV_DONTNEED` on a kernel without
/// it.
///
/// # Safety
///
/// `start..start + size` must be a range the backend mapped.
#[inline]
pub(crate) unsafe fn reset(start: *mut c_void, size: usize) -> c_int {
    static ADVICE: AtomicI32 = AtomicI32::new(sys::MADV_FREE);
    let advice = ADVICE.load(Ordering::Relaxed);
    let mut err = unsafe { madvise_retry_eagain(start, size, advice) };
    if err == sys::EINVAL && advice == sys::MADV_FREE {
        err = unsafe { madvise_retry_eagain(start, size, sys::MADV_DONTNEED) };
        if err == 0 {
            ADVICE.store(sys::MADV_DONTNEED, Ordering::Release);
        }
    }
    err
}

#[inline]
pub(crate) fn clock_now_ms() -> Option<mi_msecs_t> {
    let mut t = MaybeUninit::<sys::timespec>::uninit();
    // SAFETY: `t` is writable storage for one `timespec`.
    if unsafe { sys::clock_gettime(sys::CLOCK_MONOTONIC, t.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: a successful `clock_gettime` initialized `t`.
    let t = unsafe { t.assume_init() };
    Some((t.tv_sec as mi_msecs_t * 1000) + (t.tv_nsec as mi_msecs_t / 1_000_000))
}

#[inline]
pub(crate) fn timeval_ms(tv: &sys::timeval) -> mi_msecs_t {
    (tv.tv_sec as mi_msecs_t * 1000) + (tv.tv_usec as mi_msecs_t / 1000)
}

/// Fills in the times and page faults `getrusage` reports and returns the
/// usage record for the backend's own resident-size accounting.
///
/// # Safety
///
/// `pinfo` must point to writable process-info storage.
#[inline]
pub(crate) unsafe fn process_info_rusage(pinfo: *mut mi_process_info_t) -> Option<sys::rusage> {
    let mut usage = sys::rusage::default();
    // SAFETY: `usage` is writable storage for one `rusage`.
    if unsafe { sys::getrusage(sys::RUSAGE_SELF, &raw mut usage) } != 0 {
        return None;
    }
    // SAFETY: the caller keeps `pinfo` writable.
    unsafe {
        (*pinfo).utime = timeval_ms(&usage.ru_utime);
        (*pinfo).stime = timeval_ms(&usage.ru_stime);
        (*pinfo).page_faults = usage.ru_majflt as usize;
    }
    Some(usage)
}

/// # Safety
///
/// `msg` must be null or point to a nul-terminated C string.
#[inline]
pub(crate) unsafe fn out_stderr(msg: *const c_char) {
    if msg.is_null() {
        return;
    }
    let saved_errno = last_errno();
    let bytes = unsafe { CStr::from_ptr(msg) }.to_bytes();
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
    set_errno(saved_errno);
}

/// Looks `name` up in the environment block directly, case-insensitively: the
/// C library's `getenv` may allocate or not be ready this early.
///
/// # Safety
///
/// `name` must be null or point to a nul-terminated C string. `result` must be
/// writable for `result_size` bytes.
#[cfg(not(target_os = "android"))]
#[inline]
pub(crate) unsafe fn getenv(name: *const c_char, result: *mut c_char, result_size: usize) -> bool {
    use crate::internal::cstr::{_mi_strlcpy, _mi_strlen, _mi_strnicmp};
    if name.is_null() {
        return false;
    }
    let len = unsafe { _mi_strlen(name) };
    if len == 0 {
        return false;
    }
    let env = sys::environ_block();
    if env.is_null() {
        return false;
    }
    for i in 0..10000usize {
        let s = unsafe { *env.add(i) };
        if s.is_null() {
            break;
        }
        if unsafe { _mi_strnicmp(name, s, len) == 0 && *s.add(len) == b'=' as c_char } {
            unsafe { _mi_strlcpy(result, s.add(len + 1), result_size) };
            return true;
        }
    }
    false
}

const PTHREAD_KEY_INVALID: u64 = u64::MAX;

/// The key whose destructor runs `_mi_thread_done` for an exiting thread.
static THREAD_EXIT_KEY: AtomicU64 = AtomicU64::new(PTHREAD_KEY_INVALID);

unsafe extern "C" fn thread_exit_destructor(value: *mut c_void) {
    if !value.is_null() {
        unsafe { crate::internal::_mi_thread_done(value.cast::<mi_theap_t>()) };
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
            #[allow(clippy::unnecessary_cast)]
            let created = created as u64;
            if created != PTHREAD_KEY_INVALID {
                THREAD_EXIT_KEY.store(created, Ordering::Release);
            }
        }
    }
}

/// # Safety
///
/// Must be called during process teardown.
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
/// `theap` must be null or a thread heap that stays live until the calling
/// thread exits or re-arms the hook.
#[inline]
pub(crate) unsafe fn exit_hook_arm(theap: *mut mi_theap_t) {
    let key = THREAD_EXIT_KEY.load(Ordering::Acquire);
    if key != PTHREAD_KEY_INVALID {
        // SAFETY: `key` was published by `exit_hook_install`.
        let _ = unsafe { sys::pthread_setspecific(key as sys::pthread_key_t, theap.cast::<c_void>()) };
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

#[inline]
pub(crate) fn path_max() -> isize {
    // SAFETY: the path is a nul-terminated literal.
    unsafe { sys::pathconf(c"/".as_ptr(), sys::_PC_PATH_MAX) as isize }
}

#[inline]
pub(crate) fn cxx_get_new_handler() -> *mut c_void {
    // SAFETY: a process-global lookup of a nul-terminated symbol name.
    unsafe { sys::dlsym(sys::RTLD_DEFAULT, c"_ZSt15get_new_handlerv".as_ptr()) }
}
