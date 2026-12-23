//! The committed statistic on a platform that overcommits but does not promise
//! zeroed memory: reusing a range must not charge it again.

#![cfg(all(unix, not(miri)))]

use rimalloc_core::{Allocator, MemConfig, Memory, OsAlloc, OsAllocRequest, OsError};

#[path = "support/pal_embedder.rs"]
mod embedder;

struct OvercommitMemory;

// SAFETY: forwards to `PosixMemory`; not claiming zeroed memory is always true.
unsafe impl Memory for OvercommitMemory {
    const OS_ALLOC_AVAILABLE: bool = true;
    const HAS_VIRTUAL_RESERVE: bool = false;
    const SUPPORTS_ALIGNED_HINT: bool = false;
    const FOREIGN_POINTERS: bool = true;
    const ADDRESS_BASE: bool = false;
    const ARENA_RESERVE_BYTES_BY_DEFAULT: usize = 2 << 20;

    fn mem_config() -> MemConfig {
        embedder::PosixMemory::mem_config().with_overcommit(true)
    }

    unsafe fn alloc(req: OsAllocRequest) -> Result<OsAlloc, OsError> {
        // SAFETY: forwarded.
        let alloc = unsafe { embedder::PosixMemory::alloc(req) }?;
        Ok(OsAlloc {
            is_zero: false,
            ..alloc
        })
    }

    embedder::forward_memory!(embedder::PosixMemory: free, commit, decommit, reset, protect);
}

static ALLOC: Allocator<embedder::PosixPal<OvercommitMemory>> = Allocator::new();

#[test]
fn reusing_memory_charges_it_once() {
    for _ in 0..200 {
        let block = ALLOC.alloc_raw(1 << 20).expect("host memory");
        // SAFETY: the block is live and freed once.
        unsafe { ALLOC.free_raw(Some(block)) };
    }
    let stats = ALLOC.stats();
    assert!(
        stats.committed_bytes <= stats.reserved_bytes,
        "committed {} of {} reserved bytes",
        stats.committed_bytes,
        stats.reserved_bytes
    );
}
