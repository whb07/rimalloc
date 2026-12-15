//! Benchmark-only hotspot counters, fixture helpers, and FFI shims.

use core::fmt;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::allocator::options::OptionId;

mod ffi;
mod fixture;
#[cfg(test)]
mod tests;

#[cfg(feature = "bench")]
pub use ffi::{
    mi_bench_page_batch_fixture_destroy, mi_bench_page_batch_fixture_new,
    mi_bench_page_batch_fixture_prepare, mi_bench_page_batch_fixture_run,
};
#[cfg(test)]
pub(crate) use ffi::mi_bench_diagnostics_reset;

macro_rules! counters {
    ($($variant:ident => $name:literal,)*) => {
        #[repr(usize)]
        #[derive(Clone, Copy)]
        enum Counter {
            $($variant,)*
        }

        const COUNTER_NAMES: [&str; COUNTER_COUNT] = [$($name,)*];
        const COUNTER_COUNT: usize = [$($name,)*].len();
    };
}

counters! {
    PageFreeCollectCalls => "page_free_collect_calls",
    PageFreeCollectForce => "page_free_collect_force",
    PageFreeCollectNoForce => "page_free_collect_no_force",
    PageFreeCollectLocalEmpty => "page_free_collect_local_empty",
    PageFreeCollectMovedToFree => "page_free_collect_moved_to_free",
    PageFreeCollectForceSplice => "page_free_collect_force_splice",
    PageFreeCollectNoopLocalBlocked => "page_free_collect_noop_local_blocked",
    PageFreeCollectPartlyCalls => "page_free_collect_partly_calls",
    PageFreeCollectPartlyNullHead => "page_free_collect_partly_null_head",
    PageFreeCollectPartlyDetached => "page_free_collect_partly_detached",
    PageFreeCollectPartlyFinalCollect => "page_free_collect_partly_final_collect",
    FreeListExtendCalls => "free_list_extend_calls",
    FreeListExtendBlocks => "free_list_extend_blocks",
    AbandonedReclaimAttempts => "abandoned_reclaim_attempts",
    AbandonedReclaimSuccess => "abandoned_reclaim_success",
    AbandonedReclaimFailThreadUninit => "abandoned_reclaim_fail_thread_uninit",
    AbandonedReclaimFailNoTheap => "abandoned_reclaim_fail_no_theap",
    AbandonedReclaimFailReclaimDisabled => "abandoned_reclaim_fail_reclaim_disabled",
    AbandonedReclaimFailQueueLimit => "abandoned_reclaim_fail_queue_limit",
    ReabandonAttempts => "reabandon_attempts",
    ReabandonSuccess => "reabandon_success",
    ReabandonFailMostlyUsed => "reabandon_fail_mostly_used",
    ReabandonFailNonArena => "reabandon_fail_non_arena",
    ReabandonFailAlreadyMapped => "reabandon_fail_already_mapped",
    PageQueueSearches => "page_queue_searches",
    PageQueueCandidatesScanned => "page_queue_candidates_scanned",
    PageQueueSuccess => "page_queue_success",
    PageQueueFailedExtend => "page_queue_failed_extend",
    BitmapFindClearAttempts => "bitmap_find_clear_attempts",
    BitmapFindClearSuccess => "bitmap_find_clear_success",
    BitmapFindClearFail => "bitmap_find_clear_fail",
    OptionReadsTotal => "option_reads_total",
    OptionReadsPageReclaimOnFree => "option_reads_page_reclaim_on_free",
    OptionReadsPageMaxReclaim => "option_reads_page_max_reclaim",
    OptionReadsPageCrossThreadMaxReclaim => "option_reads_page_cross_thread_max_reclaim",
    OptionReadsPageMaxCandidates => "option_reads_page_max_candidates",
    RemoteFreeCasRetries => "remote_free_cas_retries",
    PageFreeCollectLocalForce => "page_free_collect_local_force",
    PageFreeCollectLocalNoForce => "page_free_collect_local_no_force",
    PageFreeCollectAbandonedForce => "page_free_collect_abandoned_force",
    PageFreeCollectAbandonedNoForce => "page_free_collect_abandoned_no_force",
    RemoteListsDetached => "remote_lists_detached",
    RemoteListBlocksScanned => "remote_list_blocks_scanned",
    RemoteListLen1 => "remote_list_len_1",
    RemoteListLen2To4 => "remote_list_len_2_to_4",
    RemoteListLen5To8 => "remote_list_len_5_to_8",
    RemoteListLen9To16 => "remote_list_len_9_to_16",
    RemoteListLen17To32 => "remote_list_len_17_to_32",
    RemoteListLen33To64 => "remote_list_len_33_to_64",
    RemoteListLen65Plus => "remote_list_len_65_plus",
    RemoteValidationTooLong => "remote_validation_too_long",
    RemoteValidationExceedsUsed => "remote_validation_exceeds_used",
    RemoteValidationDifferentPage => "remote_validation_different_page",
    RemoteValidationInvalidLink => "remote_validation_invalid_link",
    LocalTailScanCalls => "local_tail_scan_calls",
    LocalTailBlocksScanned => "local_tail_blocks_scanned",
    OwnershipReleaseCasAttempts => "ownership_release_cas_attempts",
    OwnershipReleaseCasRetries => "ownership_release_cas_retries",
    OwnershipReleaseNestedCollections => "ownership_release_nested_collections",
    ReabandonFailArenaReject => "reabandon_fail_arena_reject",
    PageQueueFreshAllocations => "page_queue_fresh_allocations",
    PageQueueRetries => "page_queue_retries",
    PageQueueSelectedFirst => "page_queue_selected_first",
    PageQueueSelected2To4 => "page_queue_selected_2_to_4",
    PageQueueSelected5To8 => "page_queue_selected_5_to_8",
    PageQueueSelected9Plus => "page_queue_selected_9_plus",
}

