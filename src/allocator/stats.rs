//! Statistics

#![allow(non_camel_case_types, non_upper_case_globals)]

use core::ffi::c_void;
use core::sync::atomic::{AtomicI64, AtomicPtr, AtomicUsize};
use core::{mem::size_of, ptr};

#[cfg(mi_os_process)]
use crate::allocator::init::mi_heap_main;
use crate::allocator::init::{_mi_heap_theap_peek, mi_visit_heaps};
use crate::atomic::mi_lock_t;
#[cfg(any(mi_os_process, feature = "bench-diagnostics"))]
use crate::core_types::{BorrowedHeap, HeapPtr, ThreadHeapLocal, ThreadHeapPtr};
use crate::internal::memid::mi_memid_t;
use crate::internal::mi_theap_is_initialized;
use crate::types::{
    MI_BIN_COUNT, MI_MAX_ARENAS, mi_heap_t, mi_page_t, mi_subproc_t, mi_theap_t};

pub const MI_STAT_VERSION: usize = 5;
pub const MI_BIN_HUGE: usize = 73;
pub const MI_LARGE_MAX_OBJ_WSIZE: usize = 8192 * size_of::<usize>();

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct mi_stat_count_t {
    pub total: i64,
    pub peak: i64,
    pub current: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct mi_stat_counter_t {
    pub total: i64,
}

#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum mi_chunkbin_e {
    MI_CBIN_SMALL = 0,
    MI_CBIN_OTHER = 1,
    MI_CBIN_MEDIUM = 2,
    MI_CBIN_LARGE = 3,
    MI_CBIN_HUGE = 4,
    MI_CBIN_NONE = 5,
    MI_CBIN_COUNT = 6,
}

pub type mi_chunkbin_t = mi_chunkbin_e;

pub const MI_CBIN_SMALL: mi_chunkbin_t = mi_chunkbin_e::MI_CBIN_SMALL;
pub const MI_CBIN_OTHER: mi_chunkbin_t = mi_chunkbin_e::MI_CBIN_OTHER;
pub const MI_CBIN_MEDIUM: mi_chunkbin_t = mi_chunkbin_e::MI_CBIN_MEDIUM;
pub const MI_CBIN_LARGE: mi_chunkbin_t = mi_chunkbin_e::MI_CBIN_LARGE;
pub const MI_CBIN_HUGE: mi_chunkbin_t = mi_chunkbin_e::MI_CBIN_HUGE;
pub const MI_CBIN_NONE: mi_chunkbin_t = mi_chunkbin_e::MI_CBIN_NONE;
pub const MI_CBIN_COUNT: mi_chunkbin_t = mi_chunkbin_e::MI_CBIN_COUNT;

