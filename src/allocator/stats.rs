//! Process, heap, and thread-local allocator statistics.

use core::mem::size_of;
use core::ptr;

#[cfg(mi_os_process)]
use crate::allocator::init::mi_heap_main;
use crate::allocator::init::{_mi_heap_theap_peek, mi_visit_heaps};
use crate::allocator::thread_heap::mi_theap_is_initialized;
#[cfg(any(mi_os_process, feature = "bench-diagnostics"))]
use crate::core_types::{BorrowedHeap, HeapPtr, ThreadHeapLocal, ThreadHeapPtr};
#[cfg(mi_os_process)]
use crate::types::mi_heap_t;

pub const MI_BIN_HUGE: usize = 73;
pub const MI_LARGE_MAX_OBJ_WSIZE: usize = 8192 * size_of::<usize>();

/// Single source of truth for every scalar statistic field, tagged `count`
/// (current/peak/total) or `counter` (monotonic total).
macro_rules! for_each_stat_field {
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

mod counters;
mod process;
#[cfg(mi_os_process)]
mod render;

pub(crate) use counters::{AtomicStats, LocalStats};
#[cfg(mi_os_process)]
pub(crate) use counters::{StatCount, StatCounter};
pub(crate) use process::_mi_clock_now;
#[cfg(mi_os_process)]
pub(crate) use process::_mi_stats_init;
#[cfg(mi_os_process)]
use render::stats_print;

#[cfg(feature = "bench-diagnostics")]
pub(crate) fn stats_get_bin_size(bin: usize) -> usize {
    counters::stats_get_bin_size(bin)
}

/// # Safety
/// `theap` must remain a live initialized current-thread local thread heap with a live associated
/// heap. Its local statistics must be exclusively accessible, and neither allocation nor their
/// association may be torn down during the merge.
#[cfg(any(mi_os_process, feature = "bench-diagnostics"))]
unsafe fn merge_local_theap_to_heap<'a>(theap: ThreadHeapLocal) -> Option<&'a AtomicStats> {
    // SAFETY: the contract keeps the provided current-local thread heap and its association live.
    let Some(heap) = (unsafe { theap.ptr().heap() }) else {
        crate::internal::mi_assert_internal!(false);
        return None;
    };
    // SAFETY: the local witness provides exclusive mutable access to thread-heap stats, and the
    // associated heap remains live with interior-mutable `AtomicStats`.
    let local_stats = unsafe { &mut *ptr::addr_of_mut!((*theap.ptr().as_ptr()).stats) };
    let heap_stats = unsafe { &*ptr::addr_of!((*heap.as_ptr()).stats) };
    heap_stats.merge_local(local_stats);
    Some(heap_stats)
}

/// # Safety
/// `heap` must remain live and initialized without teardown or reassociation. If it has a local
/// thread heap, that thread heap must be current-thread owned and exclusively accessible for its
/// stats merge.
#[cfg(any(mi_os_process, feature = "bench-diagnostics"))]
unsafe fn heap_stats_borrowed<'a>(heap: BorrowedHeap) -> Option<&'a AtomicStats> {
    let heap = heap.ptr();
    // SAFETY: reading current-thread initialization state does not access the borrowed heap.
    if !unsafe { crate::allocator::init::_mi_thread_is_initialized() } {
        // SAFETY: `heap` remains live for `'a`; `AtomicStats` permits shared concurrent reads.
        return Some(unsafe { &*ptr::addr_of!((*heap.as_ptr()).stats) });
    }
    // SAFETY: the borrowed live heap remains associated while its current-thread theap is queried.
    let theap = unsafe { _mi_heap_theap_peek(heap.as_ptr()) };
    if theap.is_null() {
        Some(unsafe { &*ptr::addr_of!((*heap.as_ptr()).stats) })
    } else {
        // SAFETY: `_mi_heap_theap_peek` returned this current thread's live local thread heap.
        let theap = unsafe { ThreadHeapLocal::new_unchecked(ThreadHeapPtr::new_unchecked(theap)) };
        unsafe { merge_local_theap_to_heap(theap) }
    }
}

/// # Safety
/// `heap` must be null or identify a live initialized heap with a live associated subprocess.
#[cfg(mi_os_process)]
pub(crate) unsafe fn mi_heap_stats_merge_to_subproc(heap: *mut mi_heap_t) {
    let heap = if heap.is_null() {
        // SAFETY: the runtime keeps the initialized main heap live.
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
    // SAFETY: both subprocess and heap remain live; `AtomicStats::merge_atomic` uses atomic ops.
    unsafe {
        (*subproc.stats()).merge_atomic(&*heap.stats());
    }
}

/// Captures a complete process-wide statistics snapshot across the main
/// subprocess and all live heaps (merging the calling thread's local counters).
#[cfg(any(mi_os_process, feature = "bench-diagnostics"))]
pub(crate) fn subproc_stats_snapshot() -> LocalStats {
    let subproc = crate::allocator::init::_mi_subproc();
    // SAFETY: `_mi_subproc()` returns the live process-main subprocess; `AtomicStats` supports
    // concurrent relaxed snapshots.
    let mut stats = unsafe { (*subproc).stats.snapshot() };
    unsafe {
        mi_visit_heaps(|heap| {
            if let Some(heap_stats) = heap_stats_borrowed(BorrowedHeap::new_unchecked(heap)) {
                stats.add_atomic(heap_stats);
            }
            true
        });
    }
    stats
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
    fn from_atomic(src: &AtomicStats) -> Self {
        Self {
            reserved_current: src.reserved.current(),
            reserved_peak: src.reserved.peak(),
            committed_current: src.committed.current(),
            committed_peak: src.committed.peak(),
            pages_current: src.pages.current(),
            pages_abandoned_current: src.pages_abandoned.current(),
            arena_count_total: src.arena_count.total(),
            threads_current: src.threads.current(),
        }
    }

    #[inline]
    fn from_local(src: &LocalStats) -> Self {
        Self {
            reserved_current: src.reserved.current,
            reserved_peak: src.reserved.peak,
            committed_current: src.committed.current,
            committed_peak: src.committed.peak,
            pages_current: src.pages.current,
            pages_abandoned_current: src.pages_abandoned.current,
            arena_count_total: src.arena_count.total,
            threads_current: src.threads.current,
        }
    }
}

/// Captures a lightweight scalar summary of the current subprocess's allocator
/// statistics without initializing a thread heap or scanning bin histograms.
pub(crate) fn mi_stats_summary_get() -> Option<MiStatsSummary> {
    let subproc = crate::allocator::init::_mi_subproc();
    if subproc.is_null() {
        return None;
    }
    // SAFETY: `subproc` is the live main subprocess; `AtomicStats` supports shared reads.
    let mut summary = MiStatsSummary::from_atomic(unsafe { &*ptr::addr_of!((*subproc).stats) });
    // Whether the calling thread has unflushed statistics of its own to add.
    // This never initializes the thread.
    let thread_initialized = unsafe { crate::allocator::init::_mi_thread_is_initialized() };
    unsafe {
        mi_visit_heaps(|heap| {
            let heap = heap.as_ptr();
            // SAFETY: the walk keeps `heap` live; its counters are read atomically.
            summary.merge(MiStatsSummary::from_atomic(&*ptr::addr_of!((*heap).stats)));
            if thread_initialized {
                let theap = _mi_heap_theap_peek(heap.cast_const());
                if mi_theap_is_initialized(theap) {
                    // SAFETY: `theap` belongs exclusively to the calling thread.
                    summary.merge(MiStatsSummary::from_local(&*ptr::addr_of!((*theap).stats)));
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
#[cfg(mi_os_process)]
pub(crate) fn mi_subproc_stats_print() {
    let stats = subproc_stats_snapshot();
    stats_print(&stats);
}
