//! Arena purge scheduling, free dispatch, and collection helpers.
//!
//! These helpers keep delayed purge state and OS decommit handoff together
//! while the parent arena module retains page allocation and lifecycle logic.

use core::sync::atomic::Ordering;

use super::{
    ARENA_SLICE_SIZE, ArenaRef, ArenaRingIter, SliceRange, meta, size_of_slices, slices_for_size,
};
use crate::allocator::heap::Subproc;
use crate::allocator::init::is_preloading;
use crate::allocator::memid::MemId;
use crate::allocator::model_trace::model_event;
use crate::allocator::options::{arena_purge_delay, error_message};
use crate::allocator::os;
use crate::allocator::scalar::{DiagnosticError, PurgeDelay, PurgeExpire};
use crate::allocator::thread_heap::Tld;
use crate::allocator::tracking;
use crate::internal::alloc_debug_assert;
use crate::internal::bitmap::BCHUNK_BITS;

impl ArenaRef {
    /// # Safety
    /// `range` must be within this arena and still allocated (clear in `slices_free`).
    unsafe fn schedule_purge(self, range: SliceRange) {
        let slice_index = range.start_usize();
        let slice_count = range.count_usize();
        let is_pinned = self.memid().is_pinned();
        if is_pinned || is_preloading() || !crate::pal::can_decommit() {
            model_event!(CSched, self.as_ptr().addr(), slice_index, slice_count, 0);
            return;
        }
        let delay_ms = match arena_purge_delay() {
            PurgeDelay::Disabled => {
                model_event!(CSched, self.as_ptr().addr(), slice_index, slice_count, 0);
                return;
            }
            PurgeDelay::Immediate => {
                // SAFETY: the live non-pinned arena and allocated in-bounds range satisfy immediate
                // purge; teardown and reuse remain excluded by the scheduling contract. The
                // committed bitmap records what was decommitted.
                let _ = unsafe { self.purge_range(range) };
                model_event!(CSched, self.as_ptr().addr(), slice_index, slice_count, 1);
                return;
            }
            PurgeDelay::DelayedMs(ms) => ms,
        };
        alloc_debug_assert!(self.slices_free().all_clear(slice_index, slice_count));
        // Without a monotonic clock, keep slices queued in `slices_purge` with
        // `PurgeExpire::Deferred` so steady-state frees do not synchronously thrash
        // `os_decommit`/`os_commit`; explicit `collect(true)` (`force = true`)
        // purges every queued slice immediately.
        // A purge that is already scheduled takes these slices too, so skip the
        // clock read and the compare-and-swap: as if the swap had run, and
        // failed, at this load.
        let arena_expire = self.purge_expire_cell();
        if arena_expire.load(Ordering::Acquire) == PurgeExpire::Unscheduled {
            let expire = PurgeExpire::schedule(crate::pal::clock_now_ms(), delay_ms);
            if arena_expire.try_schedule(expire) {
                let subproc = self.subproc();
                let _ = subproc.purge_expire_cell().try_schedule(expire);
            }
        }
        let _ = self.slices_purge().set_range(slice_index, slice_count);
        model_event!(CSched, self.as_ptr().addr(), slice_index, slice_count, 2);
    }
}

