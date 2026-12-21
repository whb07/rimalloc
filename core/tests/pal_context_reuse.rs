//! Reusing a static [`ThreadContext`] across sequential threads after the
//! initializing thread calls `Allocator::thread_exit()`.

#![cfg(all(unix, not(miri)))]

use core::alloc::Layout;
use core::ptr::NonNull;
use std::thread;

use rimalloc_core::parts::{ContextTls, ManualExit, SpinLock, ThreadContext, ThreadContextSource};
use rimalloc_core::{Allocator, Pal};

#[path = "support/pal_embedder.rs"]
mod embedder;

static CONTEXT: ThreadContext = ThreadContext::new();

struct SharedCtx;

// SAFETY: only one thread at a time runs in this test, and each calls
// `ALLOC.thread_exit()` before exiting.
unsafe impl ThreadContextSource for SharedCtx {
    fn current() -> NonNull<ThreadContext> {
        NonNull::from(&CONTEXT)
    }
}

struct ReusePal;

// SAFETY: upholds all `Pal` obligations for sequential reuse of `CONTEXT`.
unsafe impl Pal for ReusePal {
    type Tls = ContextTls<SharedCtx>;
    type Memory = embedder::PosixMemory;
    type Lock = SpinLock<ManualExit<SharedCtx, embedder::StdYield>>;
    type Threads = ManualExit<SharedCtx, embedder::StdYield>;
    type Services = embedder::PosixServices;
}

static ALLOC: Allocator<ReusePal> = Allocator::new();

const SIZES: [usize; 5] = [8, 300, 6 << 10, 150 << 10, 2 << 20];

#[test]
fn the_initializing_thread_exits_and_its_context_is_reused() {
    let mut left: Vec<(usize, usize, u8)> = Vec::new();
    for round in 0..6u8 {
        left = thread::spawn(move || {
            if round == 0 {
                ALLOC.init();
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
                    ALLOC.deallocate(p, layout);
                }
            }
            let made = SIZES.map(|size| {
                let layout = Layout::from_size_align(size, 8).unwrap();
                let slice = ALLOC.allocate(layout).expect("allocate");
                let p = slice.as_ptr().cast::<u8>();
                // SAFETY: the block is written within its size.
                unsafe { p.write_bytes(round, size) };
                (p as usize, size, round)
            });
            // SAFETY: this thread makes no allocator call after this, and the
            // next thread takes the context only once this one has exited.
            unsafe { ALLOC.thread_exit() };
            made.to_vec()
        })
        .join()
        .expect("thread on the shared context");
    }
    assert_eq!(left.len(), SIZES.len());
}
