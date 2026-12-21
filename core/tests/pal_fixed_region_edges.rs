//! Fixed-region mode edge cases with default [`FixedRegion`] address span:
//! initialization before any memory exists, refused region, dirty memory, and
//! odd-aligned region start.

#![cfg(all(unix, not(miri)))]

use core::alloc::Layout;
use core::ptr::NonNull;

use rimalloc_core::Allocator;
use rimalloc_core::parts::FixedRegion;

#[path = "support/pal_embedder.rs"]
mod embedder;

type BoardPal = embedder::PosixPal<FixedRegion, embedder::QuietServices>;

static ALLOC: Allocator<BoardPal> = Allocator::new();

const MIB: usize = 1 << 20;
const BLOCK: usize = MIB;

fn dirty_region(len: usize, fill: u8) -> NonNull<u8> {
    let region = embedder::os_alloc(len, 64 << 10).expect("host memory");
    // SAFETY: the mapping is fresh, `len` bytes, and exclusively owned.
    unsafe { region.as_ptr().write_bytes(fill, len) };
    region
}

fn within(start: NonNull<u8>, len: usize, p: *const u8, size: usize) -> bool {
    let base = start.as_ptr() as usize;
    let addr = p as usize;
    addr >= base && addr.checked_add(size).is_some_and(|end| end <= base + len)
}

fn fill_heap(tag: u8) -> Vec<NonNull<u8>> {
    let layout = Layout::from_size_align(BLOCK, 8).unwrap();
    let mut blocks = Vec::new();
    while let Ok(slice) = ALLOC.allocate(layout) {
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
            assert!(
                embedder::bytes_all_eq(core::slice::from_raw_parts(p.as_ptr(), BLOCK), tag),
                "a block was overwritten"
            );
            ALLOC.deallocate(p, layout);
        }
    }
}

#[test]
fn initialization_refusal_dirty_memory_and_odd_addresses() {
    ALLOC.init();
    let stack_word = 0usize;
    let foreign = core::ptr::addr_of!(stack_word).cast::<u8>();
    assert!(!ALLOC.owns(core::ptr::null()));
    assert!(!ALLOC.owns(foreign));
    assert!(
        ALLOC
            .allocate(Layout::from_size_align(100, 8).unwrap())
            .is_err()
    );

    const REFUSED: usize = 3 * MIB;
    let refused = dirty_region(REFUSED, 0xaa);
    // SAFETY: the region is exclusively owned and reported as not zero.
    assert!(!unsafe { ALLOC.add_region(refused, REFUSED, false) });
    let scribble = |fill: u8| unsafe { refused.as_ptr().write_bytes(fill, REFUSED) };
    scribble(0x5a);

    const FIRST: usize = 96 * MIB;
    let first = dirty_region(FIRST, 0xaa);
    // SAFETY: as above.
    assert!(unsafe { ALLOC.add_region(first, FIRST, false) });
    let zlayout = Layout::from_size_align(64 << 10, 8).unwrap();
    let slice = ALLOC.allocate_zeroed(zlayout).expect("allocate_zeroed");
    let p = slice.as_ptr().cast::<u8>();
    assert!(
        within(first, FIRST, p, 64 << 10),
        "served from outside the region"
    );
    // SAFETY: the block is read within its size and freed once.
    unsafe {
        assert!(
            embedder::bytes_all_eq(core::slice::from_raw_parts(p, 64 << 10), 0),
            "a zeroed allocation holds old bytes"
        );
        ALLOC.deallocate(slice.cast(), zlayout);
    }

    const SECOND: usize = 64 * MIB;
    let second = dirty_region(SECOND, 0xaa);
    // SAFETY: one byte into an exclusively owned mapping, one byte shorter.
    let odd = unsafe { second.add(1) };
    assert!(unsafe { ALLOC.add_region(odd, SECOND - 1, false) });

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
