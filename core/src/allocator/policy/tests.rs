use crate::allocator::page::{MEDIUM_MAX_OBJ_SIZE, SMALL_MAX_OBJ_SIZE};
use crate::allocator::scalar::{
    BlockSize, FullPagePolicy, PageCapacity, PageReclaimLimit, ReservedBlockCount, UsedBlockCount,
};

use super::{CompatPolicy, MIN_EXTEND};

const OPTION_VALUES: [i64; 13] = [
    i64::MIN,
    -2,
    -1,
    0,
    1,
    2,
    4,
    32,
    33,
    1000,
    10_000,
    1_000_000,
    i64::MAX,
];

fn block_size(value: usize) -> BlockSize {
    unsafe { BlockSize::new_unchecked(value) }
}

fn capacity(used: u16, cap: u16, reserved: u16) -> PageCapacity {
    PageCapacity::new(
        UsedBlockCount::new(used),
        cap,
        ReservedBlockCount::new(reserved),
    )
    .expect("ordered page counts")
}

#[test]
fn page_extension_respects_bounds_and_remaining_capacity() {
    // Already at reserved capacity => no extension.
    assert_eq!(
        CompatPolicy::page_extend_count(
            block_size(64),
            capacity(0, 64, 64),
            ReservedBlockCount::new(64)
        ),
        None
    );

    // Sub-page block sizes extend up to one 4 KiB chunk (at least MIN_EXTEND), capped by remaining.
    let expected_cases = [
        (1, 0, 5000, 4096u16),
        (64, 0, 1000, 64),
        (1024, 0, 100, 4usize.max(MIN_EXTEND) as u16),
        (2048, 0, 100, 2usize.max(MIN_EXTEND) as u16),
        (4096, 0, 100, MIN_EXTEND as u16),
        (SMALL_MAX_OBJ_SIZE, 0, 100, MIN_EXTEND as u16),
        (MEDIUM_MAX_OBJ_SIZE, 0, 100, MIN_EXTEND as u16),
        (64, 98, 100, 2),
        (64, u16::MAX - 3, u16::MAX, 3),
    ];
    for (bsize, cap, reserved, expected) in expected_cases {
        let actual = CompatPolicy::page_extend_count(
            block_size(bsize),
            capacity(0, cap, reserved),
            ReservedBlockCount::new(reserved),
        )
        .expect("nonzero extension")
        .get();
        assert_eq!(
            actual, expected,
            "bsize={bsize} cap={cap} reserved={reserved}"
        );
    }
}

/// Upstream `page_extend_free` (`page.c`), written out independently of
/// `CompatPolicy` so the exhaustive test below compares against the source
/// formula rather than against itself.
const fn upstream_extend_count(bsize: usize, capacity: u16, reserved: u16) -> u16 {
    const MAX_EXTEND_SIZE: usize = 4 * 1024;
    let mut extend = (reserved - capacity) as usize;
    let mut max_extend = if bsize >= MAX_EXTEND_SIZE {
        MIN_EXTEND
    } else {
        MAX_EXTEND_SIZE / bsize
    };
    if max_extend < MIN_EXTEND {
        max_extend = MIN_EXTEND;
    }
    if extend > max_extend {
        extend = max_extend;
    }
    extend as u16
}

#[test]
fn page_extension_matches_upstream_formula_exhaustively() {
    let block_sizes = [
        1,
        MIN_EXTEND,
        8,
        16,
        64,
        1024,
        4095,
        4096,
        4097,
        SMALL_MAX_OBJ_SIZE,
        SMALL_MAX_OBJ_SIZE + 1,
        MEDIUM_MAX_OBJ_SIZE,
    ];
    // The formula observes capacity and reserved only through their
    // difference: try every difference, each at the lowest, middle, and highest
    // capacity it allows, so subtraction boundaries are covered too.
    for remaining in 0..=u16::MAX {
        let max_capacity = u16::MAX - remaining;
        for cap in [0, max_capacity / 2, max_capacity] {
            let reserved = cap + remaining;
            for bsize in block_sizes {
                let actual = CompatPolicy::page_extend_count(
                    block_size(bsize),
                    capacity(0, cap, reserved),
                    ReservedBlockCount::new(reserved),
                )
                .map_or(0, super::PageExtendCount::get);
                assert_eq!(
                    actual,
                    upstream_extend_count(bsize, cap, reserved),
                    "bsize={bsize} cap={cap} reserved={reserved}"
                );
            }
        }
    }
}

