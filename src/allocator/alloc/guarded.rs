//! Guarded allocation path with trailing OS guard page placement.

use core::mem::size_of;

use crate::allocator::block::Block;
use crate::allocator::config::{MAX_ALIGN_SIZE, PADDING_SIZE, STATS_ENABLED};
use crate::allocator::layout::AllocatedBlock;
use crate::allocator::options::{OptionId, error_message};
use crate::allocator::os::os_page_size_typed;
use crate::allocator::page::{MAX_ALLOC_SIZE, resolve_theap_or_default};
use crate::allocator::page_map::lookup_page;
use crate::allocator::ptr::{UserPtr, ptr_is_aligned};
use crate::allocator::scalar::DiagnosticError;
use crate::allocator::tracking::{
    track_malloc, track_mem_defined, track_mem_noaccess, track_mem_undefined,
};
use crate::internal::{GUARDED_MODE, align_up, alloc_debug_assert};

use super::theap_alloc;
use crate::allocator::free::free;

impl crate::allocator::free::GuardedBlock {
    /// # Safety
    /// `self` must identify a live exclusively owned allocated block. When guarded allocation is
    /// enabled, it must be the block start in a live initialized page whose block size contains the
    /// object size, block header, and trailing OS guard page, with those sizes' additions representable.
    /// Its guarded block tag must already be initialized. The page/block backing, page geometry, MemId,
    /// and OS page-size configuration must remain stable through the operation; the caller must
    /// exclusively own non-atomic page metadata mutation. The derived offset
    /// `block_size - os_page_size - obj_size` must exceed one block header and be at most
    /// `PAGE_MAX_OVERALLOC_ALIGN`. The prospective guard range must be the aligned, live trailing
    /// page within that backing and be suitable for the OS protection primitive when the memory is not
    /// pinned. Registered diagnostic callbacks used by protection failure reporting must remain valid
    /// for synchronous invocation, must not retain transient formatting state or reenter operations
    /// that mutate this block, page, or heap, and must not unwind. This call consumes the guarded-block
    /// transition: on an internal size-geometry failure it frees the block exactly once and returns
    /// `None`; otherwise the returned user pointer lies within the block and the caller retains
    /// allocation ownership.
    unsafe fn guard_ptr(self, obj_size: crate::allocator::scalar::UsableSize) -> Option<UserPtr> {
        let block = self.block().as_ptr();
        let obj_size = obj_size.get();
        if !GUARDED_MODE {
            // SAFETY: the consumed guarded-block witness carries a nonnull block pointer, which is the
            // unchanged user address when guarded allocation support is disabled.
            return Some(unsafe { UserPtr::new_unchecked(block.cast()) });
        }
        // SAFETY: the caller keeps this nonnull block's page metadata live and
        // stable while its page identity is derived.
        let page = unsafe { lookup_page(block).unwrap_unchecked() };
        // SAFETY: this guarded allocation exclusively owns non-atomic page metadata
        // and publishes the interior-pointer state before geometry validation.
        unsafe { page.set_has_interior_pointers(true) };
        // SAFETY: the caller keeps the page's initialized block-size metadata live
        // and stable through this operation.
        let block_size = unsafe { page.block_size().get() };
        // SAFETY: allocator initialization keeps this nonzero OS-page configuration
        // frozen and readable for the guarded allocation operation.
        let os_page_size = os_page_size_typed().get();
        alloc_debug_assert!(block_size >= obj_size + os_page_size + size_of::<Block>());
        if block_size < obj_size + os_page_size + size_of::<Block>() {
            // SAFETY: failed geometry consumes this unpublished guarded block by
            // its sole terminal free, with no later block or page access.
            unsafe { free(block.cast()) };
            return None;
        }

        // SAFETY: validated geometry keeps this guard-page offset inside the live
        // block backing and representable.
        let guard_page = unsafe { block.cast::<u8>().add(block_size - os_page_size) };
        alloc_debug_assert!(ptr_is_aligned(block, os_page_size));
        alloc_debug_assert!(ptr_is_aligned(guard_page, os_page_size));
        // SAFETY: the initialized MemId remains stable. Its pinned read deliberately
        // precedes the repeated alignment read, preserving the original short circuit.
        if !unsafe { page.memid().is_pinned() } && ptr_is_aligned(guard_page, os_page_size) {
            // SAFETY: the validated trailing guard page is live, aligned, and
            // suitable for the synchronous OS protection primitive when unpinned.
            let ok = unsafe { crate::allocator::os::os_protect(guard_page, os_page_size) };
            if !ok {
                crate::allocator::options::warning_message(format_args!(
                    "failed to set a guard page behind an object (object {block:p} of size {block_size})\n"
                ));
            }
        } else {
            crate::allocator::options::warning_message(format_args!(
                "unable to set a guard page behind an object due to pinned memory (large OS pages?) (object {block:p} of size {block_size})\n"
            ));
        }

        let offset = block_size - os_page_size - obj_size;
        alloc_debug_assert!(offset >= size_of::<Block>());
        // SAFETY: `offset < block_size`, so `PagePtr::block_start_for` recovers
        // `block` for any guarded block size (including huge pages >= 2 MiB and
        // `GuardedPrecise=1` allocations near large bin boundaries).
        unsafe {
            let p = block.cast::<u8>().add(offset);
            alloc_debug_assert!(p == guard_page.sub(obj_size));
            alloc_debug_assert!(lookup_page(p) == Some(page));
            track_mem_noaccess(block, offset);
            track_mem_undefined(p, obj_size);
            track_mem_defined(block, size_of::<Block>());
            Some(UserPtr::new_unchecked(p))
        }
    }
}

