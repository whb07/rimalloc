//! The no-OS backend in fixed-region mode: no page allocator, memory donated
//! once, and a page map based above zero (PAL_SPEC.md gate G10). Build with
//! `--cfg mi_pal="hooks"`.
//!
//! Everything runs in one test because the mode is process-wide: the region
//! must be donated before the first allocation.

#![cfg(mi_pal = "hooks")]

use core::ptr::NonNull;
use std::thread;

use rimalloc::hooks::{self, Platform as _};
use rimalloc::raw::{mi_free, mi_is_in_heap_region, mi_malloc, mi_usable_size};

#[path = "support/hooks_embedder.rs"]
mod embedder;

const REGION: usize = 64 << 20;

struct Board;

// SAFETY: the embedder gives each thread its own zeroed context for the
// thread's life and calls `thread_exit` from the context's destructor. There
// is no page allocator; the one donated region is inside the address span.
unsafe impl hooks::Platform for Board {
    fn thread_context() -> NonNull<hooks::ThreadContext> {
        embedder::thread_context()
    }

    /// Far above anything the host maps by default, so a page map based at
    /// zero could not reach it within the 1 GiB span below.
    const ADDRESS_BASE: usize = 0x1000_0000_0000;
    const VIRTUAL_ADDRESS_BITS: usize = 30;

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

rimalloc::set_platform!(Board);

/// Maps `len` bytes somewhere in the board's address span.
fn map_region(len: usize) -> NonNull<u8> {
    for slot in 0..8 {
        let hint = Board::ADDRESS_BASE + slot * (128 << 20);
        // SAFETY: an anonymous private mapping at a hinted address. Without
        // `MAP_FIXED` the kernel never replaces an existing mapping.
        let p = unsafe {
            libc::mmap(
                core::ptr::with_exposed_provenance_mut(hint),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED, "mmap failed");
        if p as usize == hint {
            return NonNull::new(p.cast()).expect("mapping");
        }
        // SAFETY: the mapping just made, elsewhere than asked.
        unsafe { libc::munmap(p, len) };
    }
    panic!("the host would not map memory in the board's address span");
}

fn in_region(region: NonNull<u8>, p: *const u8, len: usize) -> bool {
    in_range(region, REGION, p, len)
}

fn in_range(start: NonNull<u8>, size: usize, p: *const u8, len: usize) -> bool {
    let start = start.as_ptr() as usize;
    (p as usize) >= start && (p as usize) + len <= start + size
}

/// Allocates `BLOCK`-byte blocks until the allocator has no more.
fn fill_heap() -> Vec<*mut u8> {
    let mut blocks = Vec::new();
    loop {
        // SAFETY: the caller frees each block once.
        let p = unsafe { mi_malloc(BLOCK) }.cast::<u8>();
        if p.is_null() {
            return blocks;
        }
        blocks.push(p);
        assert!(blocks.len() <= 1024, "more memory than was donated");
    }
}

const BLOCK: usize = 1 << 20;

#[test]
fn a_donated_region_is_the_whole_heap() {
    let region = map_region(REGION);

    // A range outside the address span is refused and leaves nothing behind.
    let outside = embedder::os_alloc(REGION, 64 << 10).expect("outside region");
    // SAFETY: the mapping is fresh and exclusively owned.
    assert!(!unsafe { hooks::add_region(outside.ptr, REGION, true) });
    embedder::os_free(outside.ptr, REGION);

    // SAFETY: the region is fresh, zeroed, inside the span, and never used by
    // anything else. This donation precedes every allocation.
    assert!(unsafe { hooks::add_region(region, REGION, true) });
    hooks::init();

    // SAFETY: each block is used within its size and freed once.
    unsafe {
        // Null and foreign pointers are outside the based page map.
        mi_free(core::ptr::null_mut());
        assert!(!mi_is_in_heap_region(core::ptr::null()));
        let stack = 0_u64;
        assert!(!mi_is_in_heap_region((&raw const stack).cast()));

        for size in [1, 64, 4096, 1 << 20, 8 << 20] {
            let p = mi_malloc(size).cast::<u8>();
            assert!(!p.is_null(), "malloc({size})");
            assert!(in_region(region, p, size), "malloc({size}) left the region");
            assert!(mi_is_in_heap_region(p.cast()));
            assert!(mi_usable_size(p.cast()) >= size);
            p.write_bytes(0xA5, size);
            mi_free(p.cast());
        }
    }

    // Other threads allocate from the same region and return it on exit.
    let workers: Vec<_> = (0..4_u8)
        .map(|id| {
            thread::spawn(move || {
                let region = NonNull::new(region_addr() as *mut u8).expect("region");
                for round in 0..64 {
                    let size = 32 + (usize::from(id) * 131 + round * 17) % 4096;
                    // SAFETY: the block is used within its size and freed once.
                    unsafe {
                        let p = mi_malloc(size).cast::<u8>();
                        assert!(!p.is_null());
                        assert!(in_region(region, p, size));
                        p.write_bytes(id, size);
                        mi_free(p.cast());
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

    // The region is all there is: allocation fails cleanly when it is full.
    // Arenas come in units of 32 MiB, so of the 64 MiB the allocator manages
    // the 32 MiB that fit after the page map covering the region is carved
    // from its front; the arena's own bookkeeping and the first thread's heap
    // come out of that.
    let blocks = fill_heap();
    assert!(blocks.iter().all(|p| in_region(region, *p, BLOCK)));
    let usable = blocks.len() * BLOCK;
    println!(
        "fixed region: {} MiB donated, {} MiB allocatable as 1 MiB blocks",
        REGION >> 20,
        usable >> 20
    );
    assert!(
        usable >= 24 << 20,
        "only {usable} bytes of the region are usable"
    );

    // A second donation, sized to hold a whole arena after its share of the
    // page map, extends the heap.
    const SECOND: usize = (32 << 20) + (1 << 20);
    let second = map_region(SECOND);
    // SAFETY: the region is fresh, zeroed, inside the span and unused.
    assert!(unsafe { hooks::add_region(second, SECOND, true) });
    let more = fill_heap();
    assert!(more.iter().all(|p| in_range(second, SECOND, *p, BLOCK)));
    assert!(
        more.len() * BLOCK >= 24 << 20,
        "only {} more blocks after the second donation",
        more.len()
    );

    // Freed memory is available again.
    // SAFETY: each block is freed once.
    unsafe {
        for p in blocks.into_iter().chain(more) {
            mi_free(p.cast());
        }
        let again = mi_malloc(BLOCK);
        assert!(!again.is_null(), "freed memory was not reusable");
        mi_free(again);
    }
}

static REGION_ADDR: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The region's address, published after the workers are spawned.
fn region_addr() -> usize {
    loop {
        let addr = REGION_ADDR.load(std::sync::atomic::Ordering::Acquire);
        if addr != 0 {
            return addr;
        }
        thread::yield_now();
    }
}
