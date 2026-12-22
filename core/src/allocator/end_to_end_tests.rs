//! Whole-allocator runs small enough for Miri. They cover the paths that give
//! memory back (a page to its arena, an OS-backed page to the OS, a destroyed
//! heap, an exiting thread's heap) and the ones that pass a page between
//! threads. `scripts/check-miri.sh` runs them on the test platform
//! (`core/src/test_pal.rs`), whose memory part is the Rust allocator, so under
//! Miri using released memory, or a reference that outlived what it points
//! to, is an error.

use core::alloc::Layout;
use core::ptr::NonNull;
use std::sync::mpsc;
use std::thread;

use crate::allocator::config::ARENA_SLICE_SIZE;
use crate::allocator::options::{OptionId, OptionOverrides};
use crate::test_pal::TestPal as P;
use crate::{Allocator, Heap};

const RIMALLOC: Allocator<P> = Allocator::new();

/// A block handed to another thread.
struct Sent(NonNull<u8>);

// SAFETY: a block is plain memory; the tests free each exactly once.
unsafe impl Send for Sent {}

fn layout(size: usize) -> Layout {
    Layout::from_size_align(size, 8).unwrap()
}

/// Allocates `count` blocks of `size` bytes and writes all of each.
fn fill(count: usize, size: usize) -> Vec<NonNull<u8>> {
    (0..count)
        .map(|i| {
            let block = RIMALLOC.allocate(layout(size)).unwrap().cast::<u8>();
            // SAFETY: the block is `size` writable bytes.
            unsafe { block.write_bytes(i as u8, size) };
            block
        })
        .collect()
}

/// Checks each block still holds what `fill` wrote, and frees it.
///
/// # Safety
/// `blocks` are live blocks of `size` bytes from `fill`, starting at index
/// `first` and `step` apart.
unsafe fn check_and_free(blocks: &[NonNull<u8>], size: usize, first: usize, step: usize) {
    for (i, block) in blocks.iter().enumerate().skip(first).step_by(step) {
        // SAFETY: the caller's contract.
        unsafe {
            assert_eq!(block.read(), i as u8);
            assert_eq!(block.add(size - 1).read(), i as u8);
            RIMALLOC.deallocate(*block, layout(size));
        }
    }
}

/// Pages fill, empty out of order, retire, and go back to the arena; their
/// metadata slots are then used again. The thread's exit tears its heap down.
#[test]
fn pages_fill_empty_and_return_to_the_arena() {
    thread::spawn(|| {
        const SIZE: usize = 6000;
        let blocks = fill(40, SIZE);
        // SAFETY: each block is freed once, in two passes.
        unsafe {
            check_and_free(&blocks, SIZE, 0, 2);
            RIMALLOC.collect(false);
            check_and_free(&blocks, SIZE, 1, 2);
        }
        RIMALLOC.collect(true);

        let again = fill(12, SIZE);
        // SAFETY: as above.
        unsafe { check_and_free(&again, SIZE, 0, 1) };
    })
    .join()
    .unwrap();
}

/// A page with its own OS mapping is unmapped, header included, when its last
/// block is freed: first one made for an alignment no arena slice has, then
/// ordinary pages with arenas switched off.
#[test]
fn os_backed_pages_are_unmapped_when_freed() {
    thread::spawn(|| {
        let over_aligned = Layout::from_size_align(4096, 4 * ARENA_SLICE_SIZE).unwrap();
        let block = RIMALLOC.allocate(over_aligned).unwrap().cast::<u8>();
        assert!(block.as_ptr().addr().is_multiple_of(over_aligned.align()));
        // SAFETY: the block is 4096 writable bytes, freed once.
        unsafe {
            block.write_bytes(0xa5, 4096);
            RIMALLOC.deallocate(block, over_aligned);
        }

        let mut options = OptionOverrides::<crate::test_pal::TestPal>::lock();
        options.set_enabled(OptionId::DisallowArenaAlloc, true);
        let blocks = fill(8, 2048);
        // SAFETY: each block is freed once.
        unsafe { check_and_free(&blocks, 2048, 0, 1) };
        RIMALLOC.collect(true);
    })
    .join()
    .unwrap();
}

/// Dropping a heap frees its pages, live blocks included, and its thread heap.
#[test]
fn a_dropped_heap_releases_its_pages_and_live_blocks() {
    let heap = Heap::<P>::new().unwrap();
    let small = heap.allocate(layout(64)).unwrap().cast::<u8>();
    let large = heap.allocate(layout(3000)).unwrap().cast::<u8>();
    assert!(heap.owns(small.as_ptr()));
    // SAFETY: both blocks are writable for their size; `small` is freed once
    // and `large` is left for the heap to free.
    unsafe {
        small.write_bytes(1, 64);
        large.write_bytes(2, 3000);
        heap.deallocate(small, layout(64));
    }
    drop(heap);
}

/// Another thread frees a live thread's blocks; the owner finds them when it
/// next allocates, and then exits.
#[test]
fn blocks_freed_by_another_thread_come_back_to_the_owner() {
    const SIZE: usize = 512;
    let (to_main, from_owner) = mpsc::channel::<Vec<Sent>>();
    let (to_owner, from_main) = mpsc::channel::<()>();
    let owner = thread::spawn(move || {
        to_main
            .send(fill(6, SIZE).into_iter().map(Sent).collect())
            .unwrap();
        from_main.recv().unwrap();
        let again = fill(6, SIZE);
        // SAFETY: each block is freed once.
        unsafe { check_and_free(&again, SIZE, 0, 1) };
    });
    let blocks: Vec<_> = from_owner
        .recv()
        .unwrap()
        .into_iter()
        .map(|b| b.0)
        .collect();
    // SAFETY: the owner handed these live blocks over and does not touch them.
    unsafe { check_and_free(&blocks, SIZE, 0, 1) };
    to_owner.send(()).unwrap();
    owner.join().unwrap();
}

/// A thread exits with live blocks, abandoning their pages. Freeing into such
/// a page claims it: this thread reclaims it, allocates from it, and frees the
/// rest.
#[test]
fn pages_abandoned_at_thread_exit_are_reclaimed() {
    const SIZE: usize = 700;
    let blocks: Vec<_> = thread::spawn(|| fill(6, SIZE).into_iter().map(Sent).collect::<Vec<_>>())
        .join()
        .unwrap()
        .into_iter()
        .map(|b| b.0)
        .collect();
    // SAFETY: the exited thread left these blocks live; each is freed once.
    unsafe {
        check_and_free(&blocks[..1], SIZE, 0, 1);
        let mine = fill(2, SIZE);
        check_and_free(&mine, SIZE, 0, 1);
        check_and_free(&blocks, SIZE, 1, 1);
    }
    RIMALLOC.collect(true);
}

/// As above, but a third thread frees every block, so the abandoned page is
/// released by a thread that never allocated from it.
#[test]
fn an_abandoned_page_is_released_by_the_thread_that_empties_it() {
    const SIZE: usize = 900;
    let blocks = thread::spawn(|| fill(5, SIZE).into_iter().map(Sent).collect::<Vec<_>>())
        .join()
        .unwrap();
    thread::spawn(move || {
        let blocks: Vec<_> = blocks.into_iter().map(|b| b.0).collect();
        // SAFETY: the exited thread left these blocks live; each is freed once.
        unsafe { check_and_free(&blocks, SIZE, 0, 1) };
    })
    .join()
    .unwrap();
}
