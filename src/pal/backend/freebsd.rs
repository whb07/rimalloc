//! FreeBSD: ELF thread-local storage defined in assembly, a lock on
//! `_umtx_op`, and the C library for everything else. Built and checked
//! against the `libc` crate; never run.

#[path = "../posix.rs"]
mod posix;
#[path = "../sys/freebsd.rs"]
pub(crate) mod sys;
#[cfg(not(miri))]
#[path = "../tls/elf.rs"]
mod tls;
#[cfg(miri)]
#[path = "../tls/std_tls.rs"]
mod tls;

#[cfg(any(test, rimalloc_errno))]
use core::ffi::c_int;
use core::ffi::{CStr, c_void};
use core::ptr::NonNull;
#[cfg(not(miri))]
use core::sync::atomic::AtomicU32;

#[cfg(not(miri))]
use crate::pal::contract::ProcessInfo;
use crate::pal::contract::{
    self, CommitOutcome, DecommitOutcome, MemConfig, OsAlloc, OsAllocRequest, OsError, PageAccess,
};
#[cfg(miri)]
use crate::pal::parts::SpinLock;
#[cfg(not(miri))]
use crate::pal::parts::{WaitLock, WaitWord};

#[cfg(any(test, rimalloc_errno))]
pub(crate) use sys::{EINVAL, ENOMEM};

#[cfg(any(test, rimalloc_errno_get))]
#[inline(always)]
pub(crate) fn get_errno() -> c_int {
    posix::last_errno()
}

#[cfg(any(test, rimalloc_errno))]
#[inline(always)]
pub(crate) fn set_errno(err: c_int) {
    posix::set_errno(err);
}

#[cfg(all(test, not(miri)))]
pub(crate) use posix::thread_exit_key;

#[cfg(not(miri))]
pub(crate) struct SysWait;

// SAFETY: `_umtx_op` sleeps while `*word == expected` and wakes one waiter,
// preserving `errno` without allocating or unwinding.
#[cfg(not(miri))]
unsafe impl WaitWord for SysWait {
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

pub(crate) struct HostPal;

// SAFETY: composes FreeBSD ELF TLS, POSIX memory, `_umtx_op` WaitLock, POSIX
// threads, and FreeBSD services.
unsafe impl contract::Pal for HostPal {
    type Tls = tls::Tls;
    type Memory = Os;
    #[cfg(not(miri))]
    type Lock = WaitLock<SysWait>;
    #[cfg(miri)]
    type Lock = SpinLock<Os>;
    type Threads = Os;
    type Services = Os;
    const SIMD_ZERO: bool = true;
}

pub(crate) struct Os;

// SAFETY: anonymous `mmap` returns exclusively owned, page-aligned, zeroed
// memory; `free`/`decommit`/`reset`/`protect` preserve `errno` and never unwind.
unsafe impl contract::Memory for Os {
    const OS_ALLOC_AVAILABLE: bool = true;
    const HAS_VIRTUAL_RESERVE: bool = true;
    const SUPPORTS_ALIGNED_HINT: bool = true;
    const FOREIGN_POINTERS: bool = false;
    const ADDRESS_BASE: bool = false;

    fn mem_config() -> MemConfig {
        posix::mem_init_config()
    }

    unsafe fn alloc(req: OsAllocRequest) -> Result<OsAlloc, OsError> {
        let protect_flags = posix::commit_prot(req.commit);
        // FreeBSD has had no `MAP_NORESERVE` since version 11.
        let flags = sys::MAP_PRIVATE | sys::MAP_ANONYMOUS;
        let ptr =
            unsafe { posix::mmap_anonymous(req.hint, req.size.get(), protect_flags, flags, -1) }?;
        // Large pages are not requested on FreeBSD.
        Ok(OsAlloc {
            ptr,
            is_large: false,
            is_zero: true,
        })
    }

    unsafe fn free(addr: NonNull<u8>, size: usize) -> Result<(), OsError> {
        unsafe { posix::free(addr, size) }
    }

    unsafe fn commit(start: NonNull<u8>, size: usize) -> Result<CommitOutcome, OsError> {
        unsafe { posix::commit(start, size) }
    }

    unsafe fn decommit(start: NonNull<u8>, size: usize) -> Result<DecommitOutcome, OsError> {
        unsafe {
            // FreeBSD's `MADV_DONTNEED` preserves page contents and swaps them
            // out under pressure; `MADV_FREE` discards anonymous pages.
            let res = posix::madvise_retry_eagain(start, size, sys::MADV_FREE);
            posix::finish_decommit(start, size, res)
        }
    }

    unsafe fn reset(start: NonNull<u8>, size: usize) -> Result<(), OsError> {
        unsafe { posix::reset(start, size) }
    }

    unsafe fn protect(start: NonNull<u8>, size: usize, access: PageAccess) -> Result<(), OsError> {
        unsafe { posix::protect(start, size, access) }
    }
}

// SAFETY: FreeBSD libc services never allocate from this allocator or unwind.
unsafe impl contract::Services for Os {
    fn abort() -> ! {
        // SAFETY: `abort` has no preconditions.
        unsafe { sys::abort() }
    }

    fn clock_now_ms() -> Option<i64> {
        posix::clock_now_ms(sys::CLOCK_MONOTONIC)
    }

    fn random_buf(buf: &mut [u8]) -> bool {
        if !buf.is_empty() {
            // SAFETY: `buf` is writable for `buf.len()` bytes.
            unsafe { sys::arc4random_buf(buf.as_mut_ptr().cast::<c_void>(), buf.len()) };
        }
        true
    }

    fn write_stderr(msg: &[u8]) {
        posix::write_stderr(msg);
    }

    fn getenv(name: &CStr, result: &mut [u8]) -> Result<Option<usize>, ()> {
        // SAFETY: `issetugid` takes no arguments, never allocates, and never
        // modifies `errno`.
        #[cfg(not(miri))]
        if unsafe { sys::issetugid() != 0 } {
            return Ok(None);
        }
        posix::getenv(name, result)
    }

    #[cfg(not(miri))]
    fn process_info(pinfo: ProcessInfo) -> ProcessInfo {
        posix::process_info_kib(pinfo)
    }

    const HAS_FORK: bool = true;

    fn register_fork_handlers(
        prepare: extern "C" fn(),
        parent: extern "C" fn(),
        child: extern "C" fn(),
    ) {
        // SAFETY: the handlers are plain functions that live for the whole process.
        let _ = unsafe { sys::pthread_atfork(Some(prepare), Some(parent), Some(child)) };
    }
}

// The loader runs the allocator's process hooks through these sections.
#[cfg(not(miri))]
#[used]
#[unsafe(link_section = ".init_array")]
pub(crate) static PROCESS_ATTACH: unsafe extern "C" fn() = crate::pal::process_attach;

#[cfg(not(miri))]
#[used]
#[unsafe(link_section = ".fini_array")]
pub(crate) static PROCESS_DETACH: unsafe extern "C" fn() = crate::pal::process_detach;
