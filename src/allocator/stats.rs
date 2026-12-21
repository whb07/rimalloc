//! Process, heap, and thread-local allocator statistics.

#[cfg(rimalloc_os_process)]
use core::sync::atomic::{AtomicI64, Ordering};

#[cfg(rimalloc_os_process)]
use crate::allocator::heap::HeapMeta;
use crate::allocator::init::{subproc_stats, thread_is_initialized, visit_heaps};
#[cfg(any(rimalloc_os_process, feature = "bench-diagnostics"))]
use crate::internal::alloc_debug_assert;
use crate::pal::Pal;
#[cfg(rimalloc_os_process)]
use crate::pal::ProcessInfo;
#[cfg(rimalloc_os_process)]
use crate::pal::Services as _;

use crate::allocator::config::BIN_HUGE;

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
#[cfg(rimalloc_os_process)]
mod render;

#[cfg(rimalloc_inspect)]
pub(crate) use counters::STAT_KINDS;
#[cfg(any(rimalloc_inspect, rimalloc_os_process, feature = "bench-diagnostics"))]
pub(crate) use counters::LocalStats;
pub(crate) use counters::{AtomicStatCounter, AtomicStats, ThreadStats};
#[cfg(rimalloc_os_process)]
pub(crate) use counters::{StatCount, StatCounter};
#[cfg(rimalloc_os_process)]
use render::print;

#[cfg(rimalloc_os_process)]
impl HeapMeta {
    /// Folds this heap's statistics into its subprocess's.
    pub(crate) fn merge_stats_to_subproc(&self) {
        self.subproc().stats().merge_atomic(self.stats());
    }
}

/// Captures a complete process-wide statistics snapshot across the main
/// subprocess and all live heaps (merging the calling thread's local counters).
#[cfg(any(rimalloc_os_process, feature = "bench-diagnostics"))]
pub(crate) fn subproc_snapshot<P: Pal>() -> LocalStats {
    let mut stats = subproc_stats().snapshot();
    let thread_initialized = unsafe { thread_is_initialized::<P>() };
    unsafe {
        visit_heaps::<P>(|heap| {
            let heap_stats = heap.stats();
            if thread_initialized
                && let Some(theap) = heap.theap_peek::<P>()
                && let Some(theap_heap) = theap.as_ref().heap()
            {
                alloc_debug_assert!(theap_heap == heap.ptr());
                heap_stats.merge_thread(theap.as_ref().stats());
            }
            stats.add_atomic(heap_stats);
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
pub(crate) struct StatsSummary {
    pub(crate) reserved_current: i64,
    pub(crate) reserved_peak: i64,
    pub(crate) committed_current: i64,
    pub(crate) committed_peak: i64,
    pub(crate) pages_current: i64,
    pub(crate) pages_abandoned_current: i64,
    pub(crate) arena_count_total: i64,
    pub(crate) threads_current: i64,
}

impl StatsSummary {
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
    fn from_thread(src: &ThreadStats) -> Self {
        let reserved = src.reserved.get();
        let committed = src.committed.get();
        Self {
            reserved_current: reserved.current,
            reserved_peak: reserved.peak,
            committed_current: committed.current,
            committed_peak: committed.peak,
            pages_current: src.pages.get().current,
            pages_abandoned_current: src.pages_abandoned.get().current,
            arena_count_total: src.arena_count.get().total,
            threads_current: src.threads.get().current,
        }
    }
}

/// Captures a lightweight scalar summary of the current subprocess's allocator
/// statistics without initializing a thread heap or scanning bin histograms.
pub(crate) fn summary<P: Pal>() -> StatsSummary {
    let mut summary = StatsSummary::from_atomic(subproc_stats());
    // Whether the calling thread has unflushed statistics of its own to add.
    // This never initializes the thread.
    let thread_initialized = unsafe { thread_is_initialized::<P>() };
    unsafe {
        visit_heaps::<P>(|heap| {
            summary.merge(StatsSummary::from_atomic(heap.stats()));
            if thread_initialized
                && let Some(theap) = heap.theap_peek::<P>()
                && theap.as_ref().is_initialized()
            {
                // SAFETY: `theap` belongs exclusively to the calling thread.
                summary.merge(StatsSummary::from_thread(theap.as_ref().stats()));
            }
        });
    }
    if summary.reserved_peak < summary.reserved_current {
        summary.reserved_peak = summary.reserved_current;
    }
    if summary.committed_peak < summary.committed_current {
        summary.committed_peak = summary.committed_current;
    }
    summary
}

/// Prints the statistics of the process to the diagnostic output.
#[cfg(rimalloc_os_process)]
pub(crate) fn print_subproc<P: Pal>() {
    let stats = subproc_snapshot::<P>();
    print::<P>(&stats);
}

#[cfg(rimalloc_os_process)]
const CLOCK_UNINIT: i64 = i64::MIN;

#[cfg(rimalloc_os_process)]
static CLOCK_DIFF: AtomicI64 = AtomicI64::new(CLOCK_UNINIT);
#[cfg(rimalloc_os_process)]
static PROCESS_START: AtomicI64 = AtomicI64::new(CLOCK_UNINIT);

#[cfg(rimalloc_os_process)]
#[inline(always)]
fn clock_now<P: Pal>() -> i64 {
    P::Services::clock_now_ms().unwrap_or(0)
}

#[cfg(rimalloc_os_process)]
fn clock_start<P: Pal>() -> i64 {
    if CLOCK_DIFF.load(Ordering::Relaxed) == CLOCK_UNINIT {
        let t0 = clock_now::<P>();
        let diff = clock_now::<P>().saturating_sub(t0);
        let _ =
            CLOCK_DIFF.compare_exchange(CLOCK_UNINIT, diff, Ordering::Relaxed, Ordering::Relaxed);
    }
    clock_now::<P>()
}

#[cfg(rimalloc_os_process)]
pub(crate) fn init<P: Pal>() {
    if PROCESS_START.load(Ordering::Relaxed) == CLOCK_UNINIT {
        let start = clock_start::<P>();
        let _ = PROCESS_START.compare_exchange(
            CLOCK_UNINIT,
            start,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }
}

#[cfg(rimalloc_os_process)]
fn clock_end<P: Pal>(start: i64) -> i64 {
    if start == CLOCK_UNINIT {
        return 0;
    }
    let diff = match CLOCK_DIFF.load(Ordering::Relaxed) {
        CLOCK_UNINIT => 0,
        d => d,
    };
    clock_now::<P>().saturating_sub(start).saturating_sub(diff)
}

#[cfg(rimalloc_os_process)]
pub(super) fn process_info<P: Pal>() -> ProcessInfo {
    let mut pinfo = ProcessInfo {
        elapsed: clock_end::<P>(PROCESS_START.load(Ordering::Relaxed)),
        ..Default::default()
    };
    let committed = &subproc_stats().committed;
    pinfo.current_commit = committed.current().max(0) as usize;
    pinfo.peak_commit = committed.peak().max(0) as usize;
    pinfo.current_rss = pinfo.current_commit;
    pinfo.peak_rss = pinfo.peak_commit;
    P::Services::process_info(pinfo)
}

#[cfg(all(test, rimalloc_os_process))]
mod tests {
    #[test]
    fn page_faults_include_memory_touched_for_the_first_time() {
        let before = super::process_info::<crate::pal::ActivePal>().page_faults;
        let touched = std::hint::black_box(vec![1u8; 4 << 20]);
        let after = super::process_info::<crate::pal::ActivePal>().page_faults;
        assert!(after > before, "{before} faults before, {after} after");
        drop(touched);
    }
}
