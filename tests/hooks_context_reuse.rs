//! The no-OS backend when a thread context is reused: the thread that
//! initializes the allocator exits, and later threads run on its context, so
//! the allocator sees its thread id again. Build with `--cfg rimalloc_pal="hooks"`.
//!
//! One test in its own binary, so that its first thread is the one that
//! initializes the allocator.

#![cfg(rimalloc_pal = "hooks")]

use core::alloc::Layout;
use core::ptr::NonNull;
use std::thread;

use rimalloc::{Rimalloc, hooks};

#[path = "support/hooks_embedder.rs"]
mod embedder;

/// The context every thread of this test runs on, one after the other.
static CONTEXT: hooks::ThreadContext = hooks::ThreadContext::new();

struct Host;

// SAFETY: the test runs one thread at a time and calls `thread_exit` before
// the next thread takes the context over; pages are exclusively owned.
unsafe impl hooks::Platform for Host {
    fn thread_context() -> NonNull<hooks::ThreadContext> {
        NonNull::from(&CONTEXT)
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

const SIZES: [usize; 5] = [8, 300, 6 << 10, 150 << 10, 2 << 20];

#[test]
fn the_initializing_thread_exits_and_its_context_is_reused() {
    // Blocks one thread leaves for the next to check and free.
    let mut left: Vec<(usize, usize, u8)> = Vec::new();
    for round in 0..6u8 {
        left = thread::spawn(move || {
            if round == 0 {
                hooks::init();
            }
            for (p, size, tag) in left {
                let p = NonNull::new(p as *mut u8).unwrap();
                let layout = Layout::from_size_align(size, 8).unwrap();
                // SAFETY: the block is live, `size` bytes, and freed once.
                unsafe {
                    let intact = core::slice::from_raw_parts(p.as_ptr(), size)
                        .iter()
                        .all(|byte| *byte == tag);
                    assert!(intact, "block from round {tag} was overwritten");
                    Rimalloc.deallocate(p, layout);
                }
            }
            let made = SIZES.map(|size| {
                let layout = Layout::from_size_align(size, 8).unwrap();
                let slice = Rimalloc.allocate(layout).expect("allocate");
                let p = slice.as_ptr().cast::<u8>();
                // SAFETY: the block is written within its size.
                unsafe { p.write_bytes(round, size) };
                (p as usize, size, round)
            });
            // SAFETY: this thread makes no allocator call after this, and the
            // next thread takes the context only once this one has exited.
            unsafe { hooks::thread_exit() };
            made.to_vec()
        })
        .join()
        .expect("thread on the shared context");
    }
    // The last thread has exited; the test's own thread has no context to
    // free its blocks with, and the process ends here.
    assert_eq!(left.len(), SIZES.len());
}
