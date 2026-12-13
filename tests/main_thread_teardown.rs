//! The process's main thread releases its allocator state and keeps
//! allocating. Built without the test harness, so `main` runs on the main
//! thread, the one that owns the allocator's statically allocated heap.

use std::thread;

use rimalloc::raw::{
    mi_free, mi_heap_destroy, mi_heap_malloc, mi_heap_new, mi_malloc, mi_process_init, mi_realloc,
    mi_thread_done, mi_thread_init, mi_usable_size,
};

/// Allocates `size` bytes filled with `tag`.
fn tagged(size: usize, tag: u8) -> *mut u8 {
    // SAFETY: the block is written within its requested size.
    unsafe {
        let p = mi_malloc(size).cast::<u8>();
        assert!(!p.is_null(), "allocation of {size} bytes failed");
        assert!(mi_usable_size(p.cast()) >= size);
        p.write_bytes(tag, size);
        p
    }
}

/// Checks that a block from `tagged` is intact, then frees it.
fn release(p: *mut u8, size: usize, tag: u8) {
    // SAFETY: `p` is a live block of `size` bytes, freed once.
    unsafe {
        let intact = core::slice::from_raw_parts(p, size)
            .iter()
            .all(|byte| *byte == tag);
        assert!(intact, "block of {size} bytes was overwritten");
        mi_free(p.cast());
    }
}

const SIZES: [usize; 6] = [1, 24, 512, 8 << 10, 200 << 10, 3 << 20];

fn main() {
    // SAFETY: every call is on the main thread; blocks are used within their
    // size and freed once.
    unsafe { mi_process_init() };

    // A block from before the first teardown stays valid across all of them.
    let kept = tagged(4096, 0x11);

    for round in 0..4u8 {
        // SAFETY: the main thread holds no heap handle across this call.
        unsafe { mi_thread_done() };
        // Releasing a thread that is already released does nothing.
        unsafe { mi_thread_done() };
        if round % 2 == 1 {
            // Explicit initialization is as good as the lazy kind.
            unsafe { mi_thread_init() };
        }

        let blocks = SIZES.map(|size| (tagged(size, round), size));
        // SAFETY: the block is live; growing it keeps the first 24 bytes.
        let grown = unsafe { mi_realloc(tagged(24, 0x77).cast(), 64 << 10) }.cast::<u8>();
        assert!(!grown.is_null());
        release(grown, 24, 0x77);

        // Other threads run against the re-initialized main thread, and free
        // blocks it made.
        let workers: Vec<_> = blocks
            .map(|(p, size)| (p as usize, size))
            .into_iter()
            .map(|(p, size)| {
                thread::spawn(move || {
                    let own = SIZES.map(|size| (tagged(size, 0xee), size));
                    release(p as *mut u8, size, round);
                    for (p, size) in own {
                        release(p, size, 0xee);
                    }
                })
            })
            .collect();
        let local = SIZES.map(|size| (tagged(size, 0x55), size));
        for worker in workers {
            worker.join().expect("worker thread");
        }
        for (p, size) in local {
            release(p, size, 0x55);
        }

        // A heap of its own works on the re-initialized thread too.
        // SAFETY: the heap is destroyed once, with its block.
        unsafe {
            let heap = mi_heap_new();
            assert!(!heap.is_null());
            let p = mi_heap_malloc(heap, 100).cast::<u8>();
            assert!(!p.is_null());
            p.write_bytes(1, 100);
            mi_heap_destroy(heap);
        }
    }

    release(kept, 4096, 0x11);
    println!("ok: the main thread was released and re-initialized 4 times");
}
