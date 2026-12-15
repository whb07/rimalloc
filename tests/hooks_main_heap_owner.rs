//! The no-OS backend when the thread that first touches allocator state is not
//! the thread that initializes the allocator: the two must not end up sharing
//! the same thread heap or colliding on allocations. Build with
//! `--cfg rimalloc_pal="hooks"`.

#![cfg(rimalloc_pal = "hooks")]

use core::alloc::Layout;
use core::ptr::NonNull;
use std::sync::mpsc;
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

#[test]
fn the_first_thread_to_touch_allocator_does_not_share_thread_heap_with_initializer() {
    let (go, wait) = mpsc::channel::<()>();
    let (report, reported) = mpsc::channel::<(usize, u64)>();

    // This thread reads allocator state before `hooks::init`, which lazily
    // sets up the main subprocess on it, then allocates after another thread
    // has run `hooks::init`.
    let looker = thread::spawn(move || {
        let _ = Stats::capture();
        report.send((0, 0)).expect("report");
        wait.recv().expect("go");
        let layout = Layout::from_size_align(64, 8).unwrap();
        let slice = Rimalloc.allocate(layout).expect("looker alloc");
        let p = slice.as_ptr().cast::<u8>();
        // SAFETY: the block is written within its size and freed once.
        unsafe {
            p.write_bytes(0x11, 64);
            let active = Stats::capture().active_threads;
            report.send((p as usize, active)).expect("report");
            assert!(
                core::slice::from_raw_parts(p, 64)
                    .iter()
                    .all(|&b| b == 0x11)
            );
            Rimalloc.deallocate(slice.cast(), layout);
        }
    });
    reported.recv().expect("looker");

    // Another thread initializes the allocator and allocates while `looker` waits.
    let (init_done, init_wait) = mpsc::channel::<()>();
    let (init_tx, init_rx) = mpsc::channel::<usize>();
    let initializer = thread::spawn(move || {
        hooks::init();
        let layout = Layout::from_size_align(64, 8).unwrap();
        let slice = Rimalloc.allocate(layout).expect("initializer alloc");
        let p = slice.as_ptr().cast::<u8>();
        // SAFETY: the block is written within its size; held live until `init_wait`.
        unsafe { p.write_bytes(0x22, 64) };
        init_tx.send(p as usize).expect("send");
        init_wait.recv().expect("release");
        unsafe {
            assert!(
                core::slice::from_raw_parts(p, 64)
                    .iter()
                    .all(|&b| b == 0x22)
            );
            Rimalloc.deallocate(slice.cast(), layout);
        }
    });
    let init_ptr = init_rx.recv().expect("init_ptr");

    go.send(()).expect("go");
    let (looker_ptr, active_threads) = reported.recv().expect("looker");
    looker.join().expect("looker");
    init_done.send(()).expect("release");
    initializer.join().expect("initializer");

    assert_ne!(init_ptr, 0);
    assert_ne!(looker_ptr, 0);
    assert_ne!(
        looker_ptr, init_ptr,
        "two threads received overlapping live allocations"
    );
    // Process initialization counts the initializing thread and thread
    // initialization counts every other one, so both are counted only if
    // `looker` got a thread heap of its own while the initializer was alive.
    assert_eq!(
        active_threads, 2,
        "expected the looker and the initializer to each hold a thread heap"
    );
}
