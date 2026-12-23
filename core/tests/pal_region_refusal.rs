//! A region `add_region` refuses is still the caller's: nothing may be carved
//! from it, also on a platform that reports a large page size.

#![cfg(all(unix, not(miri)))]

use rimalloc_core::parts::FixedRegion;
use rimalloc_core::{Allocator, MemConfig, Memory};

#[path = "support/pal_embedder.rs"]
mod embedder;

struct LargePageRegion;

// SAFETY: forwards to `FixedRegion`, with a large page size.
unsafe impl Memory for LargePageRegion {
    const OS_ALLOC_AVAILABLE: bool = FixedRegion::<0>::OS_ALLOC_AVAILABLE;
    const HAS_VIRTUAL_RESERVE: bool = FixedRegion::<0>::HAS_VIRTUAL_RESERVE;
    const SUPPORTS_ALIGNED_HINT: bool = FixedRegion::<0>::SUPPORTS_ALIGNED_HINT;
    const FOREIGN_POINTERS: bool = FixedRegion::<0>::FOREIGN_POINTERS;
    const ADDRESS_BASE: bool = false;

    fn mem_config() -> MemConfig {
        let page = embedder::page_size();
        MemConfig::new(page, page, MemConfig::DEFAULT.virtual_address_bits())
            .with_min_arena_size(2 << 20)
            .with_large_page_size(256 << 10)
    }

    embedder::forward_memory!(FixedRegion: alloc, free, commit, decommit, reset, protect);
}

static ALLOC: Allocator<embedder::PosixPal<LargePageRegion, embedder::QuietServices>> =
    Allocator::new();

#[test]
fn a_refused_region_is_left_alone() {
    const LEN: usize = 32 << 20;
    const STEP: usize = 16 << 10;
    let region = embedder::os_alloc(LEN, 2 << 20).expect("host memory");
    // An odd start, so that alignment inside the region costs the most.
    // SAFETY: inside the mapping, which this test owns.
    let start = unsafe { region.add(STEP) };
    unsafe { start.write_bytes(0xAA, LEN - STEP) };
    for len in (STEP..LEN - STEP).step_by(STEP) {
        // SAFETY: the range is owned, writable, and offered once more only
        // after it was refused.
        if unsafe { ALLOC.add_region(start, len, false) } {
            assert!(ALLOC.alloc_raw(100).is_ok());
            return;
        }
        // SAFETY: the refused range is this test's again.
        let bytes = unsafe { core::slice::from_raw_parts(start.as_ptr(), len) };
        assert!(
            embedder::bytes_all_eq(bytes, 0xAA),
            "a refused region of {len:#x} bytes was written"
        );
    }
    panic!("no region was accepted");
}
