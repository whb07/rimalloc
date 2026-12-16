//! Centralized compatibility policy values and tuning formulas.

use core::num::NonZeroU16;

use crate::allocator::config::SMALL_SIZE_MAX;
use crate::allocator::options::{OptionId, option_get, option_get_fast};
use crate::allocator::page::SMALL_MAX_OBJ_SIZE;
use crate::allocator::scalar::{
    BlockSize, PageCapacity, PageFullRetain, PageReclaimLimit, PageReclaimOnFree,
    ReservedBlockCount,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ThreadHeapPolicy {
    allow_page_reclaim: bool,
    allow_page_abandon: bool,
    page_full_retain: PageFullRetain,
}

impl ThreadHeapPolicy {
    pub(super) const fn new(
        allow_page_reclaim: bool,
        allow_page_abandon: bool,
        page_full_retain: PageFullRetain,
    ) -> Self {
        Self {
            allow_page_reclaim,
            allow_page_abandon,
            page_full_retain,
        }
    }

    #[inline(always)]
    pub(crate) const fn allow_page_reclaim(self) -> bool {
        self.allow_page_reclaim
    }

    #[inline(always)]
    pub(crate) const fn allow_page_abandon(self) -> bool {
        self.allow_page_abandon
    }

    #[inline(always)]
    pub(crate) const fn page_full_retain(self) -> PageFullRetain {
        self.page_full_retain
    }
}

#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PageExtendCount(NonZeroU16);

impl PageExtendCount {
    pub(super) const fn new(value: NonZeroU16) -> Self {
        Self(value)
    }

    #[inline(always)]
    pub(crate) const fn get(self) -> u16 {
        self.0.get()
    }
}

#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GenericMaintenanceInterval(u64);

impl GenericMaintenanceInterval {
    pub(super) const fn new(value: u64) -> Self {
        Self(value)
    }

    #[cfg(test)]
    #[inline(always)]
    pub(crate) const fn get(self) -> u64 {
        self.0
    }

    #[inline(always)]
    pub(crate) const fn reached_by(self, count: u64) -> bool {
        count >= self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RemoteCollectMode {
    PartialKeepPublishedHead,
    FullDetach,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReclaimContext {
    SameThreadHeap,
    CrossThreadHeap,
    ThreadPool,
}

/// The exact tuning decisions used by the vendored mimalloc-compatible behavior.
pub(crate) struct CompatPolicy;

pub(super) const MAX_EXTEND_SIZE: usize = 4 * 1024;
pub(super) const MIN_EXTEND: usize = if crate::internal::SECURE_MODE { 32 } else { 1 };

const fn clamp_i64(value: i64, min: i64, max: i64) -> i64 {
    if value < min {
        min
    } else if value > max {
        max
    } else {
        value
    }
}

impl CompatPolicy {
    #[inline(always)]
    pub(crate) const fn generic_maintenance_interval() -> GenericMaintenanceInterval {
        GenericMaintenanceInterval::new(1000)
    }

    #[inline(always)]
    pub(crate) fn generic_collect_limit() -> GenericMaintenanceInterval {
        Self::generic_collect_limit_from_raw(option_get(OptionId::GenericCollect))
    }

    pub(super) const fn generic_collect_limit_from_raw(raw: i64) -> GenericMaintenanceInterval {
        GenericMaintenanceInterval::new(clamp_i64(raw, 1, 1_000_000) as u64)
    }

    #[inline]
    pub(crate) fn thread_heap_policy() -> ThreadHeapPolicy {
        let reclaim_on_free = option_get(OptionId::PageReclaimOnFree);
        let full_retain = option_get(OptionId::PageFullRetain);
        Self::thread_heap_policy_from_raw(reclaim_on_free, full_retain, full_retain)
    }

    pub(super) const fn thread_heap_policy_from_raw(
        reclaim_on_free: i64,
        allow_abandon: i64,
        full_retain: i64,
    ) -> ThreadHeapPolicy {
        ThreadHeapPolicy::new(
            reclaim_on_free >= 0,
            allow_abandon >= 0,
            PageFullRetain::new(clamp_i64(full_retain, -1, 32)),
        )
    }

    #[inline(always)]
    pub(crate) const fn page_extend_count(
        block_size: BlockSize,
        capacity: PageCapacity,
        reserved: ReservedBlockCount,
    ) -> Option<PageExtendCount> {
        let remaining = reserved.get().saturating_sub(capacity.get());
        let mut max_extend = if block_size.get() >= MAX_EXTEND_SIZE {
            MIN_EXTEND
        } else {
            MAX_EXTEND_SIZE / block_size.get()
        };
        if max_extend < MIN_EXTEND {
            max_extend = MIN_EXTEND;
        }
        let extend = if (remaining as usize) < max_extend {
            remaining
        } else {
            max_extend as u16
        };
        match NonZeroU16::new(extend) {
            Some(extend) => Some(PageExtendCount::new(extend)),
            None => None,
        }
    }

    #[inline(always)]
    pub(crate) const fn initial_full_retain(
        block_size: BlockSize,
        configured: PageFullRetain,
    ) -> usize {
        if block_size.get() > SMALL_MAX_OBJ_SIZE {
            0
        } else {
            configured.count()
        }
    }

    #[inline(always)]
    pub(crate) fn page_candidate_limit() -> usize {
        Self::page_candidate_limit_from_raw(option_get_fast(OptionId::PageMaxCandidates))
    }

    pub(super) const fn page_candidate_limit_from_raw(raw: i64) -> usize {
        if raw > 0 { raw as usize } else { 0 }
    }

    #[inline(always)]
    pub(crate) const fn retire_expire(block_size: BlockSize) -> core::num::NonZeroU8 {
        const SMALL: core::num::NonZeroU8 = core::num::NonZeroU8::new(16).unwrap();
        const OTHER: core::num::NonZeroU8 = core::num::NonZeroU8::new(4).unwrap();
        if block_size.get() <= SMALL_MAX_OBJ_SIZE {
            SMALL
        } else {
            OTHER
        }
    }

    #[inline(always)]
    pub(crate) fn reclaim_on_free_mode() -> PageReclaimOnFree {
        PageReclaimOnFree::from_raw(option_get_fast(OptionId::PageReclaimOnFree))
    }

    #[inline(always)]
    pub(crate) fn reclaim_limit(context: ReclaimContext) -> PageReclaimLimit {
        let option = match context {
            ReclaimContext::SameThreadHeap => OptionId::PageMaxReclaim,
            ReclaimContext::CrossThreadHeap | ReclaimContext::ThreadPool => {
                OptionId::PageCrossThreadMaxReclaim
            }
        };
        PageReclaimLimit::from_raw(option_get_fast(option))
    }

    #[inline(always)]
    pub(crate) const fn remote_collect_mode(block_size: BlockSize) -> RemoteCollectMode {
        if block_size.get() <= SMALL_SIZE_MAX {
            RemoteCollectMode::PartialKeepPublishedHead
        } else {
            RemoteCollectMode::FullDetach
        }
    }
}

#[cfg(test)]
mod tests;