/// # Safety
/// When `p` is non-null and `size` is nonzero, `p`, `size`, and `memid` must describe the same live
/// allocation returned by this allocator and not yet freed. The caller must own its free transition,
/// and any arena, subprocess, metadata, or OS allocation named by `memid` must remain initialized
/// and stable for the call.
pub(crate) unsafe fn free_slices(p: *mut u8, size: usize, memid: MemId) {
    if p.is_null() || size == 0 {
        return;
    }

    // SAFETY: `(p, size)` is the live allocation range from the contract; tracking is invalidated
    // before its backing is returned.
    unsafe { tracking::mem_undefined(p, size) };
    match memid {
        MemId::Os { .. } => {
            // SAFETY: the decoded OS memid and `(p, size)` still identify the caller-owned live
            // allocation; this branch consumes its free transition.
            unsafe { os::free(p, size, memid) };
        }
        MemId::Arena {
            arena: arena_ptr,
            range,
            ..
        } => {
            let slice_index = range.start_usize();
            let slice_count = range.count_usize();
            let slice_end = range.end_usize();
            let arena_slice_count = arena_ptr.slice_count().get() as usize;
            alloc_debug_assert!(size.is_multiple_of(ARENA_SLICE_SIZE));
            alloc_debug_assert!(slice_count * ARENA_SLICE_SIZE == size);
            alloc_debug_assert!(slice_end <= arena_slice_count);
            alloc_debug_assert!(arena_ptr.range_is_after_info_slices(range));
            if !arena_ptr.range_is_after_info_slices(range) || slice_end > arena_slice_count {
                error_message(
                    DiagnosticError::InvalidInput,
                    format_args!(
                        "trying to free from an invalid arena block: {:p}, size {}\n",
                        p, size
                    ),
                );
                return;
            }

            // SAFETY: validation above proves this allocated range belongs to the live arena;
            // its free bits remain clear until publication below and teardown cannot race.
            // `schedule_purge` returns early for pinned arenas.
            unsafe { arena_ptr.schedule_purge(range) };
            // Recorded before the slices are free, so no claim is stamped first.
            model_event!(CFree, arena_ptr.as_ptr().addr(), slice_index, slice_count);

            let all_inuse = arena_ptr.slices_free().set_range(slice_index, slice_count);
            if !all_inuse {
                error_message(
                    DiagnosticError::Recoverable,
                    format_args!(
                        "trying to free an already freed arena block: {:p}, size {}\n",
                        p, size
                    ),
                );
            }
        }
        MemId::Meta { .. } => {
            // SAFETY: the metadata memid and `(p, size)` identify the same caller-owned live
            // metadata allocation, whose free transition is consumed here.
            unsafe { meta::free(p, size, memid) };
        }
        MemId::None | MemId::Static => {}
        #[cfg(any(test, rimalloc_pal = "hooks"))]
        MemId::External { .. } => {}
    }
}

impl ArenaRef {
    #[inline(never)]
    /// # Safety
    /// `self` must not be pinned. `range` must be within this arena and remain
    /// claimed (clear in `slices_free`) by the caller.
    ///
    /// Returns `Decommitted` when no slice of `range` is committed afterwards.
    unsafe fn purge_range(self, range: SliceRange) -> os::PurgeEffect {
        let slice_index = range.start_usize();
        let slice_count = range.count_usize();
        #[cfg(debug_assertions)]
        alloc_debug_assert!(!self.memid().is_pinned());
        alloc_debug_assert!(self.slices_free().all_clear(slice_index, slice_count));

        let slices_committed = self.slices_committed();
        let already_committed = slices_committed.popcount_range(slice_index, slice_count);
        if already_committed == 0 {
            return os::PurgeEffect::Decommitted;
        }

        let purge_run = |run_start: usize, run_len: usize| -> os::PurgeEffect {
            let run_size = size_of_slices(run_len);
            let run_p = self.slice_start(run_start).as_ptr();
            // SAFETY: `run_p..run_p + run_size` is a contiguous committed sub-run of `range`.
            let effect = unsafe { os::purge(run_p, run_size) };
            model_event!(
                CRun,
                self.as_ptr().addr(),
                run_start,
                run_len,
                2,
                effect == os::PurgeEffect::Decommitted
            );
            if effect == os::PurgeEffect::Decommitted {
                slices_committed.clear_range(run_start, run_len);
            }
            effect
        };

        if already_committed == slice_count {
            return purge_run(slice_index, slice_count);
        }

        // Mixed committed/decommitted range: purge only the committed sub-runs so
        // `Platform::os_decommit` never receives already-decommitted slices, and
        // only clear committed bits for sub-runs that actually decommitted.
        let mut effect = os::PurgeEffect::Decommitted;
        let _ =
            slices_committed.for_each_run(slice_index, slice_count, true, |run_start, run_len| {
                if purge_run(run_start, run_len) == os::PurgeEffect::StillCommitted {
                    effect = os::PurgeEffect::StillCommitted;
                }
                core::ops::ControlFlow::Continue(())
            });
        effect
    }

