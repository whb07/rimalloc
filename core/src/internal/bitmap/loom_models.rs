//! loom models of the real bitmap code: claims are exclusive, and the
//! chunkmap never hides a set bit.
//!
//! These run the bitmap's own functions on loom atomics (`--cfg loom`, see
//! `scripts/check-concurrency-models.sh`). The chunkmap is a hint over which
//! chunks may hold set bits; a set bit it hides would never be found again
//! (free slices lost, an abandoned page never reclaimed). Its protocol: a
//! setter sets the chunk bit, then the chunkmap bit; the empty check reads the
//! chunk, clears the chunkmap bit with a read-modify-write, reads the chunk
//! again and sets the chunkmap bit back if anything reappeared; every path
//! that clears bits for a moment and restores them marks the chunk non-empty.
//!
//! Every actor runs on a spawned thread: with work on the main thread, loom
//! 0.7.2 explored only one schedule of some of these shapes. Each model
//! checks that it explored more than one. The three `broken_*` models run
//! copies of the protocol with one part removed and must fail, which shows
//! the models can see those bugs.

use core::ops::ControlFlow;
use std::sync::Arc as StdArc;
use std::sync::atomic::{AtomicUsize as StdAtomicUsize, Ordering as StdOrdering};

use loom::sync::Arc;
use loom::sync::atomic::{AtomicUsize, Ordering};
use loom::thread;

use super::{BinnedBitmapRef, BitChunk, BitmapRef, ChunkBin, DrainAction};

/// One chunk with its chunkmap, bins and counters, as loom values.
struct Map {
    chunkmap: BitChunk,
    chunks: [BitChunk; 1],
    bins: [BitChunk; ChunkBin::COUNT],
    max_accessed: AtomicUsize,
    bit_count: AtomicUsize,
}

impl Map {
    /// A chunk whose first two words are `words`, with its chunkmap bit `cm`.
    fn new(words: [usize; 2], cm: bool) -> Arc<Self> {
        let chunk = BitChunk::default();
        chunk.bfields[0].store(words[0], Ordering::Relaxed);
        chunk.bfields[1].store(words[1], Ordering::Relaxed);
        let chunkmap = BitChunk::default();
        chunkmap.bfields[0].store(usize::from(cm), Ordering::Relaxed);
        Arc::new(Self {
            chunkmap,
            chunks: [chunk],
            bins: core::array::from_fn(|_| BitChunk::default()),
            max_accessed: AtomicUsize::new(0),
            bit_count: AtomicUsize::new(0),
        })
    }

    fn base(&self) -> BitmapRef<'_> {
        BitmapRef {
            chunkmap: &self.chunkmap,
            chunks: &self.chunks,
        }
    }

    fn binned(&self) -> BinnedBitmapRef<'_> {
        BinnedBitmapRef {
            base: self.base(),
            chunk_max_accessed: &self.max_accessed,
            bit_count: &self.bit_count,
            chunkmap_bins: &self.bins,
        }
    }

    fn word(&self, i: usize) -> usize {
        self.chunks[0].bfields[i].load(Ordering::SeqCst)
    }

    /// Once every actor has finished: a chunk with a set bit is in the chunkmap.
    fn assert_no_hidden_bit(&self) {
        let nonempty = self.chunks[0]
            .bfields
            .iter()
            .any(|f| f.load(Ordering::SeqCst) != 0);
        let marked = self.chunkmap.bfields[0].load(Ordering::SeqCst) & 1 != 0;
        assert!(
            !nonempty || marked,
            "a set bit is hidden behind a clear chunkmap bit"
        );
    }
}

/// Run `actors` on spawned threads in every schedule loom explores, then
/// `check`.
fn model(init: fn() -> Arc<Map>, actors: &'static [fn(&Map)], check: fn(&Map)) {
    let runs = StdArc::new(StdAtomicUsize::new(0));
    let counter = StdArc::clone(&runs);
    loom::model(move || {
        counter.fetch_add(1, StdOrdering::Relaxed);
        let map = init();
        let handles: Vec<_> = actors
            .iter()
            .map(|&actor| {
                let map = Arc::clone(&map);
                thread::spawn(move || actor(&map))
            })
            .collect();
        for handle in handles {
            handle.join().expect("actor");
        }
        check(&map);
    });
    let runs = runs.load(StdOrdering::Relaxed);
    eprintln!("{runs} schedules explored");
    assert!(
        runs > 1,
        "loom explored a single schedule; the model checks nothing"
    );
}

fn empty_check(map: &Map) {
    let _ = map.base().try_mark_chunk_empty(0);
}

fn free_bit5(map: &Map) {
    assert!(map.base().set_bit(5));
}

/// A free races the empty check (the chunkmap bit is still set from a claim).
#[test]
fn free_vs_empty_check() {
    model(
        || Map::new([0, 0], true),
        &[free_bit5, empty_check],
        Map::assert_no_hidden_bit,
    );
}

/// One free against two empty checks.
#[test]
fn free_vs_two_empty_checks() {
    model(
        || Map::new([0, 0], true),
        &[free_bit5, empty_check, empty_check],
        Map::assert_no_hidden_bit,
    );
}

