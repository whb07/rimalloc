//! Composed `rimalloc-core` PAL with a POSIX page allocator (`os_alloc`/`os_free`).

#![cfg(all(unix, not(miri)))]

use core::alloc::Layout;
use core::ptr::NonNull;
use std::sync::{Arc, Barrier};
use std::thread;

use rimalloc_core::parts::{ContextTls, ManualExit, SpinLock, ThreadContext, ThreadContextSource};
use rimalloc_core::{Allocator, Pal, Stats};

#[path = "support/pal_embedder.rs"]
mod embedder;

struct HostCtx;

// SAFETY: each thread gets its own zeroed `ThreadContext` for its lifetime,
// and its pthread destructor runs `ALLOC.thread_exit()` before freeing it.
unsafe impl ThreadContextSource for HostCtx {
    fn current() -> NonNull<ThreadContext> {
        embedder::thread_context(|| unsafe { ALLOC.thread_exit() })
    }
}

struct HostPal;

// SAFETY: composes valid `ContextTls`, `PosixMemory`, `SpinLock`, `ManualExit`,
// and `PosixServices` upholding all `Pal` obligations.
unsafe impl Pal for HostPal {
    type Tls = ContextTls<HostCtx>;
    type Memory = embedder::PosixMemory;
    type Lock = SpinLock<ManualExit<HostCtx, embedder::StdYield>>;
    type Threads = ManualExit<HostCtx, embedder::StdYield>;
    type Services = embedder::PosixServices;
}

static ALLOC: Allocator<HostPal> = Allocator::new();

unsafe fn fill(p: *mut u8, len: usize, tag: u8) {
    unsafe { p.write_bytes(tag, len) };
}

unsafe fn holds(p: *const u8, len: usize, tag: u8) -> bool {
    unsafe { core::slice::from_raw_parts(p, len) }
        .iter()
        .all(|byte| *byte == tag)
}

#[test]
fn allocations_of_every_size_class_round_trip() {
    // SAFETY: each block is used within its size and freed once.
    unsafe {
        for (index, size) in [1, 8, 64, 1024, 64 * 1024, 4 << 20, 48 << 20]
            .into_iter()
            .enumerate()
        {
            let layout = Layout::from_size_align(size, 8).unwrap();
            let slice = ALLOC.allocate(layout).expect("allocate");
            let p = slice.as_ptr().cast::<u8>();
            assert!(ALLOC.usable_size(slice.cast()) >= size);
            assert!(ALLOC.owns(p));
            fill(p, size, index as u8);
            let grown_layout = Layout::from_size_align(size * 2, 8).unwrap();
            let grown = ALLOC
                .grow(slice.cast(), layout, grown_layout)
                .expect("grow");
            let gp = grown.as_ptr().cast::<u8>();
            assert!(holds(gp, size, index as u8));
            ALLOC.deallocate(grown.cast(), grown_layout);
        }

        let zlayout = Layout::from_size_align(4096, 8).unwrap();
        let zeroed = ALLOC.allocate_zeroed(zlayout).expect("allocate_zeroed");
        assert!(holds(zeroed.as_ptr().cast::<u8>(), 4096, 0));
        ALLOC.deallocate(zeroed.cast(), zlayout);

        assert!(!ALLOC.owns(core::ptr::null()));
        let stack = 0_u64;
        assert!(!ALLOC.owns((&raw const stack).cast()));
    }
}

#[test]
fn blocks_cross_threads_and_outlive_the_thread_that_made_them() {
    const THREADS: usize = 8;
    const BLOCKS: usize = 512;

    for round in 0..4 {
        let start = Arc::new(Barrier::new(THREADS));
        let makers: Vec<_> = (0..THREADS)
            .map(|id| {
                let start = Arc::clone(&start);
                thread::spawn(move || {
                    start.wait();
                    (0..BLOCKS)
                        .map(|block| {
                            let size = 16 + (id * 37 + block * 11 + round) % 2048;
                            let layout = Layout::from_size_align(size, 8).unwrap();
                            let slice = ALLOC.allocate(layout).expect("alloc");
                            let p = slice.as_ptr().cast::<u8>();
                            // SAFETY: the block is written within its size.
                            unsafe { fill(p, size, id as u8) };
                            (p as usize, size, id as u8)
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let mut blocks = Vec::new();
        for maker in makers {
            blocks.extend(maker.join().expect("maker thread"));
        }

        let freers: Vec<_> = blocks
            .chunks(BLOCKS)
            .map(<[_]>::to_vec)
            .map(|chunk| {
                thread::spawn(move || {
                    for (p, size, tag) in chunk {
                        let p = NonNull::new(p as *mut u8).unwrap();
                        let layout = Layout::from_size_align(size, 8).unwrap();
                        // SAFETY: each block is still live and freed once.
                        unsafe {
                            assert!(holds(p.as_ptr(), size, tag), "block was overwritten");
                            ALLOC.deallocate(p, layout);
                        }
                    }
                })
            })
            .collect();
        for freer in freers {
            freer.join().expect("freer thread");
        }
    }
}

#[test]
fn a_donated_region_is_served_alongside_the_page_allocator() {
    const REGION: usize = 64 << 20;
    let (region_ptr, _) = embedder::os_alloc(REGION, 64 << 10).expect("region");
    // SAFETY: the mapping is fresh, zeroed, and never used by anything else.
    assert!(unsafe { ALLOC.add_region(region_ptr, REGION, true) });

    let in_region = |p: NonNull<u8>| {
        let start = region_ptr.as_ptr() as usize;
        (start..start + REGION).contains(&(p.as_ptr() as usize))
    };
    let layout = Layout::from_size_align(1 << 20, 8).unwrap();
    // SAFETY: each block is used within its size and freed once.
    unsafe {
        let mut blocks = Vec::new();
        while !blocks.iter().copied().any(in_region) {
            assert!(blocks.len() < 512, "the donated region was never used");
            let slice = ALLOC.allocate(layout).expect("alloc");
            let p: NonNull<u8> = slice.cast();
            fill(p.as_ptr(), 1 << 20, blocks.len() as u8);
            blocks.push(p);
        }
        for (index, p) in blocks.into_iter().enumerate() {
            assert!(holds(p.as_ptr(), 1 << 20, index as u8));
            ALLOC.deallocate(p, layout);
        }
    }
}

#[test]
fn a_region_too_small_for_an_arena_is_refused() {
    const REGION: usize = 1 << 20;
    let (region_ptr, _) = embedder::os_alloc(REGION, 64 << 10).expect("region");
    // SAFETY: the mapping is fresh and exclusively owned.
    assert!(!unsafe { ALLOC.add_region(region_ptr, REGION, true) });
    embedder::os_free(region_ptr, REGION);
}

#[test]
fn overaligned_os_alloc_and_stats_capture_round_trip() {
    let layout = Layout::from_size_align(512 << 10, 256 << 10).unwrap();
    for _ in 0..8 {
        let block = ALLOC.allocate_zeroed(layout).expect("overaligned OS alloc");
        assert_eq!((block.as_ptr().cast::<u8>() as usize) % (256 << 10), 0);
        unsafe { ALLOC.deallocate(block.cast(), layout) };
    }
    ALLOC.collect(true);
    let snap = Stats::capture::<HostPal>();
    assert!(snap.peak_committed_bytes >= snap.committed_bytes);
    assert!(snap.peak_reserved_bytes >= snap.reserved_bytes);
}
