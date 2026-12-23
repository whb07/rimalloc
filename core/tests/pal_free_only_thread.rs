//! One thread allocates and others only free. The pages the frees go to must
//! be reused, though no other thread ever allocates.

#![cfg(all(unix, not(miri)))]

use core::ptr::NonNull;

use rimalloc_core::Allocator;

#[path = "support/pal_embedder.rs"]
mod embedder;

static ALLOC: Allocator<embedder::PosixPal> = Allocator::new();

/// Whether memory stays bounded while other threads free every block through
/// `free`. Runs as the test `name` in a process of its own: the allocator
/// notes once per process that another thread uses it.
fn check_reuse(name: &str, free: unsafe fn(NonNull<u8>)) {
    const CHILD: &str = "RIMALLOC_FREE_ONLY_THREAD_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .env(CHILD, "1")
            .args(["--exact", name, "--nocapture"])
            .status()
            .expect("spawn child");
        assert!(status.success(), "{name} child failed: {status}");
        return;
    }
    let mut after_warmup = 0;
    for round in 0..12 {
        let blocks: Vec<usize> = (0..20_000)
            .map(|_| {
                ALLOC
                    .alloc_raw(512)
                    .expect("host memory")
                    .as_ptr()
                    .expose_provenance()
            })
            .collect();
        std::thread::spawn(move || {
            for block in blocks {
                let block = NonNull::new(core::ptr::with_exposed_provenance_mut(block)).unwrap();
                // SAFETY: the block is live and freed once.
                unsafe { free(block) };
            }
        })
        .join()
        .unwrap();
        if round == 2 {
            after_warmup = ALLOC.stats().committed_bytes;
        }
    }
    let end = ALLOC.stats().committed_bytes;
    assert!(
        end <= after_warmup * 3 / 2,
        "committed memory grew from {after_warmup} to {end} bytes"
    );
}

#[test]
fn memory_freed_by_a_thread_that_never_allocates_is_reused() {
    check_reuse(
        "memory_freed_by_a_thread_that_never_allocates_is_reused",
        // SAFETY: as `check_reuse` promises.
        |block| unsafe { ALLOC.free_raw(Some(block)) },
    );
}

/// `try_free_atomic` publishes blocks to their page by a path of its own. Debug
/// and padding builds always refuse, and then this is the test above.
#[test]
fn memory_freed_atomically_by_a_thread_that_never_allocates_is_reused() {
    check_reuse(
        "memory_freed_atomically_by_a_thread_that_never_allocates_is_reused",
        // SAFETY: as `check_reuse` promises; a refused block is still live.
        |block| unsafe {
            if !ALLOC.try_free_atomic(block) {
                ALLOC.free_raw(Some(block));
            }
        },
    );
}
