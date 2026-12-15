use core::ffi::{c_char, c_ulonglong};
use core::ptr;
use core::sync::atomic::Ordering;

use super::ffi::{
    mi_bench_diagnostics_json, mi_bench_diagnostics_snapshot, mi_bench_diagnostics_snapshot_t,
    mi_bench_page_batch_fixture_destroy, mi_bench_page_batch_fixture_new,
    mi_bench_page_batch_fixture_prepare, mi_bench_page_batch_fixture_run, mi_bench_page_occupancy,
};
use super::fixture::PageBatchKind;
use super::*;

fn test_lock() -> test_support::Guard {
    test_support::lock()
}

#[test]
fn snapshot_rejects_null_and_copies_counter_values() {
    let _guard = test_lock();
    mi_bench_diagnostics_reset();

    let counter = Counter::ReabandonFailAlreadyMapped;
    let sentinel = u64::MAX / 4;
    COUNTERS[counter as usize].store(sentinel, Ordering::Relaxed);

    assert!(!unsafe { mi_bench_diagnostics_snapshot(core::ptr::null_mut()) });

    let mut snapshot = mi_bench_diagnostics_snapshot_t {
        values: [0; COUNTER_COUNT],
    };
    assert!(unsafe { mi_bench_diagnostics_snapshot(&mut snapshot) });
    assert!(snapshot.values[counter as usize] >= sentinel as c_ulonglong);

    mi_bench_diagnostics_reset();
}

#[test]
fn remote_free_retry_counter_is_reported() {
    let _guard = test_lock();
    mi_bench_diagnostics_reset();
    remote_free_cas_retry();
    let mut snapshot = mi_bench_diagnostics_snapshot_t {
        values: [0; COUNTER_COUNT],
    };
    assert!(unsafe { mi_bench_diagnostics_snapshot(&mut snapshot) });
    assert_eq!(snapshot.values[Counter::RemoteFreeCasRetries as usize], 1);
    mi_bench_diagnostics_reset();
}

#[test]
fn diagnostic_counters_ignore_non_owner_threads() {
    let _guard = test_lock();
    mi_bench_diagnostics_reset();

    std::thread::spawn(remote_free_cas_retry)
        .join()
        .expect("diagnostic worker thread");
    assert_eq!(
        COUNTERS[Counter::RemoteFreeCasRetries as usize].load(Ordering::Relaxed),
        0
    );

    remote_free_cas_retry();
    assert_eq!(
        COUNTERS[Counter::RemoteFreeCasRetries as usize].load(Ordering::Relaxed),
        1
    );
    mi_bench_diagnostics_reset();
}

#[test]
fn collection_counter_relationships_and_histograms_are_consistent() {
    let _guard = test_lock();
    mi_bench_diagnostics_reset();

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

    let mut snapshot = mi_bench_diagnostics_snapshot_t {
        values: [0; COUNTER_COUNT],
    };
    assert!(unsafe { mi_bench_diagnostics_snapshot(&mut snapshot) });
    let value = |counter: Counter| snapshot.values[counter as usize];
    assert_eq!(value(Counter::PageFreeCollectCalls), 3);
    assert_eq!(value(Counter::PageFreeCollectForce), 1);
    assert_eq!(value(Counter::PageFreeCollectNoForce), 2);
    assert_eq!(value(Counter::PageFreeCollectLocalForce), 1);
    assert_eq!(value(Counter::PageFreeCollectLocalNoForce), 1);
    assert_eq!(value(Counter::PageFreeCollectAbandonedNoForce), 1);
    assert_eq!(value(Counter::RemoteListsDetached), 3);
    assert_eq!(value(Counter::RemoteListBlocksScanned), 70);
    assert_eq!(value(Counter::RemoteListLen1), 1);
    assert_eq!(value(Counter::RemoteListLen2To4), 1);
    assert_eq!(value(Counter::RemoteListLen65Plus), 1);
    assert_eq!(value(Counter::LocalTailScanCalls), 1);
    assert_eq!(value(Counter::LocalTailBlocksScanned), 7);
    assert_eq!(value(Counter::OwnershipReleaseCasAttempts), 2);
    assert_eq!(value(Counter::OwnershipReleaseCasRetries), 1);
    assert_eq!(value(Counter::PageQueueSelectedFirst), 1);
    assert_eq!(value(Counter::PageQueueSelected2To4), 1);
    assert_eq!(value(Counter::PageQueueSelected5To8), 1);
    assert_eq!(value(Counter::PageQueueSelected9Plus), 1);
    mi_bench_diagnostics_reset();
}

