//! Medium blocks when no arena has room for a regular 512 KiB medium page: the
//! allocator falls back to a compact page of fewer slices, which must behave
//! as an ordinary page of its bin: several blocks, abandonment at thread exit,
//! and reclamation by another thread.

#![cfg(all(unix, not(miri)))]

use core::alloc::Layout;
use core::ptr::NonNull;
use std::thread;

use rimalloc_core::Allocator;
use rimalloc_core::parts::FixedRegion;

#[path = "support/pal_embedder.rs"]
mod embedder;

type BoardPal = embedder::PosixPal<FixedRegion, embedder::QuietServices>;

static ALLOC: Allocator<BoardPal> = Allocator::new();

const REGION: usize = 96 << 20;
/// A large-bin size: once no 4 MiB run is left, each block takes a 4-slice page.
const FILLER: usize = 200 << 10;
/// A medium-bin size of which four fit one 64 KiB slice.
const MEDIUM: usize = 16 << 10;

fn fill(p: NonNull<u8>, len: usize, tag: u8) {
    // SAFETY: the block is live and at least `len` bytes.
    unsafe { p.as_ptr().write_bytes(tag, len) };
}

fn intact(p: NonNull<u8>, len: usize, tag: u8) -> bool {
    // SAFETY: the block is live and at least `len` bytes.
    embedder::bytes_all_eq(unsafe { core::slice::from_raw_parts(p.as_ptr(), len) }, tag)
}

#[test]
fn medium_blocks_use_compact_pages_when_no_medium_page_fits() {
    let filler = Layout::from_size_align(FILLER, 8).unwrap();
    let medium = Layout::from_size_align(MEDIUM, 8).unwrap();

    let region = embedder::os_alloc(REGION, 64 << 10).expect("host memory");
    // SAFETY: the mapping is fresh, exclusively owned, and never released.
    assert!(unsafe { ALLOC.add_region(region, REGION, false) });

    // Leave no run of free slices as long as a filler page, so none as long as
    // a medium page (8 slices) either.
    let mut fillers: Vec<NonNull<u8>> = Vec::new();
    while let Ok(block) = ALLOC.allocate(filler) {
        fillers.push(block.cast());
        assert!(fillers.len() < 4096, "more memory than was donated");
    }
    assert!(fillers.len() > 8);
    // Open two 4-slice runs that are not adjacent.
    for index in [fillers.len() - 1, fillers.len() - 3] {
        // SAFETY: each block is live and freed once.
        unsafe { ALLOC.deallocate(fillers.swap_remove(index), filler) };
    }
    assert!(
        ALLOC
            .allocate(Layout::from_size_align(MEDIUM * 30, 8).unwrap())
            .is_err(),
        "a run long enough for a regular medium page is still free"
    );

    // A second thread takes medium blocks from compact pages and exits holding
    // some of them, which abandons their pages with free blocks left.
    let kept: Vec<usize> = thread::spawn(move || {
        let mut blocks: Vec<NonNull<u8>> = Vec::new();
        for tag in 0..6u8 {
            let block: NonNull<u8> = ALLOC
                .allocate(medium)
                .expect("a medium block from a compact page")
                .cast();
            fill(block, MEDIUM, tag);
            blocks.push(block);
        }
        for (tag, block) in blocks.iter().enumerate() {
            assert!(intact(*block, MEDIUM, tag as u8), "block {tag} overwritten");
        }
        // Free every other block; keep the rest live across the thread's exit.
        let mut kept = Vec::new();
        for (index, block) in blocks.into_iter().enumerate() {
            if index % 2 == 0 {
                // SAFETY: the block is live and freed once.
                unsafe { ALLOC.deallocate(block, medium) };
            } else {
                kept.push(block.as_ptr() as usize);
            }
        }
        kept
    })
    .join()
    .unwrap();

    // This thread now allocates the same size: it reclaims the abandoned
    // compact pages before asking for fresh ones.
    let mut mine: Vec<NonNull<u8>> = Vec::new();
    for tag in 0..6u8 {
        let Ok(block) = ALLOC.allocate(medium) else {
            break;
        };
        let block: NonNull<u8> = block.cast();
        assert!(
            !kept.contains(&(block.as_ptr() as usize)),
            "a live block was handed out again"
        );
        fill(block, MEDIUM, 0x80 + tag);
        mine.push(block);
    }
    assert!(
        mine.len() >= 3,
        "the blocks the exited thread freed were not reused: {}",
        mine.len()
    );

    for (index, addr) in kept.iter().enumerate() {
        let block = NonNull::new(*addr as *mut u8).unwrap();
        assert!(
            intact(block, MEDIUM, (index * 2 + 1) as u8),
            "a block kept across thread exit was overwritten"
        );
        // SAFETY: the block is live and freed once.
        unsafe { ALLOC.deallocate(block, medium) };
    }
    for (tag, block) in mine.into_iter().enumerate() {
        assert!(intact(block, MEDIUM, 0x80 + tag as u8));
        // SAFETY: the block is live and freed once.
        unsafe { ALLOC.deallocate(block, medium) };
    }
    for block in fillers {
        // SAFETY: the block is live and freed once.
        unsafe { ALLOC.deallocate(block, filler) };
    }

    // Everything is free again: the arena coalesces back into long runs.
    let big = Layout::from_size_align(8 << 20, 8).unwrap();
    let block = ALLOC.allocate(big).expect("the heap is whole again");
    // SAFETY: the block is live and freed once.
    unsafe { ALLOC.deallocate(block.cast(), big) };
}