static COUNTERS: [AtomicU64; COUNTER_COUNT] = [const { AtomicU64::new(0) }; COUNTER_COUNT];

#[inline(always)]
fn inc(counter: Counter, amount: u64) {
    #[cfg(test)]
    if !test_support::enabled() {
        return;
    }
    COUNTERS[counter as usize].fetch_add(amount, Ordering::Relaxed);
}

fn reset_counters() {
    for counter in &COUNTERS {
        counter.store(0, Ordering::Relaxed);
    }
}

fn page_occupancy() -> (usize, usize) {
    crate::allocator::init::mi_thread_init();
    let stats = crate::allocator::stats::subproc_stats_snapshot();
    let mut used_bytes = 0usize;
    let mut capacity_bytes = 0usize;
    for bin in 0..crate::types::MI_BIN_HUGE {
        let block_size = crate::allocator::stats::stats_get_bin_size(bin);
        let page_size = if block_size <= crate::allocator::page::MI_SMALL_MAX_OBJ_SIZE {
            crate::types::MI_SMALL_PAGE_SIZE
        } else if block_size <= crate::allocator::page::MI_MEDIUM_MAX_OBJ_SIZE {
            crate::types::MI_MEDIUM_PAGE_SIZE
        } else if block_size <= crate::allocator::page::MI_LARGE_MAX_OBJ_SIZE {
            crate::types::MI_LARGE_PAGE_SIZE
        } else {
            0
        };
        let blocks = stats.malloc_bins[bin].current.max(0) as usize;
        let pages = stats.page_bins[bin].current.max(0) as usize;
        used_bytes = used_bytes.saturating_add(blocks.saturating_mul(block_size));
        capacity_bytes = capacity_bytes.saturating_add(pages.saturating_mul(page_size));
    }
    (used_bytes.min(capacity_bytes), capacity_bytes)
}

fn write_diagnostics_json(out: &mut impl fmt::Write) {
    let _ = out.write_char('{');
    for (idx, name) in COUNTER_NAMES.iter().enumerate() {
        if idx != 0 {
            let _ = out.write_char(',');
        }
        let value = COUNTERS[idx].load(Ordering::Relaxed);
        let _ = write!(out, "\"{name}\":{value}");
    }
    let _ = out.write_char('}');
}

#[inline(always)]
fn page_free_collect_call(force: bool, local_owner: bool) {
    inc(Counter::PageFreeCollectCalls, 1);
    inc(
        if force {
            Counter::PageFreeCollectForce
        } else {
            Counter::PageFreeCollectNoForce
        },
        1,
    );
    inc(
        match (local_owner, force) {
            (true, true) => Counter::PageFreeCollectLocalForce,
            (true, false) => Counter::PageFreeCollectLocalNoForce,
            (false, true) => Counter::PageFreeCollectAbandonedForce,
            (false, false) => Counter::PageFreeCollectAbandonedNoForce,
        },
        1,
    );
}

#[inline(always)]
pub(crate) fn page_free_collect_local_call(force: bool) {
    page_free_collect_call(force, true);
}

#[inline(always)]
pub(crate) fn page_free_collect_abandoned_call(force: bool) {
    page_free_collect_call(force, false);
}

