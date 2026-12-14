//! The no-OS backend with a page allocator, hosted on a POSIX system
//! (PAL_SPEC.md gate G10). Build with `--cfg mi_pal="hooks"`.

#![cfg(mi_pal = "hooks")]

use core::alloc::Layout;
use core::ptr::NonNull;
use std::sync::{Arc, Barrier};
use std::thread;

use rimalloc::{Rimalloc, Stats, hooks};

#[path = "support/hooks_embedder.rs"]
mod embedder;

struct Host;

// SAFETY: the embedder gives each thread its own zeroed context for the
// thread's life, calls `thread_exit` from the context's destructor, and
// returns exclusively owned, zeroed pages.
unsafe impl hooks::Platform for Host {
    fn thread_context() -> NonNull<hooks::ThreadContext> {
        embedder::thread_context()
    }

    unsafe fn os_alloc(size: usize, align: usize) -> Option<hooks::OsAllocation> {
        embedder::os_alloc(size, align)
    }

    unsafe fn os_free(ptr: NonNull<u8>, size: usize) {
        embedder::os_free(ptr, size);
    }

    fn relax() {
        thread::yield_now();
    }

    fn diagnostic(msg: &[u8]) {
        embedder::diagnostic(msg);
    }

    fn abort() -> ! {
        embedder::abort()
    }
}

rimalloc::set_platform!(Host);

/// A block whose bytes identify its owner, so a block handed out twice shows.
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
            let slice = Rimalloc.allocate(layout).expect("allocate");
            let p = slice.as_ptr().cast::<u8>();
            assert!(Rimalloc.usable_size(slice.cast()) >= size);
            assert!(Rimalloc.owns(p));
            fill(p, size, index as u8);
            let grown_layout = Layout::from_size_align(size * 2, 8).unwrap();
            let grown = Rimalloc
                .grow(slice.cast(), layout, grown_layout)
                .expect("grow");
            let gp = grown.as_ptr().cast::<u8>();
            assert!(holds(gp, size, index as u8));
            Rimalloc.deallocate(grown.cast(), grown_layout);
        }

        let zlayout = Layout::from_size_align(4096, 8).unwrap();
        let zeroed = Rimalloc.allocate_zeroed(zlayout).expect("allocate_zeroed");
        assert!(holds(zeroed.as_ptr().cast::<u8>(), 4096, 0));
        Rimalloc.deallocate(zeroed.cast(), zlayout);

        // Neither is in the page map; both return `false`/0, not faults.
        assert!(!Rimalloc.owns(core::ptr::null()));
        let stack = 0_u64;
        assert!(!Rimalloc.owns((&raw const stack).cast()));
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
                            let slice = Rimalloc.allocate(layout).expect("alloc");
                            let p = slice.as_ptr().cast::<u8>();
                            // SAFETY: the block is written within its size.
                            unsafe { fill(p, size, id as u8) };
                            (p as usize, size, id as u8)
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        // Every maker has exited, and released its heap through
        // `thread_exit`, before another thread frees its blocks.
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
                            Rimalloc.deallocate(p, layout);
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
    let region = embedder::os_alloc(REGION, 64 << 10).expect("region");
    // SAFETY: the mapping is fresh, zeroed, and never used by anything else.
    assert!(unsafe { hooks::add_region(region.ptr, REGION, true) });

    // The allocator fills the arenas it has, the donated one among them,
    // before it asks the page allocator for another.
    let in_region = |p: NonNull<u8>| {
        let start = region.ptr.as_ptr() as usize;
        (start..start + REGION).contains(&(p.as_ptr() as usize))
    };
    let layout = Layout::from_size_align(1 << 20, 8).unwrap();
    // SAFETY: each block is used within its size and freed once.
    unsafe {
        let mut blocks = Vec::new();
        while !blocks.iter().copied().any(in_region) {
            assert!(blocks.len() < 512, "the donated region was never used");
            let slice = Rimalloc.allocate(layout).expect("alloc");
            let p: NonNull<u8> = slice.cast();
            fill(p.as_ptr(), 1 << 20, blocks.len() as u8);
            blocks.push(p);
        }
        for (index, p) in blocks.into_iter().enumerate() {
            assert!(holds(p.as_ptr(), 1 << 20, index as u8));
            Rimalloc.deallocate(p, layout);
        }
    }
}

#[test]
fn a_region_too_small_for_an_arena_is_refused() {
    const REGION: usize = 1 << 20;
    let region = embedder::os_alloc(REGION, 64 << 10).expect("region");
    // SAFETY: the mapping is fresh and exclusively owned.
    assert!(!unsafe { hooks::add_region(region.ptr, REGION, true) });
    embedder::os_free(region.ptr, REGION);
}

#[test]
fn overaligned_os_alloc_and_stats_capture_round_trip_on_hooks() {
    let layout = Layout::from_size_align(512 << 10, 256 << 10).unwrap();
    for _ in 0..8 {
        let block = Rimalloc
            .allocate_zeroed(layout)
            .expect("overaligned OS alloc");
        assert_eq!((block.as_ptr().cast::<u8>() as usize) % (256 << 10), 0);
        unsafe { Rimalloc.deallocate(block.cast(), layout) };
    }
    Rimalloc.collect(true);
    let snap = Stats::capture();
    assert!(snap.peak_committed_bytes >= snap.committed_bytes);
    assert!(snap.peak_reserved_bytes >= snap.reserved_bytes);
}