impl crate::allocator::thread_heap::ThreadHeapLocal {
    /// # Safety
    /// `self` must identify a live initialized current-thread heap (or empty sentinel
    /// accepted by the lazy/default heap protocol) with exclusive mutation of its local
    /// TLD, caches, page queues, free lists, and statistics. Protocol atomic remote-free publication
    /// is permitted; heap teardown or non-protocol mutation must not race this operation. Allocator
    /// initialization must have frozen the OS page-size configuration and keep option storage live;
    /// concurrent protocol option updates are permitted and the sampled guarded-precision value
    /// governs this call. The selected heap/statistics association must remain stable. Any allocator
    /// or diagnostic callbacks invoked synchronously during allocation or failure reporting, together
    /// with their opaque arguments, must remain valid, must not retain transient formatting state or
    /// reenter incompatible mutation of the allocation, page, or selected heap, and must not unwind.
    ///
    /// Oversized or failed requests return null without publishing an allocation. On success the
    /// returned pointer identifies `size` usable bytes, zeroed exactly when `zero` is true, within a
    /// live allocator allocation. Protection is attempted for a suitable unpinned trailing page; an
    /// `os_protect` failure is reported but the allocation remains valid. If guarded user-pointer
    /// initialization rejects the backing geometry, that helper frees the unpublished backing exactly
    /// once before this call returns null.
    pub(crate) unsafe fn alloc_guarded(self, size: usize, zero: bool) -> Option<AllocatedBlock> {
        if !GUARDED_MODE {
            // SAFETY: the caller supplies the supported current-thread heap lifecycle; the
            // disabled guarded path delegates unchanged size/zero policy.
            return unsafe { theap_alloc(self.ptr(), size, zero) };
        }
        if size >= MAX_ALLOC_SIZE - PADDING_SIZE {
            error_message(
                DiagnosticError::Overflow,
                format_args!("(guarded) allocation request is too large ({size} bytes)\n"),
            );
            return None;
        }

        // SAFETY: allocator initialization keeps this nonzero OS-page configuration
        // frozen and readable for guarded allocation.
        let os_page_size = os_page_size_typed().get();
        let effective = size.max(crate::allocator::scalar::RequestedSize::MIN_ZERO_SIZE);
        let precise = OptionId::GuardedPrecise.is_enabled();
        let obj_size = if precise {
            effective
        } else {
            align_up(effective, MAX_ALIGN_SIZE)
        };
        let bsize = align_up(
            align_up(obj_size, MAX_ALIGN_SIZE) + size_of::<Block>(),
            MAX_ALIGN_SIZE,
        );
        let req_size = align_up(bsize + os_page_size, os_page_size);
        // SAFETY: the size rejection above bounds every alignment addition, so this
        // padded request contains its header, object, and trailing guard page.
        let layout = unsafe {
            crate::allocator::layout::LayoutRequest::from_padded_unchecked(
                crate::allocator::scalar::PaddedSize::new_unchecked(req_size),
                crate::allocator::layout::Zeroed::No,
            )
        };
        // SAFETY: the heap satisfies the supported lazy/default or live
        // current-thread protocol while the resolver localizes it.
        let theap_typed = unsafe { resolve_theap_or_default(Some(self.ptr())) }?;
        // SAFETY: successful localization proves exclusive local allocation state;
        // allocation failure publishes no guarded block.
        let allocated = unsafe { theap_typed.malloc_generic_guarded_request(layout) }?;
        let block_ptr = crate::allocator::block::BlockPtr::from_non_null(allocated.ptr.cast());
        // SAFETY: exclusive ownership permits this guarded tag publication.
        unsafe { crate::allocator::block::BlockTag::write_guarded_to(block_ptr) };
        // SAFETY: guarded request construction and allocator size-class bounds
        // establish the helper's geometry contract; it consumes and frees once on
        // rejection, or returns the in-block user address on success.
        let user = unsafe {
            crate::allocator::free::GuardedBlock::after_guarded_detection(block_ptr)
                .guard_ptr(crate::allocator::scalar::UsableSize::new(obj_size))
        }?;
        let p = user.as_ptr();
        if zero {
            // SAFETY: successful guarded setup yields `obj_size` writable user
            // bytes before publication.
            unsafe { crate::pal::memset_fast(p, 0, obj_size) };
        }
        // SAFETY: tracking observes the live initialized guarded allocation before
        // it is published to the caller.
        unsafe { track_malloc(p, obj_size, zero) };
        // SAFETY: `theap_typed` was resolved above to an initialized live
        // current-thread heap; this epoch exclusively updates its guarded stats.
        let stats = unsafe { &mut *theap_typed.stats() };
        stats.malloc_guarded_count.increase(1);
        if STATS_ENABLED {
            // `ThreadHeapLocal::alloc_from_page` only accounts `malloc_requested`
            // for non-huge blocks (`bsize <= LARGE_MAX_OBJ_SIZE`), and
            // records `req_size - PADDING_SIZE`. Mirror that condition
            // so guarded allocations never drift `malloc_requested` negative.
            if allocated.usable <= crate::allocator::config::LARGE_MAX_OBJ_SIZE {
                stats
                    .malloc_requested
                    .adjust_decrease(req_size - PADDING_SIZE);
            }
            stats.malloc_requested.increase(size);
        }
        // Guarded blocks defer exact usable capacity to `resolve_usable` / `usable_size`.
        Some(AllocatedBlock::new(user.as_non_null(), 0))
    }
}