/// A claim across two words clears the first, finds the second taken and rolls
/// back, while another thread checks the transiently empty chunk.
#[test]
fn rollback_vs_empty_check() {
    model(
        || Map::new([1 << 63, 0], true),
        &[
            |map| assert!(!map.binned().try_clear_in_chunk(63, 2)),
            empty_check,
        ],
        |map| {
            assert_eq!(map.word(0), 1 << 63, "the rollback restored the first word");
            map.assert_no_hidden_bit();
        },
    );
}

/// A claim empties the chunk and a free refills it, against an empty check.
#[test]
fn claim_and_free_vs_empty_check() {
    model(
        || Map::new([1 << 5, 0], true),
        &[
            |map| {
                assert!(map.binned().try_clear_in_chunk(5, 1));
                assert!(map.binned().set_range(5, 1));
            },
            empty_check,
        ],
        Map::assert_no_hidden_bit,
    );
}

/// Two claims race for one bit: exactly one wins.
#[test]
fn claims_are_exclusive() {
    fn claim(map: &Map) {
        if map.binned().try_clear_in_chunk(5, 1) {
            map.chunkmap.bfields[1].fetch_add(1, Ordering::SeqCst);
        }
    }
    model(
        || Map::new([1 << 5, 0], true),
        &[claim, claim],
        |map| {
            assert_eq!(
                map.chunkmap.bfields[1].load(Ordering::SeqCst),
                1,
                "a bit claimed twice or never"
            );
        },
    );
}

/// The empty check without its re-check: a free between the first read and
/// the chunkmap clear is hidden.
fn empty_check_without_recheck(map: &Map) {
    let chunk = &map.chunks[0];
    if chunk.all_clear_relaxed() {
        map.chunkmap.clear_bit(0);
    }
}

/// The empty check with a relaxed chunkmap clear: it no longer synchronizes
/// with the setter, so its re-check may read the chunk before the free.
fn empty_check_relaxed_clear(map: &Map) {
    let chunk = &map.chunks[0];
    if !chunk.all_clear_relaxed() {
        return;
    }
    map.chunkmap.bfields[0].fetch_and(!1, Ordering::Relaxed);
    if !chunk.all_clear_relaxed() {
        map.chunkmap.set_bit(0);
    }
}

#[test]
#[should_panic(expected = "hidden")]
fn broken_empty_check_without_recheck() {
    model(
        || Map::new([0, 0], true),
        &[free_bit5, empty_check_without_recheck],
        Map::assert_no_hidden_bit,
    );
}

#[test]
#[should_panic(expected = "hidden")]
fn broken_empty_check_relaxed_clear() {
    model(
        || Map::new([0, 0], true),
        &[free_bit5, empty_check_relaxed_clear],
        Map::assert_no_hidden_bit,
    );
}

/// A rollback that does not mark the chunk non-empty again.
#[test]
#[should_panic(expected = "hidden")]
fn broken_rollback_without_remark() {
    model(
        || Map::new([1 << 63, 0], true),
        &[
            |map| {
                let chunk = &map.chunks[0];
                let _ = chunk.try_clear_range(63, 2);
            },
            empty_check,
        ],
        Map::assert_no_hidden_bit,
    );
}

/// `drain_aligned_ranges` consumes every aligned run and runs `try_mark_chunk_empty`
/// while a concurrent free sets a new bit in the chunk.
#[test]
fn drain_aligned_all_consumed_vs_free() {
    model(
        || Map::new([0b11, 0], true),
        &[
            |map| {
                let _ = map
                    .base()
                    .drain_aligned_ranges(2, |_, _| ControlFlow::Continue(DrainAction::Consumed));
            },
            free_bit5,
        ],
        |map| {
            assert_ne!(map.word(0) & (1 << 5), 0, "concurrently freed bit 5 lost");
            map.assert_no_hidden_bit();
        },
    );
}

/// `drain_aligned_ranges` consumes one aligned run and retains a contended run
/// (`DrainAction::Retain`) while a concurrent free sets another bit.
#[test]
fn drain_aligned_retained_run_vs_free() {
    model(
        || Map::new([0b11_0011, 0], true),
        &[
            |map| {
                let _ = map.base().drain_aligned_ranges(2, |idx, _| {
                    if idx == 0 {
                        ControlFlow::Continue(DrainAction::Consumed)
                    } else {
                        ControlFlow::Continue(DrainAction::Retain)
                    }
                });
            },
            |map| {
                assert!(map.base().set_bit(8));
            },
        ],
        |map| {
            assert_eq!(
                map.word(0),
                0b1_0011_0000,
                "consumed [0..2) must clear while retained [4..6) and freed bit 8 stay set"
            );
            map.assert_no_hidden_bit();
        },
    );
}

/// `drain_aligned_ranges` breaks early (`ControlFlow::Break`) and restores
/// unvisited + partial bits while a concurrent empty check inspects the chunk.
#[test]
fn drain_aligned_break_restore_vs_empty_check() {
    model(
        || Map::new([0b11_0111, 0], true),
        &[
            |map| {
                let flow = map
                    .base()
                    .drain_aligned_ranges(2, |_, _| ControlFlow::Break(()));
                assert!(flow.is_break());
            },
            empty_check,
        ],
        |map| {
            assert_eq!(
                map.word(0),
                0b11_0100,
                "visited [0..2) clears while partial bit 2 and unvisited [4..6) restore"
            );
            map.assert_no_hidden_bit();
        },
    );
}
