//! Benchmark-only hotspot counters.

#[cfg(test)]
use core::ffi::c_ulonglong;
use core::ffi::{c_char, c_void};
use core::fmt;
use core::fmt::Write as _;
use core::mem;
use core::ptr;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::allocator::options::OptionId;
use crate::types::{Block, Page};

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

#[derive(Clone, Copy, PartialEq, Eq)]
enum PageBatchKind {
    Force,
    Local,
    Remote,
}

impl PageBatchKind {
    fn from_raw(kind: u8) -> Option<Self> {
        match kind {
            0 => Some(Self::Force),
            1 => Some(Self::Local),
            2 => Some(Self::Remote),
            _ => None,
        }
    }
}

const PAGE_BATCH_MAX_LEN: usize = 128;
const PAGE_BATCH_MAX_DESTINATION: usize = 3;

/// RAII wrapper around a zeroed allocator-owned raw allocation.
struct RawAlloc<T> {
    ptr: ptr::NonNull<T>,
}

impl<T> RawAlloc<T> {
    unsafe fn zalloc_array(count: usize) -> Option<Self> {
        let p = crate::allocator::alloc::mi_zalloc(count * mem::size_of::<T>()).cast::<T>();
        ptr::NonNull::new(p).map(|ptr| Self { ptr })
    }

    fn as_ptr(&self) -> *mut T {
        self.ptr.as_ptr()
    }

    fn into_raw(self) -> *mut T {
        let p = self.ptr.as_ptr();
        mem::forget(self);
        p
    }
}

impl<T> Drop for RawAlloc<T> {
    fn drop(&mut self) {
        unsafe { crate::allocator::free::mi_free(self.ptr.as_ptr().cast()) };
    }
}

struct PageBatchBenchFixture {
    page_storage: RawAlloc<Page>,
    blocks: RawAlloc<Block>,
    page: crate::types::PagePtr,
    len: usize,
    destination_len: usize,
    kind: PageBatchKind,
}

impl PageBatchBenchFixture {
    unsafe fn allocate(kind: u8, len: usize, destination_len: usize) -> *mut Self {
        let Some(kind) = PageBatchKind::from_raw(kind) else {
            return ptr::null_mut();
        };
        if len == 0 || len > PAGE_BATCH_MAX_LEN || destination_len > PAGE_BATCH_MAX_DESTINATION {
            return ptr::null_mut();
        }
        let thread_id = crate::pal::thread_id();
        let block_count = len + destination_len;
        // Partial failures automatically unwind and release earlier allocations via `RawAlloc::drop`.
        let Some(page_storage) = (unsafe { RawAlloc::<Page>::zalloc_array(1) }) else {
            return ptr::null_mut();
        };
        let Some(blocks) = (unsafe { RawAlloc::<Block>::zalloc_array(block_count) }) else {
            return ptr::null_mut();
        };
        let Some(fixture_storage) = (unsafe { RawAlloc::<Self>::zalloc_array(1) }) else {
            return ptr::null_mut();
        };
        unsafe {
            let page_raw = page_storage.as_ptr();
            let page = crate::types::PagePtr::new_unchecked(page_raw);
            (*page_raw).capacity = block_count as u16;
            (*page_raw).reserved = block_count as u16;
            (*page_raw).block_size = mem::size_of::<Block>();
            (*page_raw).start = blocks.as_ptr().cast();
            page.set_keys(crate::types::PageKeys::disabled());
            page.thread_id_cell()
                .store_owner(crate::types::PageOwnerId::Thread(thread_id));
            ptr::write(
                fixture_storage.as_ptr(),
                Self {
                    page_storage,
                    blocks,
                    page,
                    len,
                    destination_len,
                    kind,
                },
            );
        }
        fixture_storage.into_raw()
    }

    fn block(&self, slot: usize) -> crate::types::BlockPtr {
        unsafe { crate::types::BlockPtr::new_unchecked(self.blocks.as_ptr().add(slot)) }
    }

    unsafe fn link_range(&self, start: usize, len: usize) {
        if len == 0 {
            return;
        }
        for slot in start + 1..start + len {
            unsafe {
                self.block(slot - 1)
                    .set_next(self.page, Some(self.block(slot)))
            };
        }
        unsafe { self.block(start + len - 1).set_next(self.page, None) };
    }

    unsafe fn prepare(&self) {
        unsafe {
            self.link_range(0, self.len);
            self.link_range(self.len, self.destination_len);
        }
        let destination = if self.destination_len == 0 {
            None
        } else {
            Some(self.block(self.len))
        };
        unsafe {
            self.page.set_used(crate::types::UsedBlockCount::new(
                if self.kind == PageBatchKind::Remote {
                    self.len as u16
                } else {
                    0
                },
            ));
            if self.kind == PageBatchKind::Remote {
                self.page
                    .set_free(crate::types::AvailableFreeList::empty());
                self.page.set_local_free(match destination {
                    Some(head) => crate::types::LocalFreeList::from_head(head),
                    None => crate::types::LocalFreeList::empty(),
                });
            } else {
                self.page
                    .set_local_free(crate::types::LocalFreeList::from_head(self.block(0)));
                self.page.set_free(match destination {
                    Some(head) => crate::types::AvailableFreeList::from_head(head),
                    None => crate::types::AvailableFreeList::empty(),
                });
            }
        }
    }

    unsafe fn run(&self) -> bool {
        if self.kind == PageBatchKind::Force {
            unsafe {
                crate::allocator::page::_mi_page_free_collect(self.page_storage.as_ptr(), true)
            };
            return true;
        }
        let owner = unsafe { crate::types::LocalPage::new_unchecked(self.page) };
        if self.kind == PageBatchKind::Local {
            let Ok(Some(batch)) = (unsafe { crate::types::detach_local_free_batch(&owner) }) else {
                return false;
            };
            let available = unsafe { self.page.free() };
            let available = unsafe { batch.prepend_to_available(&owner, available) };
            unsafe { self.page.set_free(available) };
            true
        } else {
            let Ok(batch) = (unsafe {
                crate::types::RemoteFreeBatch::from_detached(
                    self.page,
                    self.block(0),
                    self.page.capacity(),
                    self.page.used(),
                )
            }) else {
                return false;
            };
            let local = unsafe { self.page.local_free() };
            let _ = unsafe { batch.collect_into(&owner, local) };
            true
        }
    }
}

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

#[cfg(test)]
#[repr(C)]
pub struct mi_bench_diagnostics_snapshot_t {
    pub values: [c_ulonglong; COUNTER_COUNT],
}

#[unsafe(no_mangle)]
pub extern "C" fn mi_bench_diagnostics_reset() {
    for counter in &COUNTERS {
        counter.store(0, Ordering::Relaxed);
    }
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
    unsafe {
        used_bytes_out.write(used_bytes.min(capacity_bytes));
        capacity_bytes_out.write(capacity_bytes);
    }
    capacity_bytes != 0
}

/// # Safety
/// `out` must be null or point to writable storage for one snapshot.
#[cfg(test)]
pub unsafe extern "C" fn mi_bench_diagnostics_snapshot(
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
    let _ = out.write_char('{');
    for (idx, name) in COUNTER_NAMES.iter().enumerate() {
        if idx != 0 {
            let _ = out.write_char(',');
        }
        let value = COUNTERS[idx].load(Ordering::Relaxed);
        let _ = write!(out, "\"{name}\":{value}");
    }
    let _ = out.write_char('}');
    out.finish()
}

#[cfg(test)]
mod tests {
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
}
