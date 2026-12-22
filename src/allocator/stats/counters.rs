//! Local and atomic statistics counters, generated from a single field list.

#![deny(unsafe_code)]

use core::cell::Cell;
use core::ptr;
use core::sync::atomic::{AtomicI64, Ordering};

use crate::allocator::config::STATS_ENABLED;
#[cfg(rimalloc_inspect)]
use crate::allocator::inspect;

use super::BIN_HUGE;

/// Non-atomic current/peak/total counter for thread-local stats and snapshots.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct StatCount {
    pub total: i64,
    pub peak: i64,
    pub current: i64,
}

impl StatCount {
    pub(crate) const ZERO: Self = Self {
        total: 0,
        peak: 0,
        current: 0,
    };

    #[inline]
    fn update(&mut self, amount: i64) {
        if amount == 0 {
            return;
        }
        self.current += amount;
        if self.current > self.peak {
            self.peak = self.current;
        }
        if amount > 0 {
            self.total += amount;
        }
    }

    #[inline]
    pub(crate) fn increase(&mut self, amount: usize) {
        self.update(amount as i64);
    }

    #[inline]
    pub(crate) fn decrease(&mut self, amount: usize) {
        self.update(-(amount as i64));
    }

    #[inline]
    pub(crate) fn adjust_decrease(&mut self, amount: usize) {
        let delta = -(amount as i64);
        if delta == 0 {
            return;
        }
        self.current += delta;
        self.total += delta;
    }

    #[cfg(any(test, rimalloc_os_process, feature = "bench-diagnostics"))]
    #[inline]
    pub(crate) fn add(&mut self, src: Self) {
        if src.total != 0 {
            self.total += src.total;
        }
        let prev_current = self.current;
        self.current = prev_current + src.current;
        let candidate_peak = prev_current + src.peak;
        if candidate_peak > self.peak {
            self.peak = candidate_peak;
        }
    }
}

/// Non-atomic monotonic counter for thread-local stats and snapshots.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct StatCounter {
    pub total: i64,
}

impl StatCounter {
    pub(crate) const ZERO: Self = Self { total: 0 };

    #[inline]
    pub(crate) fn increase(&mut self, amount: usize) {
        self.total += amount as i64;
    }

    #[cfg(any(test, rimalloc_os_process, feature = "bench-diagnostics"))]
    #[inline]
    pub(crate) fn add(&mut self, src: Self) {
        if src.total != 0 {
            self.total += src.total;
        }
    }
}

/// A [`StatCount`] its one thread updates through a shared reference: a
/// thread heap's own statistics.
#[derive(Debug, Default)]
#[repr(transparent)]
pub(crate) struct CellCount(Cell<StatCount>);

impl CellCount {
    pub(crate) const fn new() -> Self {
        Self(Cell::new(StatCount::ZERO))
    }

    #[inline]
    pub(crate) fn increase(&self, amount: usize) {
        let mut count = self.0.get();
        count.increase(amount);
        self.0.set(count);
    }

    #[inline]
    pub(crate) fn decrease(&self, amount: usize) {
        let mut count = self.0.get();
        count.decrease(amount);
        self.0.set(count);
    }

    #[inline]
    pub(crate) fn adjust_decrease(&self, amount: usize) {
        let mut count = self.0.get();
        count.adjust_decrease(amount);
        self.0.set(count);
    }

    #[inline]
    pub(crate) fn get(&self) -> StatCount {
        self.0.get()
    }

    /// The count so far, leaving zero.
    #[inline]
    pub(crate) fn take(&self) -> StatCount {
        self.0.replace(StatCount::ZERO)
    }
}

/// A [`StatCounter`] its one thread updates through a shared reference.
#[derive(Debug, Default)]
#[repr(transparent)]
pub(crate) struct CellCounter(Cell<StatCounter>);

impl CellCounter {
    pub(crate) const fn new() -> Self {
        Self(Cell::new(StatCounter::ZERO))
    }

    #[inline]
    pub(crate) fn increase(&self, amount: usize) {
        let mut counter = self.0.get();
        counter.increase(amount);
        self.0.set(counter);
    }

    #[inline]
    pub(crate) fn get(&self) -> StatCounter {
        self.0.get()
    }

    /// The count so far, leaving zero.
    #[inline]
    pub(crate) fn take(&self) -> StatCounter {
        self.0.replace(StatCounter::ZERO)
    }
}

/// Atomic current/peak/total counter for shared subprocess and heap statistics.
#[derive(Debug)]
pub(crate) struct AtomicStatCount {
    total: AtomicI64,
    peak: AtomicI64,
    current: AtomicI64,
}

impl AtomicStatCount {
    #[inline(always)]
    pub(crate) const fn new() -> Self {
        Self {
            total: AtomicI64::new(0),
            peak: AtomicI64::new(0),
            current: AtomicI64::new(0),
        }
    }

