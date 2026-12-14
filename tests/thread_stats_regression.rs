use core::alloc::Layout;
use std::sync::{Arc, Barrier};
use std::thread;

use rimalloc::{Rimalloc, Stats};

fn prewarm_allocator_state() {
    for size in [1usize, 32, 64, 128, 1024, 4096, 64 * 1024, 1024 * 1024] {
        let layout = Layout::from_size_align(size, 8).unwrap();
        let slice = Rimalloc.allocate(layout).expect("warmup alloc");
        // SAFETY: live allocation matching `layout`.
        unsafe { Rimalloc.deallocate(slice.cast(), layout) };
    }

    let worker = thread::spawn(|| {
        let layout = Layout::from_size_align(128, 8).unwrap();
        let slice = Rimalloc.allocate(layout).expect("worker warmup");
        // SAFETY: live allocation matching `layout`.
        unsafe { Rimalloc.deallocate(slice.cast(), layout) };
    });
    worker.join().unwrap();
}

#[test]
fn joined_worker_threads_return_current_thread_stats_to_main() {
    prewarm_allocator_state();

    let before = Stats::capture();

    const THREADS: usize = 64;
    let barrier = Arc::new(Barrier::new(THREADS));
    let mut workers = Vec::with_capacity(THREADS);

    for i in 0..THREADS {
        let barrier = Arc::clone(&barrier);
        workers.push(thread::spawn(move || {
            let layout = Layout::from_size_align(32 + (i % 17), 8).unwrap();
            let slice = Rimalloc.allocate(layout).expect("worker alloc");
            barrier.wait();
            // SAFETY: live allocation matching `layout`.
            unsafe { Rimalloc.deallocate(slice.cast(), layout) };
        }));
    }

    for worker in workers {
        worker.join().unwrap();
    }

    let stats = Stats::capture();
    assert_eq!(stats.active_threads, before.active_threads);
}
