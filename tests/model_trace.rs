//! Records a run of the allocator for replay through the Lean model.
//!
//! Exists only in builds with `RUSTFLAGS='--cfg rimalloc_model_trace'`.
//! `scripts/check-model-trace.sh` builds it that way, runs it, and replays the
//! trace it writes with `lake exe replay` (`formal/Rimalloc/Trace.lean`).
//!
//! It allocates only blocks of at least 896 bytes, so pages have few blocks and
//! the model instance stays small, and only through `Rimalloc` (heap destroy
//! is not traced). All scenarios run in one test, in order, because the trace
//! records the whole process.
#![cfg(rimalloc_model_trace)]

use core::alloc::Layout;
use core::ptr::NonNull;
use std::sync::mpsc;
use std::thread;

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use rimalloc::Rimalloc;

/// The first size is a small size class (at most `SMALL_SIZE_MAX` = 1 KiB with
/// debug padding), which the direct cache publishes.
const SIZES: [usize; 6] = [896, 1500, 2048, 4096, 8192, 24_000];

#[derive(Clone, Copy)]
struct Block {
    addr: usize,
    layout: Layout,
}

impl Block {
    fn alloc(layout: Layout) -> Self {
        let ptr = Rimalloc.allocate(layout).expect("allocate").cast::<u8>();
        Self {
            addr: ptr.as_ptr() as usize,
            layout,
        }
    }

    fn free(self) {
        let ptr = NonNull::new(self.addr as *mut u8).expect("non-null");
        // SAFETY: `ptr` came from `Rimalloc.allocate` with `layout` and is freed once.
        unsafe { Rimalloc.deallocate(ptr, self.layout) };
    }
}

fn layout(size: usize) -> Layout {
    Layout::from_size_align(size, 8).expect("layout")
}

/// Allocate, free and resize at random on one thread.
fn local_churn(seed: u64, steps: usize) {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut live: Vec<Block> = Vec::new();
    for _ in 0..steps {
        match rng.gen_range(0..10) {
            0..=4 => live.push(Block::alloc(layout(SIZES[rng.gen_range(0..SIZES.len())]))),
            5..=7 if !live.is_empty() => {
                live.swap_remove(rng.gen_range(0..live.len())).free();
            }
            8 if !live.is_empty() => {
                let i = rng.gen_range(0..live.len());
                let old = live[i];
                let new = layout(SIZES[rng.gen_range(0..SIZES.len())]);
                let ptr = NonNull::new(old.addr as *mut u8).expect("non-null");
                // SAFETY: `ptr` is live with `old.layout`; the result replaces it.
                let moved = unsafe {
                    if new.size() >= old.layout.size() {
                        Rimalloc.grow(ptr, old.layout, new)
                    } else {
                        Rimalloc.shrink(ptr, old.layout, new)
                    }
                }
                .expect("resize");
                live[i] = Block {
                    addr: moved.cast::<u8>().as_ptr() as usize,
                    layout: new,
                };
            }
            _ => Rimalloc.collect(rng.gen_bool(0.5)),
        }
    }
    for block in live {
        block.free();
    }
}

/// One thread allocates, another frees: remote frees and their collection.
fn remote_frees(rounds: usize) {
    let (to_consumer, from_producer) = mpsc::channel::<Vec<Block>>();
    let consumer = thread::spawn(move || {
        for batch in from_producer {
            for block in batch {
                block.free();
            }
        }
    });
    let mut kept = Vec::new();
    for round in 0..rounds {
        let batch: Vec<Block> = (0..40)
            .map(|i| Block::alloc(layout(SIZES[(round + i) % 3])))
            .collect();
        kept.push(Block::alloc(layout(SIZES[round % 3])));
        to_consumer.send(batch).expect("send");
    }
    drop(to_consumer);
    consumer.join().expect("consumer");
    // Allocating again collects the remote frees.
    local_churn(7, 200);
    for block in kept {
        block.free();
    }
}

/// A thread exits with live blocks, abandoning its pages; others free the
/// blocks (taking the pages through a push) and allocate the same sizes
/// (reclaiming them from the arena).
fn abandoned_pages() {
    let blocks = thread::spawn(|| {
        (0..300)
            .map(|i| Block::alloc(layout(SIZES[i % 4])))
            .collect::<Vec<_>>()
    })
    .join()
    .expect("owner");
    let (first, rest) = blocks.split_at(blocks.len() / 2);
    let first = first.to_vec();
    let rest = rest.to_vec();
    thread::spawn(move || {
        for block in first {
            block.free();
        }
        local_churn(11, 200);
    })
    .join()
    .expect("freer");
    thread::spawn(move || {
        let mine: Vec<Block> = (0..200)
            .map(|i| Block::alloc(layout(SIZES[i % 4])))
            .collect();
        for block in rest {
            block.free();
        }
        for block in mine {
            block.free();
        }
    })
    .join()
    .expect("reclaimer");
}

/// Over-aligned allocations, which point into their blocks.
fn aligned() {
    let blocks: Vec<Block> = (0..60)
        .map(|i| {
            let size = SIZES[i % 3];
            Block::alloc(Layout::from_size_align(size, 4096).expect("layout"))
        })
        .collect();
    for block in blocks {
        block.free();
    }
}

#[test]
fn record_model_trace() {
    // The trace is written even if a scenario panics, so that a deliberately
    // broken build (`rimalloc_model_trace_mutant`) still leaves a trace to replay.
    let outcome = std::panic::catch_unwind(|| {
        local_churn(1, 3000);
        remote_frees(20);
        abandoned_pages();
        aligned();
        local_churn(3, 1000);
    });

    let mut out = String::new();
    let events = rimalloc::__model_trace::write(&mut out).expect("write the trace");
    let path = std::env::var("RIMALLOC_MODEL_TRACE_OUT")
        .unwrap_or_else(|_| format!("{}/model-trace.txt", env!("CARGO_TARGET_TMPDIR")));
    std::fs::write(&path, out).expect("save the trace");
    eprintln!("recorded {events} events in {path}");
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
    assert!(events > 0, "the run recorded no model events");
}
