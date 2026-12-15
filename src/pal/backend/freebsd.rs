//! FreeBSD: ELF thread-local storage defined in assembly, a lock on
//! `_umtx_op`, and the C library for everything else. Built and checked
//! against the `libc` crate; never run.

#[cfg(not(miri))]
#[path = "../lock/futex.rs"]
mod lock;
#[cfg(miri)]
#[path = "../lock/spin.rs"]
mod lock;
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

#[cfg(any(
    test,
    mi_export_libc_aliases,
    mi_osx_interpose,
    mi_export_msvc_aliases
))]
use core::ffi::c_int;
use core::ffi::{CStr, c_void};
use core::ptr::NonNull;

use crate::pal::contract::{
    self, CommitOutcome, DecommitOutcome, OsAlloc, OsAllocRequest, OsError, OsMemConfig,
    PageAccess,
};
#[cfg(not(miri))]
use crate::pal::contract::ProcessInfo;
use crate::types::{ThreadHeap};

pub(crate) use lock::Lock;
#[cfg(any(
    test,
    mi_export_libc_aliases,
    mi_osx_interpose,
    mi_export_msvc_aliases
))]
pub(crate) use sys::{EINVAL, ENOMEM};
pub(crate) use tls::Tls;

#[cfg(all(test, not(miri)))]
pub(crate) use posix::thread_exit_key;

pub(crate) struct Os;

impl contract::Memory for Os {
    fn mem_init(config: &mut OsMemConfig, _allow_thp: bool) {
        posix::mem_init_page_size(config);
        config.large_page_size = 0;
        config.has_overcommit = true;
        config.has_partial_free = true;
        config.has_virtual_reserve = true;
        config.has_transparent_huge_pages = false;
    }

    unsafe fn alloc(req: OsAllocRequest) -> Result<OsAlloc, OsError> {
        let protect_flags = match req.commit {
            crate::pal::CommitMode::Commit => sys::PROT_READ | sys::PROT_WRITE,
            crate::pal::CommitMode::ReserveOnly => sys::PROT_NONE,
        };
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

impl contract::Threads for Os {
    unsafe fn exit_hook_install() {
        unsafe { posix::exit_hook_install() };
    }

    #[cfg(not(miri))]
    unsafe fn exit_hook_remove() {
        unsafe { posix::exit_hook_remove() };
    }

    unsafe fn exit_hook_arm(theap: Option<NonNull<ThreadHeap>>) {
        unsafe { posix::exit_hook_arm(theap) };
    }

    fn yield_now() {
        posix::yield_now();
    }
}

impl contract::Services for Os {
    type IrqState = ();

    fn abort() -> ! {
        // SAFETY: `abort` has no preconditions.
        unsafe { sys::abort() }
    }

    fn clock_now_ms() -> Option<i64> {
        posix::clock_now_ms()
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

    fn getenv(name: &CStr, result: &mut [u8]) -> Option<usize> {
        posix::getenv(name, result)
    }

    #[cfg(not(miri))]
    fn process_info(pinfo: &mut ProcessInfo) {
        posix::process_info_kib(pinfo);
    }

    #[cfg(any(test, mi_export_libc_aliases, mi_osx_interpose))]
    fn get_errno() -> c_int {
        posix::last_errno()
    }

    #[cfg(any(
        test,
        mi_export_libc_aliases,
        mi_osx_interpose,
        mi_export_msvc_aliases
    ))]
    fn set_errno(err: c_int) {
        posix::set_errno(err);
    }

    fn register_fork_handlers(
        prepare: extern "C" fn(),
        parent: extern "C" fn(),
        child: extern "C" fn(),
    ) {
        // SAFETY: the handlers are plain functions that live for the whole process.
        let _ = unsafe { sys::pthread_atfork(Some(prepare), Some(parent), Some(child)) };
    }

    #[inline(always)]
    fn irq_enter() {}

    #[inline(always)]
    unsafe fn irq_exit(_state: ()) {}
}

// The loader runs the allocator's process hooks through these sections.
#[cfg(not(miri))]
#[used]
#[unsafe(link_section = ".init_array")]
pub(crate) static PROCESS_ATTACH: unsafe extern "C" fn() = crate::pal::mi_process_attach;

#[cfg(not(miri))]
#[used]
#[unsafe(link_section = ".fini_array")]
pub(crate) static PROCESS_DETACH: unsafe extern "C" fn() = crate::pal::mi_process_detach;
