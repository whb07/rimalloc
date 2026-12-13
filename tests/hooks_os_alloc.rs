//! The no-OS backend with a page allocator, hosted on a POSIX system
//! (PAL_SPEC.md gate G10). Build with `--cfg mi_pal="hooks"`.

#![cfg(mi_pal = "hooks")]

use core::ptr::NonNull;
use std::sync::{Arc, Barrier};
use std::thread;

use rimalloc::hooks;
use rimalloc::raw::{
    mi_free, mi_is_in_heap_region, mi_malloc, mi_realloc, mi_usable_size, mi_zalloc,
};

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
            let p = mi_malloc(size).cast::<u8>();
            assert!(!p.is_null(), "malloc({size})");
            assert!(mi_usable_size(p.cast()) >= size);
            assert!(mi_is_in_heap_region(p.cast()));
            fill(p, size, index as u8);
            let grown = mi_realloc(p.cast(), size * 2).cast::<u8>();
            assert!(!grown.is_null(), "realloc({size})");
            assert!(holds(grown, size, index as u8));
            mi_free(grown.cast());
        }

        let zeroed = mi_zalloc(4096).cast::<u8>();
        assert!(holds(zeroed, 4096, 0));
        mi_free(zeroed.cast());

        // Neither is in the page map; both are no-ops or `false`, not faults.
        mi_free(core::ptr::null_mut());
        assert!(!mi_is_in_heap_region(core::ptr::null()));
        let stack = 0_u64;
        assert!(!mi_is_in_heap_region((&raw const stack).cast()));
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
                            // SAFETY: the block is written within its size.
                            let p = unsafe { mi_malloc(size) }.cast::<u8>();
                            assert!(!p.is_null());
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
                        let p = p as *mut u8;
                        // SAFETY: each block is still live and freed once.
                        unsafe {
                            assert!(holds(p, size, tag), "block was overwritten");
                            mi_free(p.cast());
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
    let in_region = |p: *mut u8| {
        let start = region.ptr.as_ptr() as usize;
        (start..start + REGION).contains(&(p as usize))
    };
    // SAFETY: each block is used within its size and freed once.
    unsafe {
        let mut blocks = Vec::new();
        while !blocks.iter().copied().any(in_region) {
            assert!(blocks.len() < 512, "the donated region was never used");
            let p = mi_malloc(1 << 20).cast::<u8>();
            assert!(!p.is_null());
            fill(p, 1 << 20, blocks.len() as u8);
            blocks.push(p);
        }
        for (index, p) in blocks.into_iter().enumerate() {
            assert!(holds(p, 1 << 20, index as u8));
            mi_free(p.cast());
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