/// Embedded per-thread-heap guarded allocation sampling state.
#[cfg(feature = "guarded")]
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct GuardedSampler {
    size_min: usize,
    size_max: usize,
    sample_rate: usize,
    sample_count: usize,
}

#[cfg(feature = "guarded")]
impl GuardedSampler {
    /// Disabled sampler used by static sentinels and unconfigured thread heaps.
    ///
    /// `sample_count == 1` with `sample_rate == 0` causes [`Self::decide`] to
    /// return [`GuardedDecision::SkipUnchanged`] without ever mutating the
    /// sentinel.
    pub(crate) const DISABLED: Self = Self {
        size_min: 0,
        size_max: 0,
        sample_rate: 0,
        sample_count: 1,
    };

    #[inline(always)]
    pub(crate) const fn from_clamped(
        size_min: usize,
        size_max: usize,
        sample_rate: usize,
        sample_count: usize,
    ) -> Self {
        Self {
            size_min,
            size_max: if size_max < size_min {
                size_min
            } else {
                size_max
            },
            sample_rate,
            sample_count,
        }
    }

    #[inline(always)]
    pub(crate) const fn sample_rate(&self) -> usize {
        self.sample_rate
    }

    #[inline(always)]
    pub(crate) fn set_sample_rate(&mut self, rate: usize) {
        self.sample_rate = rate;
    }

    #[cfg(all(test, unix))]
    #[inline(always)]
    pub(crate) const fn sample_count(&self) -> usize {
        self.sample_count
    }