/// Upstream `MI_STAT_FIELDS()` X-macro: invokes `$callback!` once with every scalar statistic of
/// `mi_stats_t` in declaration order, each tagged `count` (`mi_stat_count_t`) or `counter`
/// (`mi_stat_counter_t`).
macro_rules! mi_stat_fields {
    ($callback:ident) => {
        $callback! {
            count pages,
            count reserved,
            count committed,
            counter reset,
            counter purged,
            count page_committed,
            count pages_abandoned,
            count threads,
            count malloc_normal,
            count malloc_huge,
            count malloc_requested,

            counter mmap_calls,
            counter commit_calls,
            counter reset_calls,
            counter purge_calls,
            counter arena_count,
            counter malloc_normal_count,
            counter malloc_huge_count,
            counter malloc_guarded_count,

            counter pages_extended,
            counter pages_retire,
            counter page_searches,
            counter page_searches_count,

            count heaps,
            count theaps,
            counter pages_reclaim_on_alloc,
            counter pages_reclaim_on_free,
            counter pages_reabandon_full,
            counter heaps_delete_wait,
        }
    };
}
pub(crate) use mi_stat_fields;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct mi_stats_t {
    pub size: usize,
    pub version: usize,

    pub pages: mi_stat_count_t,
    pub reserved: mi_stat_count_t,
    pub committed: mi_stat_count_t,
    pub reset: mi_stat_counter_t,
    pub purged: mi_stat_counter_t,
    pub page_committed: mi_stat_count_t,
    pub pages_abandoned: mi_stat_count_t,
    pub threads: mi_stat_count_t,
    pub malloc_normal: mi_stat_count_t,
    pub malloc_huge: mi_stat_count_t,
    pub malloc_requested: mi_stat_count_t,

    pub mmap_calls: mi_stat_counter_t,
    pub commit_calls: mi_stat_counter_t,
    pub reset_calls: mi_stat_counter_t,
    pub purge_calls: mi_stat_counter_t,
    pub arena_count: mi_stat_counter_t,
    pub malloc_normal_count: mi_stat_counter_t,
    pub malloc_huge_count: mi_stat_counter_t,
    pub malloc_guarded_count: mi_stat_counter_t,

    pub pages_extended: mi_stat_counter_t,
    pub pages_retire: mi_stat_counter_t,
    pub page_searches: mi_stat_counter_t,
    pub page_searches_count: mi_stat_counter_t,

    pub heaps: mi_stat_count_t,
    pub theaps: mi_stat_count_t,
    pub pages_reclaim_on_alloc: mi_stat_counter_t,
    pub pages_reclaim_on_free: mi_stat_counter_t,
    pub pages_reabandon_full: mi_stat_counter_t,
    pub heaps_delete_wait: mi_stat_counter_t,

    pub malloc_bins: [mi_stat_count_t; MI_BIN_HUGE + 1],
    pub page_bins: [mi_stat_count_t; MI_BIN_HUGE + 1],
}

// The hand-written `mi_stats_t` must declare exactly the `mi_stat_fields!` list, contiguously and
// in the same order (the field set and kinds are also checked by the `MI_STATS_NULL` literal).
macro_rules! assert_stat_fields_layout {
    ($($kind:ident $field:ident,)*) => {
        const _: () = {
            let mut offset = core::mem::offset_of!(mi_stats_t, version) + size_of::<usize>();
            $(
                assert!(core::mem::offset_of!(mi_stats_t, $field) == offset);
                offset += assert_stat_fields_layout!(@ $kind);
            )*
            assert!(offset == core::mem::offset_of!(mi_stats_t, malloc_bins));
        };
    };
    (@ count) => { size_of::<mi_stat_count_t>() };
    (@ counter) => { size_of::<mi_stat_counter_t>() };
}
mi_stat_fields!(assert_stat_fields_layout);

impl Default for mi_stats_t {
    fn default() -> Self {
        // SAFETY: `mi_stats_t` is plain old data; all-zero bytes are valid for every field.
        unsafe { core::mem::zeroed() }
    }
}

mod counters;
mod process;
#[cfg(mi_os_process)]
mod render;

#[cfg(mi_os_process)]
use crate::allocator::init::MI_STATS_NULL;
pub(crate) use counters::{
    __mi_stat_adjust_decrease, __mi_stat_adjust_decrease_mt, __mi_stat_adjust_increase_mt,
    __mi_stat_counter_increase, __mi_stat_counter_increase_mt, __mi_stat_decrease,
    __mi_stat_decrease_mt, __mi_stat_increase, __mi_stat_increase_mt, _mi_stats_merge_into,
};
#[cfg(any(mi_os_process, feature = "bench-diagnostics"))]
use counters::{mi_stats_add, mi_stats_copy};
pub use counters::mi_stats_header_init;
#[cfg(feature = "bench-diagnostics")]
pub(crate) use counters::mi_stats_init;
pub(crate) use process::{_mi_clock_now, _mi_stats_init};
#[cfg(mi_os_process)]
use render::_mi_stats_print;

#[cfg(feature = "bench-diagnostics")]
pub extern "C" fn mi_stats_get_bin_size(bin: usize) -> usize {
    counters::stats_get_bin_size(bin)
}

