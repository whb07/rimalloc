//! Fixed-region mode at its edges, with the default address span, hosted on a
//! POSIX system: initialization before any memory exists, a refused region
//! that the embedder goes on using, memory that is not zero, and a region
//! that starts at an odd address. Build with `--cfg mi_pal="hooks"`.
//!
//! One test in its own binary: its steps depend on their order.

#![cfg(mi_pal = "hooks")]

use core::ptr::NonNull;

use rimalloc::hooks;
use rimalloc::raw::{mi_free, mi_is_in_heap_region, mi_malloc, mi_usable_size, mi_zalloc};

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
fn fill_heap(tag: u8) -> Vec<*mut u8> {
    let mut blocks = Vec::new();
    loop {
        // SAFETY: the block is written within its size.
        let p = unsafe { mi_malloc(BLOCK) }.cast::<u8>();
        if p.is_null() {
            return blocks;
        }
        unsafe { p.write_bytes(tag, BLOCK) };
        blocks.push(p);
        assert!(blocks.len() <= 1024, "more memory than was donated");
    }
}

fn release(blocks: Vec<*mut u8>, tag: u8) {
    for p in blocks {
        // SAFETY: each block is live, `BLOCK` bytes, and freed once.
        unsafe {
            let intact = core::slice::from_raw_parts(p, BLOCK)
                .iter()
                .all(|byte| *byte == tag);
            assert!(intact, "a block was overwritten");
            mi_free(p.cast());
        }
    }
}

#[test]
fn initialization_refusal_dirty_memory_and_odd_addresses() {
    // Initialized with no memory at all: allocation fails, and foreign/null
    // pointer checks must not fault while `_mi_page_map` is still null.
    hooks::init();
    let mut stack_word = 0usize;
    let foreign = core::ptr::addr_of_mut!(stack_word).cast();
    // SAFETY: null and foreign lookups before any region exists must return
    // false/0/no-op rather than dereferencing a null page map.
    unsafe {
        assert!(!mi_is_in_heap_region(core::ptr::null()));
        assert!(!mi_is_in_heap_region(foreign));
        assert_eq!(mi_usable_size(core::ptr::null()), 0);
        assert_eq!(mi_usable_size(foreign), 0);
        mi_free(core::ptr::null_mut());
        mi_free(foreign);
        assert!(mi_malloc(100).is_null());
    }

    // A region too small for an arena and its page map is refused and stays
    // the embedder's, which scribbles on it from here on. With the default
    // full address span, the page map alone takes 4 MiB + submap, so a 3 MiB
    // region cannot hold the page map plus a 2 MiB arena.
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
    // SAFETY: the block is read within its size and freed once.
    unsafe {
        let p = mi_zalloc(64 << 10).cast::<u8>();
        assert!(
            within(first, FIRST, p, 64 << 10),
            "served from outside the region"
        );
        assert!(
            core::slice::from_raw_parts(p, 64 << 10)
                .iter()
                .all(|byte| *byte == 0),
            "a zeroed allocation holds old bytes"
        );
        mi_free(p.cast());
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
            blocks.iter().any(|p| within(first, FIRST, *p, BLOCK)),
            "nothing was served from the first region"
        );
        assert!(
            blocks.iter().any(|p| within(second, SECOND, *p, BLOCK)),
            "nothing was served from the second region"
        );
        assert!(
            blocks
                .iter()
                .all(|p| within(first, FIRST, *p, BLOCK) || within(second, SECOND, *p, BLOCK)),
            "a block lies outside the donated regions"
        );
        scribble(!round);
        release(blocks, 0xc0 | round);
    }
}