    /// Purge `range` if it is free: claim it in the free bitmap, purge it, and
    /// give it back. Allocations may race this; the claim decides.
    ///
    /// Returns whether it claimed the range: `false` means an allocation holds
    /// part of it, or the range cannot be purged at all.
    fn try_purge_range(self, range: SliceRange) -> bool {
        let slice_index = range.start_usize();
        let slice_count = range.count_usize();
        alloc_debug_assert!(slice_count < BCHUNK_BITS);
        let in_arena = range.end_usize() <= self.slice_count().get() as usize;
        alloc_debug_assert!(in_arena);
        if !in_arena || self.memid().is_pinned() {
            return false;
        }
        let slices_free = self.slices_free();
        if slices_free.try_clear_in_chunk(slice_index, slice_count) {
            model_event!(CPClaim, self.as_ptr().addr(), slice_index, slice_count);
            // SAFETY: the arena is not pinned, the range was checked to lie in
            // it, and the successful clear claims it until the bits are set
            // again below.
            let effect = unsafe { self.purge_range(range) };
            alloc_debug_assert!(
                effect == os::PurgeEffect::StillCommitted
                    || self.slices_committed().all_clear(slice_index, slice_count)
            );
            model_event!(CPFree, self.as_ptr().addr(), slice_index, slice_count);
            slices_free.set_range(slice_index, slice_count);
            true
        } else {
            false
        }
    }

    /// [`Self::try_purge_range`] for the whole range, or failing that for each
    /// of its slices.
    fn try_purge_visit(self, range: SliceRange) -> bool {
        if self.try_purge_range(range) {
            return true;
        }
        if range.count_usize() <= 1 {
            return false;
        }
        let mut any_purged = false;
        for i in 0..range.count_usize() {
            let Ok(single) = range.single_at_offset(i) else {
                alloc_debug_assert!(false);
                continue;
            };
            any_purged |= self.try_purge_range(single);
        }
        any_purged
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PurgeOutcome {
    /// Arena is pinned, unscheduled, or had no slices to purge.
    Idle,
    /// Arena has a scheduled purge whose expiration has not elapsed yet.
    Pending,
    /// At least one scheduled range was claimed and purged (decommitted, or only
    /// reset when `purge_decommits` is off).
    Purged,
}

/// Whether arena purging obeys scheduled expiration delays or drains immediately.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum PurgeMode {
    Scheduled,
    Force,
}

/// How many arenas to scan in a single purge pass.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum VisitScope {
    Partial,
    All,
}

impl ArenaRef {
    /// Purge this arena's scheduled ranges that are due (all of them when
    /// forced). Allocation attempts may race it: each range is claimed in the
    /// free bitmap before it is purged.
    fn try_purge(self, now: i64, mode: PurgeMode) -> PurgeOutcome {
        if self.memid().is_pinned() {
            return PurgeOutcome::Idle;
        }

        let expire = self.purge_expire_cell().load(Ordering::Relaxed);
        if mode == PurgeMode::Scheduled {
            if expire == PurgeExpire::Unscheduled {
                return PurgeOutcome::Idle;
            }
            if expire.is_pending_at(now) {
                return PurgeOutcome::Pending;
            }
        }

        self.purge_expire_cell().clear(Ordering::Release);
        let mut any_purged = false;
        // SAFETY: OS purge configuration is initialized and stable during arena collection.
        let minslices = slices_for_size(os::minimal_purge_size());
        let arena_slices = self.slice_count();
        let purge_map = self.slices_purge();
        let _ = purge_map.drain_aligned_ranges(minslices, |slice_index, slice_count| {
            if let Ok(range) = SliceRange::new(slice_index, slice_count, arena_slices) {
                any_purged |= self.try_purge_visit(range);
            } else {
                alloc_debug_assert!(false);
            }
            core::ops::ControlFlow::Continue(())
        });

        if any_purged {
            PurgeOutcome::Purged
        } else {
            PurgeOutcome::Idle
        }
    }
}

