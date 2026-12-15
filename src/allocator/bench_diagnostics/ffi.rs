//! Exported C ABI shims for benchmark diagnostics and fixtures.

#[cfg(test)]
use core::ffi::c_ulonglong;
use core::ffi::{c_char, c_void};
use core::fmt;
use core::ptr;
#[cfg(test)]
use core::sync::atomic::Ordering;

use super::fixture::PageBatchBenchFixture;
#[cfg(test)]
use super::{COUNTER_COUNT, COUNTERS};
use super::{page_occupancy, reset_counters, write_diagnostics_json};

/// Create an opaque page-batch slow-path benchmark fixture.
#[unsafe(no_mangle)]
pub extern "C" fn mi_bench_page_batch_fixture_new(
    kind: u8,
    len: usize,
    destination_len: usize,
) -> *mut c_void {
    unsafe { PageBatchBenchFixture::allocate(kind, len, destination_len).cast() }
}

/// Restore an opaque fixture outside the benchmark timed region.
///
/// # Safety
/// `fixture` must be null or a live handle returned by the matching constructor,
/// and operations on a non-null handle must be serialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_bench_page_batch_fixture_prepare(fixture: *mut c_void) -> bool {
    let Some(fixture) = (unsafe { fixture.cast::<PageBatchBenchFixture>().as_ref() }) else {
        return false;
    };
    unsafe { fixture.prepare() };
    true
}

/// Run one prepared page-batch slow-path transition.
///
/// # Safety
/// `fixture` must be a live, prepared handle with no concurrent operation on
/// the same fixture.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_bench_page_batch_fixture_run(fixture: *mut c_void) -> bool {
    let Some(fixture) = (unsafe { fixture.cast::<PageBatchBenchFixture>().as_ref() }) else {
        return false;
    };
    unsafe { fixture.run() }
}

/// Destroy an opaque page-batch fixture outside the timed region.
///
/// # Safety
/// `fixture` must be null or a live unique handle and must not be used after a
/// non-null handle is destroyed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_bench_page_batch_fixture_destroy(fixture: *mut c_void) {
    let fixture = fixture.cast::<PageBatchBenchFixture>();
    if fixture.is_null() {
        return;
    }
    unsafe {
        ptr::drop_in_place(fixture);
        crate::allocator::free::mi_free(fixture.cast());
    }
}

#[cfg(test)]
#[repr(C)]
pub(super) struct mi_bench_diagnostics_snapshot_t {
    pub(super) values: [c_ulonglong; COUNTER_COUNT],
}

#[unsafe(no_mangle)]
pub extern "C" fn mi_bench_diagnostics_reset() {
    reset_counters();
}

/// # Safety
/// Both pointers must be non-null and writable for one `usize`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_bench_page_occupancy(
    used_bytes_out: *mut usize,
    capacity_bytes_out: *mut usize,
) -> bool {
    if used_bytes_out.is_null() || capacity_bytes_out.is_null() {
        return false;
    }
    let (used_bytes, capacity_bytes) = page_occupancy();
    unsafe {
        used_bytes_out.write(used_bytes);
        capacity_bytes_out.write(capacity_bytes);
    }
    capacity_bytes != 0
}

/// # Safety
/// `out` must be null or point to writable storage for one snapshot.
#[cfg(test)]
pub(super) unsafe extern "C" fn mi_bench_diagnostics_snapshot(
    out: *mut mi_bench_diagnostics_snapshot_t,
) -> bool {
    if out.is_null() {
        return false;
    }
    unsafe {
        for (idx, counter) in COUNTERS.iter().enumerate() {
            (*out).values[idx] = counter.load(Ordering::Relaxed) as c_ulonglong;
        }
    }
    true
}

struct JsonBuf {
    buf: *mut c_char,
    len: usize,
    written: usize,
    needed: usize,
}

impl JsonBuf {
    fn new(buf: *mut c_char, len: usize) -> Self {
        Self {
            buf,
            len,
            written: 0,
            needed: 0,
        }
    }

    fn finish(&mut self) -> usize {
        if !self.buf.is_null() && self.len > 0 {
            let nul_at = self.written.min(self.len - 1);
            unsafe { *self.buf.add(nul_at) = 0 };
        }
        self.needed
    }
}

impl fmt::Write for JsonBuf {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.needed += s.len();
        if self.buf.is_null() || self.len == 0 {
            return Ok(());
        }
        let cap = self.len - 1;
        let available = cap.saturating_sub(self.written);
        let copy_len = available.min(s.len());
        if copy_len > 0 {
            unsafe {
                ptr::copy_nonoverlapping(
                    s.as_ptr(),
                    self.buf.cast::<u8>().add(self.written),
                    copy_len,
                );
            }
            self.written += copy_len;
        }
        Ok(())
    }
}

/// # Safety
/// If `buf` is non-null, it must point to `buf_len` writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_bench_diagnostics_json(buf: *mut c_char, buf_len: usize) -> usize {
    let mut out = JsonBuf::new(buf, buf_len);
    write_diagnostics_json(&mut out);
    out.finish()
}
