//! One thread allocates and others only free. The pages the frees go to must
//! be reused, though no other thread ever allocates.

#![cfg(all(unix, not(miri)))]

use core::ptr::NonNull;

use rimalloc_core::Allocator;

#[path = "support/pal_embedder.rs"]
mod embedder;

static ALLOC: Allocator<embedder::PosixPal> = Allocator::new();

#[test]
fn memory_freed_by_a_thread_that_never_allocates_is_reused() {
    let mut after_warmup = 0;
    for round in 0..40 {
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
                let block = NonNull::new(core::ptr::with_exposed_provenance_mut(block));
                // SAFETY: the block is live and freed once.
                unsafe { ALLOC.free_raw(block) };
            }
        })
        .join()
        .unwrap();
        if round == 9 {
            after_warmup = ALLOC.stats().committed_bytes;
        }
    }
    let end = ALLOC.stats().committed_bytes;
    assert!(
        end <= after_warmup * 3 / 2,
        "committed memory grew from {after_warmup} to {end} bytes"
    );
}
