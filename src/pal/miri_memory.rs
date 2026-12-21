//! OS memory under Miri: plain allocations Miri tracks, so the allocator runs
//! end to end under it and a use of released memory is an error Miri reports.
//!
//! Miri has no `mmap` flags, `madvise` or `mprotect`, so this backend describes
//! a host without them: no placement hints, no partial unmapping, and no
//! reserve-then-commit. An allocation is freed whole; commit, decommit, reset
//! and protect succeed without changing anything.

use core::alloc::Layout;
use core::ptr::NonNull;
use std::sync::Mutex;

use super::Os;
use crate::pal::contract::{
    self, CommitOutcome, DecommitOutcome, MemConfig, OsAlloc, OsAllocRequest, OsError, PageAccess,
};

const PAGE_SIZE: usize = 4096;

/// Address and layout of each live allocation: `free` is told the size but not
/// the alignment, which the host allocator needs back.
static LIVE: Mutex<Vec<(usize, Layout)>> = Mutex::new(Vec::new());

// SAFETY: Miri allocations are exclusively owned, page-aligned, zeroed, and
// tracked until `free` releases them.
unsafe impl contract::Memory for Os {
    const OS_ALLOC_AVAILABLE: bool = true;
    const SUPPORTS_ALIGNED_HINT: bool = false;
    const HAS_VIRTUAL_RESERVE: bool = false;
    const FOREIGN_POINTERS: bool = false;
    const ADDRESS_BASE: bool = false;
    // Keeps the interpreter's footprint small: an arena is one zeroed block.
    const ARENA_RESERVE_BYTES_BY_DEFAULT: usize = 64 * 1024 * 1024;
    const PAGEMAP_COMMIT_BY_DEFAULT: bool = true;

    fn mem_config() -> MemConfig {
        MemConfig::new(
            PAGE_SIZE,
            PAGE_SIZE,
            rimalloc_core::__raw::config::MAX_VA_BITS,
        )
        .with_can_decommit(true)
    }

    unsafe fn alloc(req: OsAllocRequest) -> Result<OsAlloc, OsError> {
        let align = req.try_alignment.get().max(PAGE_SIZE);
        let layout = Layout::from_size_align(req.size.get(), align)
            .map_err(|_| OsError::new(super::sys::ENOMEM))?;
        // SAFETY: the request size is nonzero.
        let ptr = NonNull::new(unsafe { std::alloc::alloc_zeroed(layout) })
            .ok_or(OsError::new(super::sys::ENOMEM))?;
        LIVE.lock().unwrap().push((ptr.as_ptr().addr(), layout));
        Ok(OsAlloc {
            ptr,
            is_large: false,
            is_zero: true,
        })
    }

    unsafe fn free(addr: NonNull<u8>, size: usize) -> Result<(), OsError> {
        let layout = {
            let mut live = LIVE.lock().unwrap();
            let index = live
                .iter()
                .position(|&(base, _)| base == addr.as_ptr().addr())
                .expect("the allocator frees an allocation whole, from its base");
            live.swap_remove(index).1
        };
        assert_eq!(
            layout.size(),
            size,
            "the allocator frees an allocation whole"
        );
        // SAFETY: `addr` was returned by `alloc` for exactly `layout` and is
        // freed once: its entry was just removed.
        unsafe { std::alloc::dealloc(addr.as_ptr(), layout) };
        Ok(())
    }

    unsafe fn commit(_start: NonNull<u8>, _size: usize) -> Result<CommitOutcome, OsError> {
        Ok(CommitOutcome { is_zero: false })
    }

    unsafe fn decommit(_start: NonNull<u8>, _size: usize) -> Result<DecommitOutcome, OsError> {
        Ok(DecommitOutcome {
            needs_recommit: false,
        })
    }

    unsafe fn reset(_start: NonNull<u8>, _size: usize) -> Result<(), OsError> {
        Ok(())
    }

    unsafe fn protect(
        _start: NonNull<u8>,
        _size: usize,
        _access: PageAccess,
    ) -> Result<(), OsError> {
        Ok(())
    }
}
