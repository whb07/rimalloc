//! Verifies that a thread reading allocator state (`Stats::capture`) before
//! another thread runs `Allocator::init()` does not collide with the
//! initializer's thread heap.

#![cfg(all(unix, not(miri)))]

use core::alloc::Layout;
use core::ptr::NonNull;
use std::sync::mpsc;
use std::thread;

use rimalloc_core::parts::{ContextTls, ManualExit, SpinLock, ThreadContext, ThreadContextSource};
use rimalloc_core::{Allocator, Pal, Stats};

#[path = "support/pal_embedder.rs"]
mod embedder;

struct HostCtx;

// SAFETY: each thread gets its own zeroed `ThreadContext` and tears it down on exit.
unsafe impl ThreadContextSource for HostCtx {
    fn current() -> NonNull<ThreadContext> {
        embedder::thread_context(|| unsafe { ALLOC.thread_exit() })
    }
}

struct HostPal;

// SAFETY: composes shipped parts over POSIX `mmap` and pthread destructors.
unsafe impl Pal for HostPal {
    type Tls = ContextTls<HostCtx>;
    type Memory = embedder::PosixMemory;
    type Lock = SpinLock<ManualExit<HostCtx, embedder::StdYield>>;
    type Threads = ManualExit<HostCtx, embedder::StdYield>;
    type Services = embedder::PosixServices;
}

static ALLOC: Allocator<HostPal> = Allocator::new();

#[test]
fn the_first_thread_to_touch_allocator_does_not_share_thread_heap_with_initializer() {
    let (go, wait) = mpsc::channel::<()>();
    let (report, reported) = mpsc::channel::<(usize, u64)>();

    let looker = thread::spawn(move || {
        let _ = Stats::capture::<HostPal>();
        report.send((0, 0)).expect("report");
        wait.recv().expect("go");
        let layout = Layout::from_size_align(64, 8).unwrap();
        let slice = ALLOC.allocate(layout).expect("looker alloc");
        let p = slice.as_ptr().cast::<u8>();
        // SAFETY: the block is written within its size and freed once.
        unsafe {
            p.write_bytes(0x11, 64);
            let active = Stats::capture::<HostPal>().active_threads;
            report.send((p as usize, active)).expect("report");
            assert!(
                core::slice::from_raw_parts(p, 64)
                    .iter()
                    .all(|&b| b == 0x11)
            );
            ALLOC.deallocate(slice.cast(), layout);
        }
    });
    reported.recv().expect("looker");

    let (init_done, init_wait) = mpsc::channel::<()>();
    let (init_tx, init_rx) = mpsc::channel::<usize>();
    let initializer = thread::spawn(move || {
        ALLOC.init();
        let layout = Layout::from_size_align(64, 8).unwrap();
        let slice = ALLOC.allocate(layout).expect("initializer alloc");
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
            ALLOC.deallocate(slice.cast(), layout);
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
    assert_eq!(
        active_threads, 2,
        "expected the looker and the initializer to each hold a thread heap"
    );
}