impl Subproc {
    /// Purge due ranges in this subprocess's arenas, within a budget unless
    /// asked to visit all of them.
    fn try_purge_arenas(&'static self, mode: PurgeMode, scope: VisitScope, tseq: usize) {
        let force = mode == PurgeMode::Force;
        let visit_all = scope == VisitScope::All;
        if is_preloading() {
            return;
        }
        let delay_ms = match arena_purge_delay() {
            // With a zero delay nothing is scheduled any more, but slices scheduled
            // under an earlier positive delay may still be queued: a forced purge
            // releases those. A negative delay disables purging altogether.
            PurgeDelay::Disabled => return,
            PurgeDelay::Immediate if !force => return,
            PurgeDelay::Immediate => 0,
            PurgeDelay::DelayedMs(ms) => ms,
        };

        let now = crate::pal::clock_now();
        let arenas_expire = self.purge_expire_cell().load(Ordering::Acquire);
        if !visit_all && !force && !arenas_expire.is_due_at(now) {
            return;
        }

        let max_arena = self.arena_count(Ordering::Relaxed);
        if max_arena == 0 {
            return;
        }

        // One thread purges at a time. Check for it with a load first: every
        // thread that frees a page while a purge is due gets here, and entering
        // the fork gate and failing the lock were two contended
        // read-modify-writes each.
        static PURGE_GUARD: crate::internal::atomic::AtomicTryLock =
            crate::internal::atomic::AtomicTryLock::new();
        if PURGE_GUARD.is_locked() {
            return;
        }
        let Some(_fork_gate) = crate::internal::atomic::ForkGateGuard::try_enter() else {
            return;
        };
        let Some(_purge_guard) = PURGE_GUARD.try_lock() else {
            return;
        };

        // At most one pass per tenth of the delay. C's version of this store
        // runs only when the deadline is still ahead (`arenas_expire > now`),
        // which the due check above rules out unless forced: a due deadline then
        // stayed due while any arena's purge was pending, and every page release
        // on every thread ran a pass. A schedule only fills an empty deadline,
        // so slices queued meanwhile wait for the next pass.
        if let PurgeExpire::At(_) = arenas_expire {
            self.purge_expire_cell().set_deadline(
                PurgeExpire::from_raw(now.saturating_add((delay_ms / 10).max(1))),
                Ordering::Release,
            );
        }
        let mut purge_budget = (max_arena / 4) + 1;
        let mut all_visited = true;
        let mut any_purged = false;
        let mut any_pending = false;
        for arena in ArenaRingIter::for_subproc(self, max_arena, tseq) {
            match arena.try_purge(now, mode) {
                PurgeOutcome::Idle => {}
                PurgeOutcome::Pending => any_pending = true,
                PurgeOutcome::Purged => {
                    any_purged = true;
                    if !visit_all {
                        if purge_budget <= 1 {
                            all_visited = false;
                            break;
                        }
                        purge_budget -= 1;
                    }
                }
            }
        }
        if all_visited && !any_pending && (!any_purged || arenas_expire == PurgeExpire::Deferred) {
            self.purge_expire_cell().clear(Ordering::Release);
        }
    }
}

impl Tld {
    /// Purge due ranges in this thread's subprocess's arenas.
    pub(crate) fn collect_arenas(&self, mode: PurgeMode, scope: VisitScope) {
        self.subproc()
            .try_purge_arenas(mode, scope, self.thread_seq());
    }
}
