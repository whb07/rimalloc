//! The no-OS backend when the thread that first touches the main heap is not
//! the thread that initializes the allocator: the two must not end up on the
//! same thread heap. Build with `--cfg mi_pal="hooks"`.
//!
//! One test in its own binary, so that its threads are the first to reach the
//! allocator.

#![cfg(mi_pal = "hooks")]

use core::ptr::NonNull;
use std::sync::mpsc;
use std::thread;

use rimalloc::hooks;
use rimalloc::raw::{mi_free, mi_heap_main, mi_malloc, mi_theap_get_default};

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
fn the_first_thread_to_see_the_main_heap_does_not_share_it() {
    let (go, wait) = mpsc::channel::<()>();
    let (report, reported) = mpsc::channel::<usize>();

    // This thread looks at the main heap before anything is initialized, and
    // allocates only later.
    let looker = thread::spawn(move || {
        // SAFETY: the heap handle is only looked at.
        assert!(!unsafe { mi_heap_main() }.is_null());
        report.send(0).expect("report");
        wait.recv().expect("go");
        // SAFETY: the block is written within its size and freed once.
        unsafe {
            let p = mi_malloc(16).cast::<u8>();
            assert!(!p.is_null());
            p.write_bytes(1, 16);
            report
                .send(mi_theap_get_default() as usize)
                .expect("report");
            mi_free(p.cast());
        }
    });
    reported.recv().expect("looker");

    // Another thread initializes the allocator and allocates.
    let (initializer_heap, block) = thread::spawn(|| {
        hooks::init();
        // SAFETY: the block is written within its size; the test frees it.
        unsafe {
            let p = mi_malloc(16).cast::<u8>();
            assert!(!p.is_null());
            p.write_bytes(2, 16);
            (mi_theap_get_default() as usize, p as usize)
        }
    })
    .join()
    .expect("initializer");

    go.send(()).expect("go");
    let looker_heap = reported.recv().expect("looker");
    looker.join().expect("looker");

    assert_ne!(initializer_heap, 0);
    assert_ne!(
        looker_heap, initializer_heap,
        "two threads were given the same thread heap"
    );
    // SAFETY: the initializer's block is live and freed once.
    unsafe { mi_free(block as *mut u8 as *mut _) };
}
