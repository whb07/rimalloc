//! Composed `rimalloc-core` PAL in fixed-region mode using [`FixedRegion`]
//! with a non-zero `ADDRESS_BASE`.

#![cfg(all(unix, not(miri)))]

use core::alloc::Layout;
use core::ptr::NonNull;
use std::thread;

use rimalloc_core::parts::{
    ContextTls, FixedRegion, ManualExit, SpinLock, ThreadContext, ThreadContextSource,
};
use rimalloc_core::{Allocator, Pal};

#[path = "support/pal_embedder.rs"]
mod embedder;

const ADDRESS_BASE: usize = 0x1000_0000_0000;
const REGION: usize = 64 << 20;

struct BoardCtx;

// SAFETY: each thread gets its own zeroed `ThreadContext` and tears it down on exit.
unsafe impl ThreadContextSource for BoardCtx {
    fn current() -> NonNull<ThreadContext> {
        embedder::thread_context(|| unsafe { ALLOC.thread_exit() })
    }
}

struct BoardPal;

// SAFETY: composes shipped parts; donated regions lie inside `[ADDRESS_BASE, +1 GiB)`.
unsafe impl Pal for BoardPal {
    type Tls = ContextTls<BoardCtx>;
    type Memory = FixedRegion<ADDRESS_BASE, 30, { 2 << 20 }>;
    type Lock = SpinLock<ManualExit<BoardCtx, embedder::StdYield>>;
    type Threads = ManualExit<BoardCtx, embedder::StdYield>;
    type Services = embedder::PosixServices;
}

static ALLOC: Allocator<BoardPal> = Allocator::new();

fn map_region(len: usize) -> NonNull<u8> {
    embedder::map_in_span(ADDRESS_BASE, 128 << 20, 8, len)
}

fn in_region(region: NonNull<u8>, p: *const u8, len: usize) -> bool {
    in_range(region, REGION, p, len)
}

fn in_range(start: NonNull<u8>, size: usize, p: *const u8, len: usize) -> bool {
    let start = start.as_ptr() as usize;
    (p as usize) >= start && (p as usize) + len <= start + size
}

const BLOCK: usize = 1 << 20;

fn fill_heap() -> Vec<NonNull<u8>> {
    let layout = Layout::from_size_align(BLOCK, 8).unwrap();
    let mut blocks = Vec::new();
    while let Ok(slice) = ALLOC.allocate(layout) {
        blocks.push(slice.cast());
        assert!(blocks.len() <= 1024, "more memory than was donated");
    }
    blocks
}

#[test]
fn a_donated_region_is_the_whole_heap() {
    let region = map_region(REGION);

    // A range outside the address span is refused and leaves nothing behind.
    let (outside, _) = embedder::os_alloc(REGION, 64 << 10).expect("outside region");
    // SAFETY: the mapping is fresh and exclusively owned.
    assert!(!unsafe { ALLOC.add_region(outside, REGION, true) });
    embedder::os_free(outside, REGION);

    // SAFETY: the region is fresh, zeroed, inside the span, and exclusively owned.
    assert!(unsafe { ALLOC.add_region(region, REGION, true) });
    ALLOC.init();

    // SAFETY: each block is used within its size and freed once.
    unsafe {
        assert!(!ALLOC.owns(core::ptr::null()));
        let stack = 0_u64;
        assert!(!ALLOC.owns((&raw const stack).cast()));

        for size in [1, 64, 4096, 1 << 20, 8 << 20] {
            let layout = Layout::from_size_align(size, 8).unwrap();
            let slice = ALLOC.allocate(layout).expect("allocate");
            let p = slice.as_ptr().cast::<u8>();
            assert!(in_region(region, p, size), "alloc({size}) left the region");
            assert!(ALLOC.owns(p));
            assert!(ALLOC.usable_size(slice.cast()) >= size);
            p.write_bytes(0xA5, size);
            ALLOC.deallocate(slice.cast(), layout);
        }
    }

    let workers: Vec<_> = (0..4_u8)
        .map(|id| {
            thread::spawn(move || {
                let region = NonNull::new(region_addr() as *mut u8).expect("region");
                for round in 0..64 {
                    let size = 32 + (usize::from(id) * 131 + round * 17) % 4096;
                    let layout = Layout::from_size_align(size, 8).unwrap();
                    let slice = ALLOC.allocate(layout).expect("worker alloc");
                    let p = slice.as_ptr().cast::<u8>();
                    assert!(in_region(region, p, size));
                    // SAFETY: the block is used within its size and freed once.
                    unsafe {
                        p.write_bytes(id, size);
                        ALLOC.deallocate(slice.cast(), layout);
                    }
                }
            })
        })
        .collect();
    REGION_ADDR.store(
        region.as_ptr() as usize,
        std::sync::atomic::Ordering::Release,
    );
    for worker in workers {
        worker.join().expect("worker thread");
    }

    let blocks = fill_heap();
    assert!(blocks.iter().all(|p| in_region(region, p.as_ptr(), BLOCK)));
    let usable = blocks.len() * BLOCK;
    assert!(
        usable >= 24 << 20,
        "only {usable} bytes of the region are usable"
    );

    const SECOND: usize = (32 << 20) + (1 << 20);
    let second = map_region(SECOND);
    // SAFETY: the region is fresh, zeroed, inside the span and unused.
    assert!(unsafe { ALLOC.add_region(second, SECOND, true) });
    let more = fill_heap();
    assert!(
        more.iter()
            .all(|p| in_range(second, SECOND, p.as_ptr(), BLOCK))
    );
    assert!(
        more.len() * BLOCK >= 24 << 20,
        "only {} more blocks after the second donation",
        more.len()
    );

    let block_layout = Layout::from_size_align(BLOCK, 8).unwrap();
    // SAFETY: each block is freed once.
    unsafe {
        for p in blocks.into_iter().chain(more) {
            ALLOC.deallocate(p, block_layout);
        }
        let again = ALLOC
            .allocate(block_layout)
            .expect("freed memory was not reusable");
        ALLOC.deallocate(again.cast(), block_layout);
    }
}

static REGION_ADDR: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn region_addr() -> usize {
    loop {
        let addr = REGION_ADDR.load(std::sync::atomic::Ordering::Acquire);
        if addr != 0 {
            return addr;
        }
        thread::yield_now();
    }
}