    #[inline(always)]
    pub(crate) fn set_sample_count(&mut self, count: usize) {
        self.sample_count = count;
    }

    #[inline(always)]
    pub(crate) const fn contains_size(&self, size: usize) -> bool {
        size >= self.size_min && size <= self.size_max
    }

    /// Compute the guarded-sampling decision for `size` without mutating `self`.
    ///
    /// Returning the next `sample_count` separately lets read-only static
    /// sentinels avoid any mutable borrow or write.
    #[inline(always)]
    pub(crate) const fn decide(&self, size: usize) -> GuardedDecision {
        let count = self.sample_count.wrapping_sub(1);
        if count != 0 {
            GuardedDecision::SkipAndUpdate {
                next_sample_count: count,
            }
        } else if self.sample_rate == 0 {
            GuardedDecision::SkipUnchanged
        } else if self.contains_size(size) {
            GuardedDecision::UseGuarded {
                next_sample_count: self.sample_rate,
            }
        } else {
            // `count == 0` means `self.sample_count` was already `1`, so keep
            // it armed without a redundant write.
            GuardedDecision::SkipUnchanged
        }
    }
}

/// Result of guarded allocation sampling for one allocation request.
#[cfg(feature = "guarded")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum GuardedDecision {
    UseGuarded { next_sample_count: usize },
    SkipAndUpdate { next_sample_count: usize },
    SkipUnchanged,
}

#[cfg(feature = "guarded")]
impl GuardedDecision {
    #[inline(always)]
    pub(crate) const fn next_sample_count(self) -> Option<usize> {
        match self {
            Self::UseGuarded { next_sample_count } | Self::SkipAndUpdate { next_sample_count } => {
                Some(next_sample_count)
            }
            Self::SkipUnchanged => None,
        }
    }

    #[inline(always)]
    pub(crate) const fn is_guarded(self) -> bool {
        matches!(self, Self::UseGuarded { .. })
    }
}

#[cfg(all(test, feature = "guarded"))]
mod tests {
    use super::{GuardedDecision, GuardedSampler};

    #[test]
    fn guarded_sampler_clamps_inverted_size_bounds() {
        let sampler = GuardedSampler::from_clamped(64, 32, 7, 1);
        assert!(sampler.contains_size(64));
        assert!(!sampler.contains_size(63));
        assert!(!sampler.contains_size(65));
    }

    #[test]
    fn guarded_sampler_disabled_never_requests_mutation() {
        for size in [0, 1, 64, 4096, usize::MAX] {
            let decision = GuardedSampler::DISABLED.decide(size);
            assert_eq!(decision, GuardedDecision::SkipUnchanged);
            assert_eq!(decision.next_sample_count(), None);
            assert!(!decision.is_guarded());
        }
    }

    #[test]
    fn guarded_decision_decrements_and_skips_until_count_expires() {
        let decision = GuardedSampler::from_clamped(64, 128, 7, 3).decide(96);
        assert_eq!(
            decision,
            GuardedDecision::SkipAndUpdate {
                next_sample_count: 2,
            }
        );
        assert!(!decision.is_guarded());
    }

    #[test]
    fn guarded_decision_uses_guarded_when_count_expires_in_range() {
        let decision = GuardedSampler::from_clamped(64, 128, 7, 1).decide(96);
        assert_eq!(
            decision,
            GuardedDecision::UseGuarded {
                next_sample_count: 7,
            }
        );
        assert_eq!(decision.next_sample_count(), Some(7));
        assert!(decision.is_guarded());
    }

    #[test]
    fn guarded_decision_keeps_count_armed_when_expired_out_of_range() {
        let decision = GuardedSampler::from_clamped(64, 128, 7, 1).decide(129);
        assert_eq!(decision, GuardedDecision::SkipUnchanged);
        assert_eq!(decision.next_sample_count(), None);
        assert!(!decision.is_guarded());
    }

    #[test]
    fn guarded_decision_leaves_count_unchanged_when_disabled_out_of_range() {
        let decision = GuardedSampler::from_clamped(64, 128, 0, 1).decide(129);
        assert_eq!(decision, GuardedDecision::SkipUnchanged);
        assert_eq!(decision.next_sample_count(), None);
        assert!(!decision.is_guarded());
    }
}
