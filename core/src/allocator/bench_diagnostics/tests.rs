use core::sync::atomic::Ordering;

use super::*;

fn test_lock() -> test_support::Guard {
    test_support::lock()
}

fn counter(c: Counter) -> u64 {
    COUNTERS[c as usize].load(Ordering::Relaxed)
}

#[test]
fn remote_free_retry_counter_is_reported() {
    let _guard = test_lock();
    reset_counters();
    remote_free_cas_retry();
    assert_eq!(counter(Counter::RemoteFreeCasRetries), 1);
    reset_counters();
}

#[test]
fn diagnostic_counters_ignore_non_owner_threads() {
    let _guard = test_lock();
    reset_counters();

    std::thread::spawn(remote_free_cas_retry)
        .join()
        .expect("diagnostic worker thread");
    assert_eq!(counter(Counter::RemoteFreeCasRetries), 0);

    remote_free_cas_retry();
    assert_eq!(counter(Counter::RemoteFreeCasRetries), 1);
    reset_counters();
}

#[test]
fn collection_counter_relationships_and_histograms_are_consistent() {
    let _guard = test_lock();
    reset_counters();

    page_free_collect_local_call(true);
    page_free_collect_local_call(false);
    page_free_collect_abandoned_call(false);
    for blocks in [1, 4, 65] {
        remote_list_detached();
        remote_list_scanned(blocks);
    }
    local_tail_scan(7);
    ownership_release_cas_attempt();
    ownership_release_cas_attempt();
    ownership_release_cas_retry();
    page_queue_selected(1);
    page_queue_selected(3);
    page_queue_selected(6);
    page_queue_selected(9);

    assert_eq!(counter(Counter::PageFreeCollectCalls), 3);
    assert_eq!(counter(Counter::PageFreeCollectForce), 1);
    assert_eq!(counter(Counter::PageFreeCollectNoForce), 2);
    assert_eq!(counter(Counter::PageFreeCollectLocalForce), 1);
    assert_eq!(counter(Counter::PageFreeCollectLocalNoForce), 1);
    assert_eq!(counter(Counter::PageFreeCollectAbandonedNoForce), 1);
    assert_eq!(counter(Counter::RemoteListsDetached), 3);
    assert_eq!(counter(Counter::RemoteListBlocksScanned), 70);
    assert_eq!(counter(Counter::RemoteListLen1), 1);
    assert_eq!(counter(Counter::RemoteListLen2To4), 1);
    assert_eq!(counter(Counter::RemoteListLen65Plus), 1);
    assert_eq!(counter(Counter::LocalTailScanCalls), 1);
    assert_eq!(counter(Counter::LocalTailBlocksScanned), 7);
    assert_eq!(counter(Counter::OwnershipReleaseCasAttempts), 2);
    assert_eq!(counter(Counter::OwnershipReleaseCasRetries), 1);
    assert_eq!(counter(Counter::PageQueueSelectedFirst), 1);
    assert_eq!(counter(Counter::PageQueueSelected2To4), 1);
    assert_eq!(counter(Counter::PageQueueSelected5To8), 1);
    assert_eq!(counter(Counter::PageQueueSelected9Plus), 1);
    reset_counters();
}

#[test]
fn validation_failure_reasons_are_distinct() {
    let _guard = test_lock();
    reset_counters();
    remote_validation_failure(crate::allocator::page::BatchValidationError::DifferentPage);
    remote_validation_failure(crate::allocator::page::BatchValidationError::InvalidLink);

    assert_eq!(counter(Counter::RemoteValidationDifferentPage), 1);
    assert_eq!(counter(Counter::RemoteValidationInvalidLink), 1);
    reset_counters();
}
