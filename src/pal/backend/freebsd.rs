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

use core::ffi::CStr;
#[cfg(not(miri))]
use core::ffi::c_void;
#[cfg(not(miri))]
use core::ptr::NonNull;

#[cfg(not(miri))]
use rimalloc_core::parts::WaitLock;
#[cfg(not(miri))]
use rimalloc_core::{
    CommitOutcome, DecommitOutcome, HostHooks, MemConfig, MemorySource, OsAlloc, OsAllocRequest,
    OsError, PageAccess,
};

#[cfg(any(test, rimalloc_errno_get))]
pub(crate) use posix::last_errno as get_errno;
#[cfg(any(test, rimalloc_errno))]
pub(crate) use posix::set_errno;
#[cfg(any(test, rimalloc_errno))]
pub(crate) use sys::{EINVAL, ENOMEM};

#[cfg(all(test, not(miri)))]
pub(crate) use posix::thread_exit_key;

#[cfg(not(miri))]
pub(crate) type Tls = tls::Tls;
#[cfg(not(miri))]
pub(crate) type Lock = WaitLock<posix::SysWait>;
#[cfg(not(miri))]
pub(crate) const HOSTED: HostHooks = HostHooks {
    remove_exit_hook: posix::remove_exit_hook,
    process_info: posix::process_info_kib,
    register_fork_handlers: posix::register_fork_handlers,
    ..tls::HOOKS
};

pub(crate) struct Os;

#[cfg(not(miri))]
// SAFETY: anonymous `mmap` returns exclusively owned, page-aligned, zeroed
// memory; `free`/`decommit`/`reset`/`protect` preserve `errno` and never unwind.
unsafe impl rimalloc_core::Memory for Os {
    const SOURCE: MemorySource = MemorySource::Reservable;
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
unsafe impl rimalloc_core::Services for Os {
    const HAS_FORK: bool = true;

    fn abort() -> ! {
        // SAFETY: `abort` has no preconditions.
        unsafe { sys::abort() }
    }

    fn clock_now_ms() -> Option<u64> {
        posix::clock_now_ms(sys::CLOCK_MONOTONIC)
    }

    #[cfg(not(miri))]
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
        posix::getenv(name, result)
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