#[inline(always)]
pub(crate) fn page_free_collect_local_empty() {
    inc(Counter::PageFreeCollectLocalEmpty, 1);
}

#[inline(always)]
pub(crate) fn page_free_collect_moved_to_free(force_splice: bool) {
    inc(Counter::PageFreeCollectMovedToFree, 1);
    if force_splice {
        inc(Counter::PageFreeCollectForceSplice, 1);
    }
}

#[inline(always)]
pub(crate) fn page_free_collect_noop_local_blocked() {
    inc(Counter::PageFreeCollectNoopLocalBlocked, 1);
}

#[inline(always)]
pub(crate) fn page_free_collect_partly_call(head_is_null: bool) {
    inc(Counter::PageFreeCollectPartlyCalls, 1);
    if head_is_null {
        inc(Counter::PageFreeCollectPartlyNullHead, 1);
    }
}

#[inline(always)]
pub(crate) fn page_free_collect_partly_detached() {
    inc(Counter::PageFreeCollectPartlyDetached, 1);
}

#[inline(always)]
pub(crate) fn page_free_collect_partly_final_collect() {
    inc(Counter::PageFreeCollectPartlyFinalCollect, 1);
}

#[inline(always)]
pub(crate) fn free_list_extend(blocks: usize) {
    inc(Counter::FreeListExtendCalls, 1);
    inc(Counter::FreeListExtendBlocks, blocks as u64);
}

#[inline(always)]
pub(crate) fn abandoned_reclaim_attempt() {
    inc(Counter::AbandonedReclaimAttempts, 1);
}

#[inline(always)]
pub(crate) fn abandoned_reclaim_success() {
    inc(Counter::AbandonedReclaimSuccess, 1);
}

#[inline(always)]
pub(crate) fn abandoned_reclaim_fail_thread_uninit() {
    inc(Counter::AbandonedReclaimFailThreadUninit, 1);
}

#[inline(always)]
pub(crate) fn abandoned_reclaim_fail_no_theap() {
    inc(Counter::AbandonedReclaimFailNoTheap, 1);
}

#[inline(always)]
pub(crate) fn abandoned_reclaim_fail_reclaim_disabled() {
    inc(Counter::AbandonedReclaimFailReclaimDisabled, 1);
}

#[inline(always)]
pub(crate) fn abandoned_reclaim_fail_queue_limit() {
    inc(Counter::AbandonedReclaimFailQueueLimit, 1);
}

#[inline(always)]
pub(crate) fn reabandon_attempt() {
    inc(Counter::ReabandonAttempts, 1);
}

#[inline(always)]
pub(crate) fn reabandon_success() {
    inc(Counter::ReabandonSuccess, 1);
}

#[inline(always)]
pub(crate) fn reabandon_fail_mostly_used() {
    inc(Counter::ReabandonFailMostlyUsed, 1);
}

#[inline(always)]
pub(crate) fn reabandon_fail_non_arena() {
    inc(Counter::ReabandonFailNonArena, 1);
}

#[inline(always)]
pub(crate) fn reabandon_fail_already_mapped() {
    inc(Counter::ReabandonFailAlreadyMapped, 1);
}

#[inline(always)]
pub(crate) fn page_queue_search(candidates_scanned: usize, success: bool, failed_extend: bool) {
    inc(Counter::PageQueueSearches, 1);
    inc(
        Counter::PageQueueCandidatesScanned,
        candidates_scanned as u64,
    );
    if success {
        inc(Counter::PageQueueSuccess, 1);
    }
    if failed_extend {
        inc(Counter::PageQueueFailedExtend, 1);
    }
}

#[inline(always)]
pub(crate) fn remote_free_cas_retry() {
    inc(Counter::RemoteFreeCasRetries, 1);
}

#[inline(always)]
pub(crate) fn remote_list_detached() {
    inc(Counter::RemoteListsDetached, 1);
}

#[inline(always)]
pub(crate) fn remote_list_scanned(blocks: usize) {
    inc(Counter::RemoteListBlocksScanned, blocks as u64);
    inc(
        match blocks {
            1 => Counter::RemoteListLen1,
            2..=4 => Counter::RemoteListLen2To4,
            5..=8 => Counter::RemoteListLen5To8,
            9..=16 => Counter::RemoteListLen9To16,
            17..=32 => Counter::RemoteListLen17To32,
            33..=64 => Counter::RemoteListLen33To64,
            _ => Counter::RemoteListLen65Plus,
        },
        1,
    );
}