#[repr(C)]
struct MiHeapStatsPrefix {
    subproc: *mut mi_subproc_t,
    heap_seq: usize,
    next: *mut mi_heap_t,
    prev: *mut mi_heap_t,
    theap: usize,
    theaps: *mut mi_theap_t,
    theaps_lock: mi_lock_t,
    abandoned_count: [AtomicUsize; MI_BIN_COUNT],
    os_abandoned_pages: *mut mi_page_t,
    os_abandoned_pages_lock: mi_lock_t,
    arena_pages: [AtomicPtr<c_void>; MI_MAX_ARENAS],
    arena_pages_lock: mi_lock_t,
    stats: mi_stats_t,
}

#[repr(C)]
struct MiSubprocStatsPrefix {
    arena_count: AtomicUsize,
    arenas: [*mut c_void; MI_MAX_ARENAS],
    arena_reserve_lock: mi_lock_t,
    purge_expire: AtomicI64,
    heap_main: *mut mi_heap_t,
    heaps: *mut mi_heap_t,
    heaps_lock: mi_lock_t,
    thread_total_count: AtomicUsize,
    heap_count: AtomicUsize,
    heap_total_count: AtomicUsize,
    memid: mi_memid_t,
    stats: mi_stats_t,
}

/// # Safety
/// `theap` must remain a live initialized current-thread local thread heap with a live associated
/// heap. Its local statistics must be exclusively accessible, the heap destination statistics must
/// remain atomic-compatible, and neither allocation nor their association may be torn down during
/// the destructive merge. Protocol atomic updates to the heap destination are permitted.
#[cfg(any(mi_os_process, feature = "bench-diagnostics"))]
unsafe fn mi_stats_merge_local_theap_to_heap(theap: ThreadHeapLocal) -> *const mi_stats_t {
    // SAFETY: the contract keeps the provided current-local thread heap and its association live.
    let Some(heap) = (unsafe { theap.ptr().heap() }) else {
        crate::internal::mi_assert_internal!(false);
        return core::ptr::null();
    };
    // SAFETY: the local witness provides exclusive readable/writable source statistics.
    let stats = unsafe { ptr::addr_of_mut!((*theap.ptr().as_ptr()).stats) };
    // SAFETY: the associated heap remains live with atomic-compatible destination statistics.
    let heap_stats =
        unsafe { ptr::addr_of_mut!((*heap.as_ptr().cast::<MiHeapStatsPrefix>()).stats) };
    // SAFETY: the source is exclusively owned by this thread; the destination remains live and all
    // concurrent destination access uses the atomic statistics protocol.
    unsafe { _mi_stats_merge_into(heap_stats, stats) };
    heap_stats.cast_const()
}

/// # Safety
/// `heap` must remain live and initialized without teardown or reassociation. If it has a local
/// thread heap, that thread heap must be current-thread owned and exclusively accessible for its
/// destructive stats merge. Heap statistics must remain atomic-compatible; protocol atomic updates
/// are permitted.
#[cfg(any(mi_os_process, feature = "bench-diagnostics"))]
unsafe fn mi_heap_get_stats_borrowed(heap: BorrowedHeap) -> *const mi_stats_t {
    let heap = heap.ptr();
    // SAFETY: reading current-thread initialization state does not access the borrowed heap.
    if !unsafe { crate::allocator::init::_mi_thread_is_initialized() } {
        // SAFETY: the borrowed heap remains live; raw projection avoids a shared reference to its
        // concurrently atomically updated statistics.
        return unsafe { ptr::addr_of!((*heap.as_ptr().cast::<MiHeapStatsPrefix>()).stats) };
    }
    // SAFETY: the borrowed live heap remains associated while its current-thread theap is queried.
    let theap = unsafe { _mi_heap_theap_peek(heap.as_ptr()) };
    if theap.is_null() {
        // SAFETY: the borrowed heap remains live; raw projection avoids a shared reference to its
        // concurrently atomically updated statistics.
        unsafe { ptr::addr_of!((*heap.as_ptr().cast::<MiHeapStatsPrefix>()).stats) }
    } else {
        // SAFETY: `_mi_heap_theap_peek` returned this current thread's live
        // local thread heap for the borrowed heap.
        let theap = unsafe { ThreadHeapLocal::new_unchecked(ThreadHeapPtr::new_unchecked(theap)) };
        // SAFETY: the current-local witness keeps the thread-heap source exclusive, while the
        // borrowed associated heap and its atomic-compatible destination remain live.
        unsafe { mi_stats_merge_local_theap_to_heap(theap) }
    }
}

