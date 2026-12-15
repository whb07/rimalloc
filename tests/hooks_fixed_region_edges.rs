//! Fixed-region mode at its edges, with the default address span, hosted on a
//! POSIX system: initialization before any memory exists, a refused region
//! that the embedder goes on using, memory that is not zero, and a region
//! that starts at an odd address. Build with `--cfg rimalloc_pal="hooks"`.
//!
//! One test in its own binary: its steps depend on their order.

#![cfg(rimalloc_pal = "hooks")]

use core::alloc::Layout;
use core::ptr::NonNull;

use rimalloc::{Rimalloc, hooks};

#[path = "support/hooks_embedder.rs"]
mod embedder;

/// No page allocator, and the widest address span: a page map too large to
/// be committed up front.
struct Board;

// SAFETY: each thread has its own zeroed context for its life and the
// embedder calls `thread_exit`; donated regions are exclusively owned.
unsafe impl hooks::Platform for Board {
    fn thread_context() -> NonNull<hooks::ThreadContext> {
        embedder::thread_context()
    }

    // The allocation attempted before any region exists reports its failure.
    fn diagnostic(_msg: &[u8]) {}

    fn abort() -> ! {
        embedder::abort()
    }
}

rimalloc::set_platform!(Board);

const MIB: usize = 1 << 20;
const BLOCK: usize = MIB;

/// `len` bytes of memory holding `fill`, as a bootloader might leave it.
fn dirty_region(len: usize, fill: u8) -> NonNull<u8> {
    let region = embedder::os_alloc(len, 64 << 10).expect("host memory").ptr;
    // SAFETY: the mapping is fresh, `len` bytes, and exclusively owned.
    unsafe { region.as_ptr().write_bytes(fill, len) };
    region
}

fn within(start: NonNull<u8>, len: usize, p: *const u8, size: usize) -> bool {
    let base = start.as_ptr() as usize;
    let addr = p as usize;
    addr >= base && addr.checked_add(size).is_some_and(|end| end <= base + len)
}

/// Allocates blocks until the allocator has no more, each filled with a tag.
fn fill_heap(tag: u8) -> Vec<NonNull<u8>> {
    let layout = Layout::from_size_align(BLOCK, 8).unwrap();
    let mut blocks = Vec::new();
    while let Ok(slice) = Rimalloc.allocate(layout) {
        let p: NonNull<u8> = slice.cast();
        // SAFETY: the block is written within its size.
        unsafe { p.as_ptr().write_bytes(tag, BLOCK) };
        blocks.push(p);
        assert!(blocks.len() <= 1024, "more memory than was donated");
    }
    blocks
}

fn release(blocks: Vec<NonNull<u8>>, tag: u8) {
    let layout = Layout::from_size_align(BLOCK, 8).unwrap();
    for p in blocks {
        // SAFETY: each block is live, `BLOCK` bytes, and freed once.
        unsafe {
            let intact = core::slice::from_raw_parts(p.as_ptr(), BLOCK)
                .iter()
                .all(|byte| *byte == tag);
            assert!(intact, "a block was overwritten");
            Rimalloc.deallocate(p, layout);
        }
    }
}

#[test]
fn initialization_refusal_dirty_memory_and_odd_addresses() {
    // Initialized with no memory at all: allocation fails, and foreign/null
    // pointer checks must not fault while `PAGE_MAP` is still null.
    hooks::init();
    let stack_word = 0usize;
    let foreign = core::ptr::addr_of!(stack_word).cast::<u8>();
    // Null and foreign lookups before any region exists must return false
    // rather than dereferencing a null page map.
    assert!(!Rimalloc.owns(core::ptr::null()));
    assert!(!Rimalloc.owns(foreign));
    assert!(
        Rimalloc
            .allocate(Layout::from_size_align(100, 8).unwrap())
            .is_err()
    );

    // A region too small for an arena and its page map is refused and stays
    // the embedder's, which scribbles on it from here on.
    const REFUSED: usize = 3 * MIB;
    let refused = dirty_region(REFUSED, 0xaa);
    // SAFETY: the region is exclusively owned and reported as not zero.
    assert!(!unsafe { hooks::add_region(refused, REFUSED, false) });
    let scribble = |fill: u8| unsafe { refused.as_ptr().write_bytes(fill, REFUSED) };
    scribble(0x5a);

    // Memory that is not zero: the page map built in it must be cleared, and
    // zeroed allocations must be zero.
    const FIRST: usize = 96 * MIB;
    let first = dirty_region(FIRST, 0xaa);
    // SAFETY: as above.
    assert!(unsafe { hooks::add_region(first, FIRST, false) });
    let zlayout = Layout::from_size_align(64 << 10, 8).unwrap();
    let slice = Rimalloc.allocate_zeroed(zlayout).expect("allocate_zeroed");
    let p = slice.as_ptr().cast::<u8>();
    assert!(
        within(first, FIRST, p, 64 << 10),
        "served from outside the region"
    );
    // SAFETY: the block is read within its size and freed once.
    unsafe {
        assert!(
            core::slice::from_raw_parts(p, 64 << 10)
                .iter()
                .all(|byte| *byte == 0),
            "a zeroed allocation holds old bytes"
        );
        Rimalloc.deallocate(slice.cast(), zlayout);
    }

    // A second region at an odd address. Its part of the page map must still
    // be aligned.
    const SECOND: usize = 64 * MIB;
    let second = dirty_region(SECOND, 0xaa);
    // SAFETY: one byte into an exclusively owned mapping, one byte shorter.
    let odd = unsafe { second.add(1) };
    assert!(unsafe { hooks::add_region(odd, SECOND - 1, false) });

    for round in 0..3u8 {
        scribble(round);
        let blocks = fill_heap(0xc0 | round);
        assert!(
            blocks
                .iter()
                .any(|p| within(first, FIRST, p.as_ptr(), BLOCK)),
            "nothing was served from the first region"
        );
        assert!(
            blocks
                .iter()
                .any(|p| within(second, SECOND, p.as_ptr(), BLOCK)),
            "nothing was served from the second region"
        );
        assert!(
            blocks.iter().all(|p| {
                within(first, FIRST, p.as_ptr(), BLOCK) || within(second, SECOND, p.as_ptr(), BLOCK)
            }),
            "a block lies outside the donated regions"
        );
        release(blocks, 0xc0 | round);
    }
}
