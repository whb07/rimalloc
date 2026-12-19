//! Centralized compatibility policy values and tuning formulas.

#![deny(unsafe_code)]

use core::num::NonZeroU16;

use crate::allocator::config::SMALL_SIZE_MAX;
use crate::allocator::page::SMALL_MAX_OBJ_SIZE;
use crate::allocator::scalar::{
    BlockSize, FullPagePolicy, PageCapacity, PageFullRetain, ReservedBlockCount,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ThreadHeapPolicy {
    full_page_policy: FullPagePolicy,
}

impl ThreadHeapPolicy {
    const fn new(full_page_policy: FullPagePolicy) -> Self {
        Self { full_page_policy }
    }

    #[cfg(test)]
    #[inline(always)]
    pub(crate) const fn full_page_policy(self) -> FullPagePolicy {
        self.full_page_policy
    }

    #[inline(always)]
    pub(crate) const fn allow_page_abandon(self) -> bool {
        self.full_page_policy.allows_abandon()
    }

    #[inline(always)]
    pub(crate) const fn page_full_retain(self) -> PageFullRetain {
        PageFullRetain::from_policy(self.full_page_policy)
    }
}

#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PageExtendCount(NonZeroU16);

impl PageExtendCount {
    const fn new(value: NonZeroU16) -> Self {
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
    const fn new(value: u64) -> Self {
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

const MAX_EXTEND_SIZE: usize = 4 * 1024;
const MIN_EXTEND: usize = if crate::internal::SECURE_MODE { 32 } else { 1 };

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
    pub(crate) const fn generic_collect_limit_from_raw(raw: i64) -> GenericMaintenanceInterval {
        GenericMaintenanceInterval::new(clamp_i64(raw, 1, 1_000_000) as u64)
    }

    #[inline(always)]
    pub(crate) const fn thread_heap_policy_from_raw(full_retain: i64) -> ThreadHeapPolicy {
        ThreadHeapPolicy::new(FullPagePolicy::from_raw(full_retain))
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
    pub(crate) const fn page_candidate_limit_from_raw(raw: i64) -> usize {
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
    pub(crate) const fn remote_collect_mode(block_size: BlockSize) -> RemoteCollectMode {
        if block_size.get() <= SMALL_SIZE_MAX {
            RemoteCollectMode::PartialKeepPublishedHead
        } else {
            RemoteCollectMode::FullDetach
        }
    }
}

#[cfg(test)]
#[allow(unsafe_code)]
mod tests;