#[inline(always)]
pub(crate) fn remote_validation_failure(error: crate::types::BatchValidationError) {
    inc(
        match error {
            crate::types::BatchValidationError::TooLong { .. } => {
                Counter::RemoteValidationTooLong
            }
            crate::types::BatchValidationError::ExceedsUsed { .. } => {
                Counter::RemoteValidationExceedsUsed
            }
            crate::types::BatchValidationError::DifferentPage => {
                Counter::RemoteValidationDifferentPage
            }
            crate::types::BatchValidationError::InvalidLink => {
                Counter::RemoteValidationInvalidLink
            }
        },
        1,
    );
}

#[inline(always)]
pub(crate) fn local_tail_scan(blocks: usize) {
    inc(Counter::LocalTailScanCalls, 1);
    inc(Counter::LocalTailBlocksScanned, blocks as u64);
}

#[inline(always)]
pub(crate) fn ownership_release_cas_attempt() {
    inc(Counter::OwnershipReleaseCasAttempts, 1);
}

#[inline(always)]
pub(crate) fn ownership_release_cas_retry() {
    inc(Counter::OwnershipReleaseCasRetries, 1);
}

#[inline(always)]
pub(crate) fn ownership_release_nested_collection() {
    inc(Counter::OwnershipReleaseNestedCollections, 1);
}

#[inline(always)]
pub(crate) fn reabandon_fail_arena_reject() {
    inc(Counter::ReabandonFailArenaReject, 1);
}

#[inline(always)]
pub(crate) fn page_queue_fresh_allocation() {
    inc(Counter::PageQueueFreshAllocations, 1);
}

#[inline(always)]
pub(crate) fn page_queue_retry() {
    inc(Counter::PageQueueRetries, 1);
}

#[inline(always)]
pub(crate) fn page_queue_selected(position: usize) {
    inc(
        match position {
            1 => Counter::PageQueueSelectedFirst,
            2..=4 => Counter::PageQueueSelected2To4,
            5..=8 => Counter::PageQueueSelected5To8,
            _ => Counter::PageQueueSelected9Plus,
        },
        1,
    );
}

#[inline(always)]
pub(crate) fn bitmap_find_clear(result: bool) {
    inc(Counter::BitmapFindClearAttempts, 1);
    inc(
        if result {
            Counter::BitmapFindClearSuccess
        } else {
            Counter::BitmapFindClearFail
        },
        1,
    );
}

#[inline(always)]
pub(crate) fn option_read(option: OptionId) {
    inc(Counter::OptionReadsTotal, 1);
    let counter = match option {
        OptionId::PageReclaimOnFree => Some(Counter::OptionReadsPageReclaimOnFree),
        OptionId::PageMaxReclaim => Some(Counter::OptionReadsPageMaxReclaim),
        OptionId::PageCrossThreadMaxReclaim => Some(Counter::OptionReadsPageCrossThreadMaxReclaim),
        OptionId::PageMaxCandidates => Some(Counter::OptionReadsPageMaxCandidates),
        _ => None,
    };
    if let Some(counter) = counter {
        inc(counter, 1);
    }
}

#[cfg(test)]
pub(crate) fn option_read_counts_for_tests() -> (u64, u64, u64, u64, u64) {
    let load = |counter: Counter| COUNTERS[counter as usize].load(Ordering::Relaxed);
    (
        load(Counter::OptionReadsTotal),
        load(Counter::OptionReadsPageReclaimOnFree),
        load(Counter::OptionReadsPageMaxReclaim),
        load(Counter::OptionReadsPageCrossThreadMaxReclaim),
        load(Counter::OptionReadsPageMaxCandidates),
    )
}

#[cfg(test)]
pub(crate) mod test_support {
    use core::sync::atomic::{AtomicUsize, Ordering};

    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    // The thread whose allocations are counted. A Rust thread local would be
    // read before a new thread's heap exists; on macOS its first access
    // allocates, re-entering the allocator.
    static ENABLED_THREAD: AtomicUsize = AtomicUsize::new(0);

    pub(crate) struct Guard {
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            ENABLED_THREAD.store(0, Ordering::Relaxed);
        }
    }

    pub(super) fn enabled() -> bool {
        ENABLED_THREAD.load(Ordering::Relaxed) == crate::pal::thread_id().get()
    }

    pub(crate) fn lock() -> Guard {
        let lock = LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ENABLED_THREAD.store(crate::pal::thread_id().get(), Ordering::Relaxed);
        Guard { _lock: lock }
    }
}
