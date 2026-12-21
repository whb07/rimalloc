use core::ffi::c_char;
use core::ptr;
use std::sync::Mutex;

use rimalloc_core::__raw::bench_diagnostics::{COUNTER_COUNT, PageBatchKind};

use super::{
    rimalloc_bench_diagnostics_json, rimalloc_bench_diagnostics_reset,
    rimalloc_bench_page_batch_fixture_destroy, rimalloc_bench_page_batch_fixture_new,
    rimalloc_bench_page_batch_fixture_prepare, rimalloc_bench_page_batch_fixture_run,
    rimalloc_bench_page_occupancy,
};

static FFI_TEST_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn page_occupancy_rejects_null_and_returns_bounded_totals() {
    let _guard = FFI_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut used = usize::MAX;
    let mut capacity = usize::MAX;
    unsafe {
        assert!(!rimalloc_bench_page_occupancy(
            core::ptr::null_mut(),
            &mut capacity
        ));
        assert!(!rimalloc_bench_page_occupancy(
            &mut used,
            core::ptr::null_mut()
        ));
        let available = rimalloc_bench_page_occupancy(&mut used, &mut capacity);
        assert_eq!(available, capacity != 0);
    }
    assert!(used <= capacity);
}

#[test]
fn page_batch_fixture_rejects_invalid_inputs_and_runs_each_transition() {
    assert!(rimalloc_bench_page_batch_fixture_new(PageBatchKind::Local as u8, 0, 0).is_null());
    assert!(rimalloc_bench_page_batch_fixture_new(PageBatchKind::Remote as u8 + 1, 1, 0).is_null());
    unsafe {
        assert!(!rimalloc_bench_page_batch_fixture_prepare(ptr::null_mut()));
        assert!(!rimalloc_bench_page_batch_fixture_run(ptr::null_mut()));
        rimalloc_bench_page_batch_fixture_destroy(ptr::null_mut());
    }

    for kind in [
        PageBatchKind::Force as u8,
        PageBatchKind::Local as u8,
        PageBatchKind::Remote as u8,
    ] {
        let fixture = rimalloc_bench_page_batch_fixture_new(kind, 8, 3);
        assert!(!fixture.is_null());
        unsafe {
            assert!(rimalloc_bench_page_batch_fixture_prepare(fixture));
            assert!(rimalloc_bench_page_batch_fixture_run(fixture));
            rimalloc_bench_page_batch_fixture_destroy(fixture);
        }
    }
}

#[test]
fn json_reports_needed_length_and_nul_terminates_truncated_buffers() {
    let _guard = FFI_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    rimalloc_bench_diagnostics_reset();

    let null_needed = unsafe { rimalloc_bench_diagnostics_json(core::ptr::null_mut(), 0) };
    assert!(null_needed > COUNTER_COUNT);

    let mut zero_len = [0xA5_u8; 1];
    let zero_needed =
        unsafe { rimalloc_bench_diagnostics_json(zero_len.as_mut_ptr().cast::<c_char>(), 0) };
    assert!(zero_needed >= null_needed);
    assert_eq!(zero_len[0], 0xA5);

    let mut one_byte = [0xA5_u8; 1];
    let one_needed =
        unsafe { rimalloc_bench_diagnostics_json(one_byte.as_mut_ptr().cast::<c_char>(), 1) };
    assert!(one_needed >= null_needed);
    assert_eq!(one_byte[0], 0);

    let mut small = [0xA5_u8; 8];
    let needed = unsafe {
        rimalloc_bench_diagnostics_json(small.as_mut_ptr().cast::<c_char>(), small.len())
    };
    assert!(needed >= small.len());
    assert_eq!(&small[..7], b"{\"page_");
    assert_eq!(small[7], 0);

    rimalloc_bench_diagnostics_reset();
}