#[test]
fn validation_failure_reasons_are_distinct() {
    let _guard = test_lock();
    mi_bench_diagnostics_reset();
    remote_validation_failure(crate::types::BatchValidationError::DifferentPage);
    remote_validation_failure(crate::types::BatchValidationError::InvalidLink);

    let mut snapshot = mi_bench_diagnostics_snapshot_t {
        values: [0; COUNTER_COUNT],
    };
    assert!(unsafe { mi_bench_diagnostics_snapshot(&mut snapshot) });
    assert_eq!(
        snapshot.values[Counter::RemoteValidationDifferentPage as usize],
        1
    );
    assert_eq!(
        snapshot.values[Counter::RemoteValidationInvalidLink as usize],
        1
    );
    mi_bench_diagnostics_reset();
}

#[test]
fn page_occupancy_rejects_null_and_returns_bounded_totals() {
    let _guard = test_lock();
    let mut used = usize::MAX;
    let mut capacity = usize::MAX;
    unsafe {
        assert!(!mi_bench_page_occupancy(
            core::ptr::null_mut(),
            &mut capacity
        ));
        assert!(!mi_bench_page_occupancy(&mut used, core::ptr::null_mut()));
        let available = mi_bench_page_occupancy(&mut used, &mut capacity);
        assert_eq!(available, capacity != 0);
    }
    assert!(used <= capacity);
}

#[test]
fn page_batch_fixture_rejects_invalid_inputs_and_runs_each_transition() {
    assert!(mi_bench_page_batch_fixture_new(PageBatchKind::Local as u8, 0, 0).is_null());
    assert!(mi_bench_page_batch_fixture_new(PageBatchKind::Remote as u8 + 1, 1, 0).is_null());
    unsafe {
        assert!(!mi_bench_page_batch_fixture_prepare(ptr::null_mut()));
        assert!(!mi_bench_page_batch_fixture_run(ptr::null_mut()));
        mi_bench_page_batch_fixture_destroy(ptr::null_mut());
    }

    for kind in [
        PageBatchKind::Force as u8,
        PageBatchKind::Local as u8,
        PageBatchKind::Remote as u8,
    ] {
        let fixture = mi_bench_page_batch_fixture_new(kind, 8, 3);
        assert!(!fixture.is_null());
        unsafe {
            assert!(mi_bench_page_batch_fixture_prepare(fixture));
            assert!(mi_bench_page_batch_fixture_run(fixture));
            mi_bench_page_batch_fixture_destroy(fixture);
        }
    }
}

#[test]
fn json_reports_needed_length_and_nul_terminates_truncated_buffers() {
    let _guard = test_lock();
    mi_bench_diagnostics_reset();

    let null_needed = unsafe { mi_bench_diagnostics_json(core::ptr::null_mut(), 0) };
    assert!(null_needed > COUNTER_COUNT);

    let mut zero_len = [0xA5_u8; 1];
    let zero_needed =
        unsafe { mi_bench_diagnostics_json(zero_len.as_mut_ptr().cast::<c_char>(), 0) };
    assert!(zero_needed >= null_needed);
    assert_eq!(zero_len[0], 0xA5);

    let mut one_byte = [0xA5_u8; 1];
    let one_needed =
        unsafe { mi_bench_diagnostics_json(one_byte.as_mut_ptr().cast::<c_char>(), 1) };
    assert!(one_needed >= null_needed);
    assert_eq!(one_byte[0], 0);

    let mut small = [0xA5_u8; 8];
    let needed =
        unsafe { mi_bench_diagnostics_json(small.as_mut_ptr().cast::<c_char>(), small.len()) };
    assert!(needed >= small.len());
    assert_eq!(&small[..7], b"{\"page_");
    assert_eq!(small[7], 0);

    mi_bench_diagnostics_reset();
}