/// # Safety
/// `heap` must be null or identify a live initialized heap with a live associated subprocess.
/// The heap stats source must be exclusively available: no counter updates, other merge/reset, or
/// teardown may race the destructive merge and zeroing. Concurrent access to the subprocess
/// destination is permitted only through the atomic stats protocol.
#[cfg(mi_os_process)]
pub unsafe extern "C" fn mi_heap_stats_merge_to_subproc(heap: *mut mi_heap_t) {
    let heap = if heap.is_null() {
        // SAFETY: the runtime keeps the initialized main heap live for this destructive merge.
        unsafe { HeapPtr::new_unchecked(mi_heap_main()) }
    } else {
        // SAFETY: the caller supplies the non-null live initialized heap.
        unsafe { HeapPtr::new_unchecked(heap) }
    };
    // SAFETY: the caller keeps the heap and its stable subprocess association live.
    let Some(subproc) = (unsafe { heap.subproc() }) else {
        crate::internal::mi_assert_internal!(false);
        return;
    };
    // SAFETY: the caller keeps the source heap stats exclusively available for
    // destructive merge and the matching subprocess destination live.
    unsafe {
        _mi_stats_merge_into(
            subproc.stats(),
            BorrowedHeap::new_unchecked(heap).ptr().stats(),
        )
    };
}

/// # Safety
/// `subproc_id` must identify a live initialized subprocess whose registry, heaps, and stats remain
/// allocated during synchronous traversal; registry teardown must not race this call. `stats` must
/// point to a live, aligned, exclusively writable initialized `mi_stats_t` that does not overlap a
/// source stats object. Protocol atomic counter updates are permitted.
#[cfg(any(mi_os_process, feature = "bench-diagnostics"))]
pub(crate) unsafe fn mi_subproc_stats_get(stats: *mut mi_stats_t) -> bool {
    if stats.is_null() {
        return false;
    }
    let subproc = crate::allocator::init::_mi_subproc().cast::<MiSubprocStatsPrefix>();
    unsafe {
        if !mi_stats_copy(stats, ptr::addr_of!((*subproc).stats)) {
            return false;
        }
        mi_visit_heaps(|heap| {
            let heap_stats = mi_heap_get_stats_borrowed(BorrowedHeap::new_unchecked(heap));
            mi_stats_add(stats, heap_stats);
            true
        });
    }
    true
}

/// Lightweight scalar summary of process-wide allocator statistics.
///
/// Captures only the 8 scalar fields surfaced by [`crate::Stats`] and C
/// `rimalloc_stats`, avoiding 4 KiB stack allocation, double zeroing,
/// thread initialization side effects, and 500+ bin histogram atomic RMWs.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct MiStatsSummary {
    pub(crate) reserved_current: i64,
    pub(crate) reserved_peak: i64,
    pub(crate) committed_current: i64,
    pub(crate) committed_peak: i64,
    pub(crate) pages_current: i64,
    pub(crate) pages_abandoned_current: i64,
    pub(crate) arena_count_total: i64,
    pub(crate) threads_current: i64,
}

impl MiStatsSummary {
    #[inline]
    fn add_peak(cur: &mut i64, peak: &mut i64, src_cur: i64, src_peak: i64) {
        let prev = *cur;
        *cur = prev.wrapping_add(src_cur);
        let candidate_peak = prev.wrapping_add(src_peak);
        if candidate_peak > *peak {
            *peak = candidate_peak;
        }
    }

    #[inline]
    fn merge(&mut self, other: Self) {
        Self::add_peak(
            &mut self.reserved_current,
            &mut self.reserved_peak,
            other.reserved_current,
            other.reserved_peak,
        );
        Self::add_peak(
            &mut self.committed_current,
            &mut self.committed_peak,
            other.committed_current,
            other.committed_peak,
        );
        self.pages_current = self.pages_current.wrapping_add(other.pages_current);
        self.pages_abandoned_current = self
            .pages_abandoned_current
            .wrapping_add(other.pages_abandoned_current);
        self.arena_count_total = self.arena_count_total.wrapping_add(other.arena_count_total);
        self.threads_current = self.threads_current.wrapping_add(other.threads_current);
    }

