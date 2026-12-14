use core::alloc::Layout;
use std::sync::{Arc, Barrier};
use std::thread;

use rimalloc::{Heap, Rimalloc};

#[test]
fn concurrent_thread_allocation_and_teardown() {
    const THREADS: usize = 8;
    const ROUNDS: usize = 16;
    for round in 0..ROUNDS {
        let start = Arc::new(Barrier::new(THREADS));
        let workers: Vec<_> = (0..THREADS)
            .map(|id| {
                let start = Arc::clone(&start);
                thread::spawn(move || {
                    start.wait();
                    for cycle in 0..32 {
                        let size = 64 + (id + round + cycle) % 64;
                        let layout = Layout::from_size_align(size, 8).unwrap();
                        let slice = Rimalloc.allocate(layout).expect("alloc");
                        let ptr = slice.as_ptr().cast::<u8>();
                        // SAFETY: `ptr` is uniquely owned for `size` bytes.
                        unsafe {
                            ptr.write_bytes(0xa5, size);
                            assert_eq!(*ptr.add(size - 1), 0xa5);
                            Rimalloc.deallocate(slice.cast(), layout);
                        }
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
    }
}

#[test]
fn concurrent_private_heaps_create_allocate_and_bulk_destroy() {
    const THREADS: usize = 8;
    let start = Arc::new(Barrier::new(THREADS));
    let workers: Vec<_> = (0..THREADS)
        .map(|tid| {
            let start = Arc::clone(&start);
            thread::spawn(move || {
                start.wait();
                for iter in 0..32 {
                    let heap = Heap::new().expect("heap");
                    let layout = Layout::from_size_align(64 + ((tid + iter) % 256), 16).unwrap();
                    let block = heap.allocate(layout).expect("heap alloc");
                    assert!(heap.owns(block.as_ptr().cast::<u8>()));
                    // SAFETY: valid writable allocation of `layout`.
                    unsafe {
                        block.as_ptr().cast::<u8>().write_bytes(0x5a, layout.size());
                    }
                    if iter % 3 == 0 {
                        // Abandon transfers live blocks to the main heap; free afterward.
                        heap.abandon();
                        // SAFETY: surviving allocation from an abandoned heap.
                        unsafe { Rimalloc.deallocate(block.cast(), layout) };
                    } else {
                        // Drop bulk-frees all allocations belonging to `heap`.
                        drop(heap);
                    }
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
}