#[test]
fn option_interpretation_preserves_clamps_and_signed_sentinels() {
    for raw in OPTION_VALUES {
        assert_eq!(
            CompatPolicy::generic_collect_limit_from_raw(raw).get(),
            raw.clamp(1, 1_000_000) as u64
        );
        assert_eq!(
            CompatPolicy::page_candidate_limit_from_raw(raw),
            if raw > 0 { raw as usize } else { 0 }
        );
        assert_eq!(
            PageReclaimLimit::from_raw(raw),
            if raw < 0 {
                PageReclaimLimit::Unlimited
            } else {
                PageReclaimLimit::Bounded(raw as usize)
            }
        );
        assert_eq!(
            crate::allocator::scalar::PageReclaimOnFree::from_raw(raw).is_enabled(),
            raw >= 0
        );
        assert_eq!(
            crate::allocator::scalar::PageReclaimOnFree::from_raw(raw).is_cross_thread_allowed(),
            raw == 1
        );
        let actual = CompatPolicy::thread_heap_policy_from_raw(raw);
        let expected_policy = if raw < 0 {
            FullPagePolicy::KeepAll
        } else {
            FullPagePolicy::AbandonAfter(raw.min(32) as u8)
        };
        assert_eq!(actual.full_page_policy(), expected_policy);
        assert_eq!(actual.allow_page_abandon(), raw >= 0);
        assert_eq!(actual.page_full_retain().policy(), expected_policy);
    }
}

#[test]
fn thread_pool_retain_adjustment_matches_integer_division() {
    for (raw, expected) in [
        (-1, FullPagePolicy::KeepAll),
        (0, FullPagePolicy::AbandonAfter(0)),
        (1, FullPagePolicy::AbandonAfter(0)),
        (2, FullPagePolicy::AbandonAfter(0)),
        (3, FullPagePolicy::AbandonAfter(0)),
        (4, FullPagePolicy::AbandonAfter(1)),
        (32, FullPagePolicy::AbandonAfter(8)),
    ] {
        let policy = CompatPolicy::thread_heap_policy_from_raw(raw);
        assert_eq!(
            policy.page_full_retain().for_thread_pool().policy(),
            expected
        );
    }
}

#[test]
fn thread_heap_policy_derives_abandon_from_full_page_policy() {
    let policy = CompatPolicy::thread_heap_policy_from_raw(33);
    assert!(policy.allow_page_abandon());
    assert_eq!(policy.full_page_policy(), FullPagePolicy::AbandonAfter(32));

    let policy = CompatPolicy::thread_heap_policy_from_raw(-1);
    assert!(!policy.allow_page_abandon());
    assert_eq!(policy.full_page_policy(), FullPagePolicy::KeepAll);
}

#[test]
fn retirement_uses_small_and_medium_cycle_counts() {
    assert_eq!(CompatPolicy::retire_expire(block_size(1)).get(), 16);
    assert_eq!(
        CompatPolicy::retire_expire(block_size(SMALL_MAX_OBJ_SIZE)).get(),
        16
    );
    assert_eq!(
        CompatPolicy::retire_expire(block_size(SMALL_MAX_OBJ_SIZE + 1)).get(),
        4
    );
    assert_eq!(
        CompatPolicy::retire_expire(block_size(MEDIUM_MAX_OBJ_SIZE)).get(),
        4
    );
}

#[test]
fn remote_collection_switches_at_the_compatibility_boundary() {
    assert_eq!(
        CompatPolicy::remote_collect_mode(block_size(crate::allocator::config::SMALL_SIZE_MAX)),
        super::RemoteCollectMode::PartialKeepPublishedHead
    );
    assert_eq!(
        CompatPolicy::remote_collect_mode(block_size(crate::allocator::config::SMALL_SIZE_MAX + 1)),
        super::RemoteCollectMode::FullDetach
    );
}

#[cfg(feature = "bench-diagnostics")]
#[test]
fn option_dependent_policy_calls_preserve_fast_read_counts() {
    let _guard = crate::allocator::bench_diagnostics::test_support::lock();
    crate::allocator::init::prepare::<crate::test_pal::TestPal>();
    crate::allocator::bench_diagnostics::reset_counters();
    let _ = crate::allocator::options::page_candidate_limit();
    let _ = crate::allocator::options::reclaim_on_free_mode();
    let _ = crate::allocator::options::reclaim_limit(super::ReclaimContext::SameThreadHeap);
    let _ = crate::allocator::options::reclaim_limit(super::ReclaimContext::CrossThreadHeap);
    assert_eq!(
        crate::allocator::bench_diagnostics::option_read_counts_for_tests(),
        (4, 1, 1, 1, 1)
    );
}