    #[inline]
    unsafe fn load_i64_relaxed(ptr: *const i64) -> i64 {
        unsafe { crate::atomic::mi_atomic_loadi64_relaxed(ptr) }
    }

    #[inline]
    unsafe fn snapshot_from(src: *const mi_stats_t) -> Self {
        unsafe {
            Self {
                reserved_current: Self::load_i64_relaxed(ptr::addr_of!((*src).reserved.current)),
                reserved_peak: Self::load_i64_relaxed(ptr::addr_of!((*src).reserved.peak)),
                committed_current: Self::load_i64_relaxed(ptr::addr_of!((*src).committed.current)),
                committed_peak: Self::load_i64_relaxed(ptr::addr_of!((*src).committed.peak)),
                pages_current: Self::load_i64_relaxed(ptr::addr_of!((*src).pages.current)),
                pages_abandoned_current: Self::load_i64_relaxed(ptr::addr_of!(
                    (*src).pages_abandoned.current
                )),
                arena_count_total: Self::load_i64_relaxed(ptr::addr_of!((*src).arena_count.total)),
                threads_current: Self::load_i64_relaxed(ptr::addr_of!((*src).threads.current)),
            }
        }
    }

    #[inline]
    unsafe fn local_from(src: *const mi_stats_t) -> Self {
        unsafe {
            Self {
                reserved_current: (*src).reserved.current,
                reserved_peak: (*src).reserved.peak,
                committed_current: (*src).committed.current,
                committed_peak: (*src).committed.peak,
                pages_current: (*src).pages.current,
                pages_abandoned_current: (*src).pages_abandoned.current,
                arena_count_total: (*src).arena_count.total,
                threads_current: (*src).threads.current,
            }
        }
    }
}

/// Captures a lightweight scalar summary of the current subprocess's allocator
/// statistics without initializing a thread heap or scanning bin histograms.
pub(crate) fn mi_stats_summary_get() -> Option<MiStatsSummary> {
    let subproc = crate::allocator::init::_mi_subproc().cast::<MiSubprocStatsPrefix>();
    if subproc.is_null() {
        return None;
    }
    // SAFETY: `subproc` is the live main subprocess; its stats fields use the
    // atomic statistics protocol.
    let mut summary = unsafe { MiStatsSummary::snapshot_from(ptr::addr_of!((*subproc).stats)) };
    // Whether the calling thread has unflushed statistics of its own to add.
    // This never initializes the thread.
    let thread_initialized = unsafe { crate::allocator::init::_mi_thread_is_initialized() };
    unsafe {
        mi_visit_heaps(|heap| {
            let heap = heap.as_ptr();
            // SAFETY: the walk keeps `heap` live; its counters are read atomically.
            let heap_stats = ptr::addr_of!((*heap.cast::<MiHeapStatsPrefix>()).stats);
            summary.merge(MiStatsSummary::snapshot_from(heap_stats));
            if thread_initialized {
                let theap = _mi_heap_theap_peek(heap.cast_const());
                if mi_theap_is_initialized(theap) {
                    // SAFETY: `theap` belongs exclusively to the calling thread.
                    summary.merge(MiStatsSummary::local_from(ptr::addr_of!((*theap).stats)));
                }
            }
            true
        });
    }
    if summary.reserved_peak < summary.reserved_current {
        summary.reserved_peak = summary.reserved_current;
    }
    if summary.committed_peak < summary.committed_current {
        summary.committed_peak = summary.committed_current;
    }
    Some(summary)
}

/// Prints the statistics of the process to the diagnostic output.
///
/// # Safety
/// Must not race process teardown.
#[cfg(mi_os_process)]
pub(crate) unsafe fn mi_subproc_stats_print() {
    let mut stats = MI_STATS_NULL();
    unsafe {
        if mi_subproc_stats_get(ptr::addr_of_mut!(stats)) {
            _mi_stats_print(&stats);
        }
    }
}