    #[inline]
    fn update(&self, amount: i64) {
        if amount == 0 {
            return;
        }
        let prev = self.current.fetch_add(amount, Ordering::Relaxed);
        let next = prev + amount;
        if self.peak.load(Ordering::Relaxed) < next {
            self.peak.fetch_max(next, Ordering::Release);
        }
        if amount > 0 {
            self.total.fetch_add(amount, Ordering::Relaxed);
        }
    }

    #[inline]
    fn adjust(&self, amount: i64) {
        if amount == 0 {
            return;
        }
        self.current.fetch_add(amount, Ordering::Relaxed);
        self.total.fetch_add(amount, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn increase(&self, amount: usize) {
        self.update(amount as i64);
    }

    #[inline]
    pub(crate) fn decrease(&self, amount: usize) {
        self.update(-(amount as i64));
    }

    #[inline]
    pub(crate) fn adjust_increase(&self, amount: usize) {
        self.adjust(amount as i64);
    }

    #[inline]
    pub(crate) fn adjust_decrease(&self, amount: usize) {
        self.adjust(-(amount as i64));
    }

    #[inline]
    pub(crate) fn add(&self, src: StatCount) {
        if src == StatCount::ZERO {
            return;
        }
        if src.total != 0 {
            self.total.fetch_add(src.total, Ordering::Relaxed);
        }
        let prev_current = self.current.fetch_add(src.current, Ordering::Relaxed);
        let candidate_peak = prev_current + src.peak;
        if self.peak.load(Ordering::Relaxed) < candidate_peak {
            self.peak.fetch_max(candidate_peak, Ordering::Release);
        }
    }

    #[cfg(any(test, rimalloc_os_process, feature = "bench-diagnostics"))]
    #[inline]
    pub(crate) fn snapshot(&self) -> StatCount {
        StatCount {
            total: self.total.load(Ordering::Relaxed),
            peak: self.peak.load(Ordering::Relaxed),
            current: self.current.load(Ordering::Relaxed),
        }
    }

    #[inline]
    pub(crate) fn take(&self) -> StatCount {
        StatCount {
            total: self.total.swap(0, Ordering::Relaxed),
            peak: self.peak.swap(0, Ordering::Relaxed),
            current: self.current.swap(0, Ordering::Relaxed),
        }
    }

    #[inline]
    pub(crate) fn current(&self) -> i64 {
        self.current.load(Ordering::Relaxed)
    }

    #[inline]
    pub(crate) fn peak(&self) -> i64 {
        self.peak.load(Ordering::Relaxed)
    }
}

/// Atomic monotonic counter for shared subprocess and heap statistics.
#[derive(Debug)]
pub(crate) struct AtomicStatCounter {
    total: AtomicI64,
}

impl AtomicStatCounter {
    #[inline(always)]
    pub(crate) const fn new() -> Self {
        Self {
            total: AtomicI64::new(0),
        }
    }

    #[inline]
    pub(crate) fn increase(&self, amount: usize) {
        self.total.fetch_add(amount as i64, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn add(&self, src: StatCounter) {
        if src.total != 0 {
            self.total.fetch_add(src.total, Ordering::Relaxed);
        }
    }

    #[cfg(any(test, rimalloc_os_process, feature = "bench-diagnostics"))]
    #[inline]
    pub(crate) fn snapshot(&self) -> StatCounter {
        StatCounter {
            total: self.total.load(Ordering::Relaxed),
        }
    }

    #[inline]
    pub(crate) fn take(&self) -> StatCounter {
        StatCounter {
            total: self.total.swap(0, Ordering::Relaxed),
        }
    }

    #[inline]
    pub(crate) fn total(&self) -> i64 {
        self.total.load(Ordering::Relaxed)
    }
}

macro_rules! define_stats_structs {
    ($($kind:ident $field:ident,)*) => {
        /// Thread-local (non-atomic) statistics and snapshot container.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub(crate) struct LocalStats {
            $(pub $field: define_stats_structs!(@local_ty $kind),)*
            pub malloc_bins: [StatCount; BIN_HUGE + 1],
            pub page_bins: [StatCount; BIN_HUGE + 1],
        }

        impl LocalStats {
            pub(crate) const fn new() -> Self {
                Self {
                    $($field: define_stats_structs!(@local_zero $kind),)*
                    malloc_bins: [StatCount::ZERO; BIN_HUGE + 1],
                    page_bins: [StatCount::ZERO; BIN_HUGE + 1],
                }
            }

            #[cfg(any(test, rimalloc_os_process, feature = "bench-diagnostics"))]
            pub(crate) fn add_atomic(&mut self, src: &AtomicStats) {
                $(self.$field.add(src.$field.snapshot());)*
                if STATS_ENABLED {
                    for (dst, src) in self.malloc_bins.iter_mut().zip(src.malloc_bins.iter()) {
                        dst.add(src.snapshot());
                    }
                }
                for (dst, src) in self.page_bins.iter_mut().zip(src.page_bins.iter()) {
                    dst.add(src.snapshot());
                }
            }
        }

        impl Default for LocalStats {
            fn default() -> Self {
                Self::new()
            }
        }

        /// A thread heap's own statistics: the fields of [`LocalStats`] as
        /// cells, which the owning thread updates through a shared reference.
        #[derive(Debug)]
        pub(crate) struct ThreadStats {
            $(pub $field: define_stats_structs!(@cell_ty $kind),)*
            pub malloc_bins: [CellCount; BIN_HUGE + 1],
            pub page_bins: [CellCount; BIN_HUGE + 1],
        }

        impl ThreadStats {
            pub(crate) const fn new() -> Self {
                Self {
                    $($field: define_stats_structs!(@cell_zero $kind),)*
                    malloc_bins: [const { CellCount::new() }; BIN_HUGE + 1],
                    page_bins: [const { CellCount::new() }; BIN_HUGE + 1],
                }
            }

            /// The statistics so far.
            pub(crate) fn snapshot(&self) -> LocalStats {
                let mut out = LocalStats::new();
                $(out.$field = self.$field.get();)*
                for (dst, src) in out.malloc_bins.iter_mut().zip(self.malloc_bins.iter()) {
                    *dst = src.get();
                }
                for (dst, src) in out.page_bins.iter_mut().zip(self.page_bins.iter()) {
                    *dst = src.get();
                }
                out
            }
        }

        /// Shared interior-mutable atomic statistics stored on subprocesses and heaps.
        #[derive(Debug)]
        pub(crate) struct AtomicStats {
            $(pub $field: define_stats_structs!(@atomic_ty $kind),)*
            pub malloc_bins: [AtomicStatCount; BIN_HUGE + 1],
            pub page_bins: [AtomicStatCount; BIN_HUGE + 1],
        }

        impl AtomicStats {
            pub(crate) const fn new() -> Self {
                Self {
                    $($field: define_stats_structs!(@atomic_zero $kind),)*
                    malloc_bins: [const { AtomicStatCount::new() }; BIN_HUGE + 1],
                    page_bins: [const { AtomicStatCount::new() }; BIN_HUGE + 1],
                }
            }

            #[cfg(any(test, rimalloc_os_process, feature = "bench-diagnostics"))]
            pub(crate) fn snapshot(&self) -> LocalStats {
                let mut out = LocalStats::new();
                $(out.$field = self.$field.snapshot();)*
                for (dst, src) in out.malloc_bins.iter_mut().zip(self.malloc_bins.iter()) {
                    *dst = src.snapshot();
                }
                for (dst, src) in out.page_bins.iter_mut().zip(self.page_bins.iter()) {
                    *dst = src.snapshot();
                }
                out
            }

            /// Folds `from` into `self` atomically and zeroes `from`.
            pub(crate) fn merge_thread(&self, from: &ThreadStats) {
                $(self.$field.add(from.$field.take());)*
                if STATS_ENABLED {
                    for (dst, src) in self.malloc_bins.iter().zip(from.malloc_bins.iter()) {
                        dst.add(src.take());
                    }
                }
                for (dst, src) in self.page_bins.iter().zip(from.page_bins.iter()) {
                    dst.add(src.take());
                }
            }

            /// Drains `from` atomically into `self`, leaving `from` zeroed.
            pub(crate) fn merge_atomic(&self, from: &AtomicStats) {
                if ptr::eq(self, from) {
                    return;
                }
                $(self.$field.add(from.$field.take());)*
                if STATS_ENABLED {
                    for (dst, src) in self.malloc_bins.iter().zip(from.malloc_bins.iter()) {
                        dst.add(src.take());
                    }
                }
                for (dst, src) in self.page_bins.iter().zip(from.page_bins.iter()) {
                    dst.add(src.take());
                }
            }
        }
    };
    (@local_ty count) => { StatCount };
    (@local_ty counter) => { StatCounter };
    (@local_zero count) => { StatCount::ZERO };
    (@local_zero counter) => { StatCounter::ZERO };
    (@cell_ty count) => { CellCount };
    (@cell_ty counter) => { CellCounter };
    (@cell_zero count) => { CellCount::new() };
    (@cell_zero counter) => { CellCounter::new() };
    (@atomic_ty count) => { AtomicStatCount };
    (@atomic_ty counter) => { AtomicStatCounter };
    (@atomic_zero count) => { AtomicStatCount::new() };
    (@atomic_zero counter) => { AtomicStatCounter::new() };
}

for_each_stat_field!(define_stats_structs);

#[cfg(rimalloc_inspect)]
macro_rules! define_stats_fields {
    ($($kind:ident $field:ident,)*) => {
        impl ThreadStats {
            pub(crate) const FIELDS: inspect::Fields =
                inspect::fields!(ThreadStats { $($field,)* malloc_bins, page_bins });
        }

        impl AtomicStats {
            pub(crate) const FIELDS: inspect::Fields =
                inspect::fields!(AtomicStats { $($field,)* malloc_bins, page_bins });
        }

        /// For every scalar statistic, 1 if it also has a current and a peak value.
        pub(crate) const STAT_KINDS: inspect::Fields = inspect::Fields::new(
            concat!("StatKinds" $(, " ", stringify!($field))*),
            &[$(define_stats_fields!(@$kind)),*],
            0,
        );
    };
    (@count) => { 1 };
    (@counter) => { 0 };
}
#[cfg(rimalloc_inspect)]
for_each_stat_field!(define_stats_fields);

#[cfg(rimalloc_inspect)]
impl StatCount {
    pub(crate) const FIELDS: inspect::Fields = inspect::fields!(StatCount {
        total,
        peak,
        current
    });
}

// The reader uses the offsets of `StatCount` for both.
#[cfg(rimalloc_inspect)]
const _: () = {
    use core::mem::offset_of;
    assert!(offset_of!(StatCount, total) == offset_of!(AtomicStatCount, total));
    assert!(offset_of!(StatCount, peak) == offset_of!(AtomicStatCount, peak));
    assert!(offset_of!(StatCount, current) == offset_of!(AtomicStatCount, current));
};

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{AtomicStatCount, AtomicStats, LocalStats, StatCount, ThreadStats};

    #[test]
    fn mt_stat_updates_share_atomic_fields() {
        const THREADS: usize = 2;
        const ITERATIONS: usize = 8;

        let stat = Arc::new(AtomicStatCount::new());
        std::thread::scope(|scope| {
            for _ in 0..THREADS {
                let stat = Arc::clone(&stat);
                scope.spawn(move || {
                    for _ in 0..ITERATIONS {
                        stat.increase(1);
                    }
                });
            }
        });

        let snap = stat.snapshot();
        let expected = (THREADS * ITERATIONS) as i64;
        assert_eq!(snap.current, expected);
        assert_eq!(snap.total, expected);
        assert_eq!(snap.peak, expected);
    }

    #[test]
    fn mt_stat_adjustments_update_the_intended_fields() {
        let stat = AtomicStatCount::new();
        stat.adjust_increase(3);
        stat.increase(2);
        stat.decrease(1);
        stat.adjust_decrease(1);

        let snap = stat.snapshot();
        assert_eq!(snap.current, 3);
        assert_eq!(snap.total, 4);
        assert_eq!(snap.peak, 5);
    }

    #[test]
    fn atomic_snapshot_covers_both_bin_families() {
        let source = AtomicStats::new();
        source.malloc_bins[3].add(StatCount {
            current: 23,
            total: 29,
            peak: 31,
        });
        source.page_bins[4].increase(37);

        let snapshot = source.snapshot();
        assert_eq!(snapshot.malloc_bins[3].peak, 31);
        assert_eq!(snapshot.page_bins[4].total, 37);
    }

    #[test]
    fn merge_thread_folds_and_resets_source() {
        let dest = AtomicStats::new();
        let local = ThreadStats::new();
        local.pages.increase(5);
        local.page_bins[2].increase(3);

        dest.merge_thread(&local);

        assert_eq!(local.snapshot(), LocalStats::new());
        let snap = dest.snapshot();
        assert_eq!(snap.pages.current, 5);
        assert_eq!(snap.pages.peak, 5);
        assert_eq!(snap.page_bins[2].total, 3);
    }

    #[test]
    fn merge_atomic_drains_source_and_ignores_self_merge() {
        let src = AtomicStats::new();
        let dst = AtomicStats::new();
        src.pages.increase(7);
        src.merge_atomic(&src);
        assert_eq!(src.pages.current(), 7);

        dst.merge_atomic(&src);
        assert_eq!(src.pages.current(), 0);
        assert_eq!(dst.pages.current(), 7);
    }

    #[test]
    fn local_stats_add_atomic_accumulates_peaks_and_bins() {
        let mut acc = LocalStats::new();
        acc.reserved.increase(100);
        acc.page_bins[1].increase(2);

        let other = AtomicStats::new();
        other.reserved.increase(50);
        other.reserved.decrease(20);
        other.page_bins[1].increase(3);
        other.mmap_calls.increase(4);

        acc.add_atomic(&other);
        assert_eq!(acc.reserved.current, 130);
        assert_eq!(acc.reserved.peak, 150);
        assert_eq!(acc.reserved.total, 150);
        assert_eq!(acc.page_bins[1].total, 5);
        assert_eq!(acc.mmap_calls.total, 4);
    }
}
