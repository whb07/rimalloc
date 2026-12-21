//! Arena purge scheduling, free dispatch, and collection helpers.
//!
//! These helpers keep delayed purge state and OS decommit handoff together
//! while the parent arena module retains page allocation and lifecycle logic.

use core::ops::ControlFlow;
use core::sync::atomic::Ordering;

use super::{
    ARENA_SLICE_SIZE, ArenaRef, ArenaRingIter, SliceRange, meta, size_of_slices, slices_for_size,
};
use crate::allocator::config::MIB;
use crate::allocator::heap::Subproc;
use crate::allocator::init::is_preloading;
use crate::allocator::memid::MemId;
use crate::allocator::model_trace::model_event;
use crate::allocator::options::{error_message, purge_delay};
use crate::allocator::os;
use crate::allocator::scalar::{DiagnosticError, NumaNode, PurgeDelay, PurgeExpire};
use crate::allocator::thread_heap::Tld;
use crate::allocator::tracking;
use crate::internal::alloc_debug_assert;
use crate::internal::bitmap::{BCHUNK_BITS, DrainAction};
use crate::pal::{Pal, Services as _};

impl ArenaRef {
    /// # Safety
    /// `range` must be within this arena and still allocated (clear in `slices_free`).
    unsafe fn schedule_purge<P: Pal>(self, range: SliceRange) {
        let slice_index = range.start_usize();
        let slice_count = range.count_usize();
        let is_pinned = self.memid().is_pinned();
        if is_pinned || is_preloading() || !os::can_decommit::<P>() {
            model_event!(CSched, self.as_ptr().addr(), slice_index, slice_count, 0);
            return;
        }
        let delay_ms = match purge_delay::<P>() {
            PurgeDelay::Disabled => {
                model_event!(CSched, self.as_ptr().addr(), slice_index, slice_count, 0);
                return;
            }
            PurgeDelay::Immediate => {
                // SAFETY: the live non-pinned arena and allocated in-bounds range satisfy immediate
                // purge; teardown and reuse remain excluded by the scheduling contract. The
                // committed bitmap records what was decommitted.
                let _ = unsafe { self.purge_range::<P>(range) };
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
        let _ = self.slices_purge().set_range(slice_index, slice_count);
        // Order `slices_purge` publication (both word and chunkmap bits) before
        // checking `arena_expire`, paired with `try_purge`'s `clear` + `SeqCst`
        // fence before draining `slices_purge`.
        core::sync::atomic::fence(Ordering::SeqCst);
        let arena_expire = self.purge_expire_cell();
        if arena_expire.load(Ordering::Acquire) == PurgeExpire::Unscheduled {
            let expire = PurgeExpire::schedule(P::Services::clock_now_ms(), delay_ms);
            if arena_expire.try_schedule(expire) {
                // Order `arena_expire` publication before checking/arming
                // `subproc.purge_expire`, paired with `try_purge_arenas`'s
                // pre-scan `clear` + `SeqCst` fence.
                core::sync::atomic::fence(Ordering::SeqCst);
                let subproc = self.subproc();
                let armed_subproc = subproc.purge_expire_cell().arm(expire);
                // If `subproc.purge_expire` was written, order that store too
                // before re-reading `PurgeDelay` against a concurrent
                // `Config::set_purge_delay_ms` -> `on_purge_delay_changed()`.
                // Otherwise the fence above already orders `arena_expire`
                // before the `purge_delay()` load below.
                if armed_subproc {
                    core::sync::atomic::fence(Ordering::SeqCst);
                }
                if purge_delay::<P>() != PurgeDelay::DelayedMs(delay_ms) {
                    on_purge_delay_changed::<P>();
                }
            }
        }
        model_event!(CSched, self.as_ptr().addr(), slice_index, slice_count, 2);
    }
}

/// # Safety
/// When `p` is non-null and `size` is nonzero, `p`, `size`, and `memid` must describe the same live
/// allocation returned by this allocator and not yet freed. The caller must own its free transition,
/// and any arena, subprocess, metadata, or OS allocation named by `memid` must remain initialized
/// and stable for the call.
pub(crate) unsafe fn free_slices<P: Pal>(p: *mut u8, size: usize, memid: MemId) {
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
            unsafe { os::free::<P>(p, size, memid) };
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
                error_message::<P>(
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
            unsafe { arena_ptr.schedule_purge::<P>(range) };
            // Recorded before the slices are free, so no claim is stamped first.
            model_event!(CFree, arena_ptr.as_ptr().addr(), slice_index, slice_count);

            let all_inuse = arena_ptr.slices_free().set_range(slice_index, slice_count);
            if !all_inuse {
                error_message::<P>(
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
            unsafe { meta::free::<P>(p, size, memid) };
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
    unsafe fn purge_range<P: Pal>(self, range: SliceRange) -> os::PurgeEffect {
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
            let run_p = self.slice_start::<P>(run_start).as_ptr();
            // SAFETY: `run_p..run_p + run_size` is a contiguous committed sub-run of `range`.
            let effect = unsafe { os::purge::<P>(run_p, run_size) };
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
    fn try_purge_range<P: Pal>(self, range: SliceRange) -> bool {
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
            let effect = unsafe { self.purge_range::<P>(range) };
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
    fn try_purge_visit<P: Pal>(self, range: SliceRange) -> bool {
        if self.try_purge_range::<P>(range) {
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
            any_purged |= self.try_purge_range::<P>(single);
        }
        any_purged
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PurgeOutcome {
    /// Arena is pinned, unscheduled, or had no slices to purge.
    Idle,
    /// Arena has a scheduled purge whose expiration has not elapsed yet.
    Pending(PurgeExpire),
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
    fn try_purge<P: Pal>(self, now: i64, mode: PurgeMode, ignore_deadline: bool) -> PurgeOutcome {
        if self.memid().is_pinned() {
            return PurgeOutcome::Idle;
        }

        if mode == PurgeMode::Scheduled {
            let expire = self.purge_expire_cell().load(Ordering::Acquire);
            if expire == PurgeExpire::Unscheduled {
                return PurgeOutcome::Idle;
            }
            if !ignore_deadline && expire.is_pending_at(now) {
                return PurgeOutcome::Pending(expire);
            }
        }

        let _ = self.purge_expire_cell().take();
        // Order clearing `arena_expire` before scanning `slices_purge`
        // (`chunkmap` + words), paired with `schedule_purge`'s `SeqCst` fence
        // between `slices_purge.set_range` and `arena_expire.load`.
        core::sync::atomic::fence(Ordering::SeqCst);
        let mut any_purged = false;
        let minslices = if mode == PurgeMode::Force {
            1
        } else {
            slices_for_size(os::minimal_purge_size::<P>())
        };
        let arena_slices = self.slice_count();
        let purge_map = self.slices_purge();
        if minslices <= 1 {
            let _ = purge_map.drain_set_ranges(|slice_index, slice_count| {
                if let Ok(range) = SliceRange::new(slice_index, slice_count, arena_slices) {
                    any_purged |= self.try_purge_visit::<P>(range);
                } else {
                    alloc_debug_assert!(false);
                }
                core::ops::ControlFlow::Continue(())
            });
        } else {
            let _ = purge_map.drain_aligned_ranges(minslices, |slice_index, slice_count| {
                let action = self.try_purge_run::<P>(slice_index, slice_count);
                any_purged |= action == DrainAction::Consumed;
                ControlFlow::Continue(action)
            });
        }

        if any_purged {
            PurgeOutcome::Purged
        } else {
            PurgeOutcome::Idle
        }
    }

    /// Purge a run drained from the purge bitmap. One whose claim lost a race keeps
    /// its purge bits rather than being split into single slices.
    fn try_purge_run<P: Pal>(self, start: usize, len: usize) -> DrainAction {
        let Ok(range) = SliceRange::new(start, len, self.slice_count()) else {
            alloc_debug_assert!(false);
            return DrainAction::Consumed;
        };
        if self.try_purge_range::<P>(range) {
            DrainAction::Consumed
        } else {
            DrainAction::Retain
        }
    }
}

/// Memory freed on one NUMA node stays resident until its purge is due, and the
/// threads of another node do not reuse it. Without a bound, load that moves
/// between nodes would keep its peak resident once per node.
///
/// Resident memory only grows when a claim takes slices that hold none, so that
/// is when idle memory elsewhere is given back, as much as was just taken: what
/// the purges cost stays proportional to the page faults of the growth itself.
/// Up to [`IDLE_ELSEWHERE_SLICES`] are left alone, so that small swings between
/// nodes cost neither.
pub(crate) const GROWTH_STEP_SLICES: usize = 16 * MIB / ARENA_SLICE_SIZE;
pub(crate) const IDLE_ELSEWHERE_SLICES: usize = 128 * MIB / ARENA_SLICE_SIZE;
/// Purge whole huge pages only: splitting one costs more than it returns.
const REBALANCE_RUN_SLICES: usize = super::THP_REGION_SLICES;

impl ArenaRef {
    /// Record that `range`, just claimed by the caller, was handed out.
    #[inline]
    pub(super) fn note_growth<P: Pal>(self, range: SliceRange) {
        if self.numa_node().is_any() {
            return;
        }
        // Nothing to balance while no memory is idle anywhere (always so when
        // purging is off or immediate): every thread on the arena writes the count.
        let subproc = self.subproc();
        if subproc.purge_expire_cell().load(Ordering::Relaxed) == PurgeExpire::Unscheduled {
            return;
        }
        // A free slice holds memory exactly while it is queued for a purge.
        let count = range.count_usize();
        let resident = self
            .slices_purge()
            .popcount_range(range.start_usize(), count);
        if resident < count {
            let grown = count - resident;
            let before = self.grown_slices().fetch_add(grown, Ordering::Relaxed);
            if before / GROWTH_STEP_SLICES != before.wrapping_add(grown) / GROWTH_STEP_SLICES {
                subproc.purge_idle_elsewhere::<P>(self.numa_node());
            }
        }
    }
}

impl Subproc {
    /// Purge up to [`GROWTH_STEP_SLICES`] of the idle memory on nodes other than
    /// `node`, whether due or not, as far as it exceeds the allowance.
    #[cold]
    #[inline(never)]
    fn purge_idle_elsewhere<P: Pal>(&'static self, node: NumaNode) {
        let Some(_fork_gate) = crate::internal::atomic::ForkGateGuard::try_enter::<P>() else {
            return;
        };
        let mut allowance = IDLE_ELSEWHERE_SLICES;
        let mut budget = GROWTH_STEP_SLICES;
        let count = self.arena_count(Ordering::Acquire);
        for arena in ArenaRingIter::for_subproc(self, count, 0) {
            if budget < REBALANCE_RUN_SLICES {
                break;
            }
            if arena.numa_node() == node
                || arena.memid().is_pinned()
                || arena.purge_expire_cell().load(Ordering::Relaxed) == PurgeExpire::Unscheduled
            {
                continue;
            }
            let idle = arena.slices_purge().popcount_shared(&arena.slices_free());
            let excess = idle.saturating_sub(allowance);
            allowance = allowance.saturating_sub(idle);
            let mut quota = excess.min(budget);
            budget -= quota;
            if quota < REBALANCE_RUN_SLICES {
                continue;
            }
            let _ =
                arena
                    .slices_purge()
                    .drain_aligned_ranges(REBALANCE_RUN_SLICES, |start, len| {
                        let action = arena.try_purge_run::<P>(start, len);
                        if action == DrainAction::Retain {
                            return ControlFlow::Continue(action);
                        }
                        quota = quota.saturating_sub(len);
                        if quota < REBALANCE_RUN_SLICES {
                            ControlFlow::Break(())
                        } else {
                            ControlFlow::Continue(action)
                        }
                    });
        }
    }

    /// Purge due ranges in this subprocess's arenas, within a budget unless
    /// asked to visit all of them.
    fn try_purge_arenas<P: Pal>(&'static self, mode: PurgeMode, scope: VisitScope, tseq: usize) {
        if !os::can_decommit::<P>() {
            return;
        }
        let force = mode == PurgeMode::Force;
        let visit_all = scope == VisitScope::All;
        // Common steady-state fast exit (`LocalClass::abandon`, `free_detached`,
        // `CollectMode::Normal`): when nothing is scheduled, skip `is_preloading()`,
        // option lookup, and clock reads in a single relaxed load.
        if !force
            && !visit_all
            && self.purge_expire_cell().load(Ordering::Relaxed) == PurgeExpire::Unscheduled
        {
            return;
        }
        if is_preloading() {
            return;
        }
        let (delay_ms, immediate_drain) = match purge_delay::<P>() {
            PurgeDelay::Disabled => return,
            PurgeDelay::Immediate => (0, true),
            PurgeDelay::DelayedMs(ms) => (ms, false),
        };

        // Under `Immediate`, newly freed slices purge synchronously in
        // `schedule_purge`, so nothing remains once `Unscheduled`. Under
        // `DelayedMs` on a partial pass, `Deferred` waits for a forced
        // collection (or switching to `Immediate`) without reading the clock.
        let arenas_expire = self.purge_expire_cell().load(Ordering::Acquire);
        if !force && immediate_drain && arenas_expire == PurgeExpire::Unscheduled {
            return;
        }
        let check_partial_due = !force && !immediate_drain && !visit_all;
        if check_partial_due
            && matches!(
                arenas_expire,
                PurgeExpire::Unscheduled | PurgeExpire::Deferred
            )
        {
            return;
        }
        let now_ms = if immediate_drain || (force && visit_all) {
            None
        } else {
            P::Services::clock_now_ms()
        };
        let now = now_ms.unwrap_or(0);
        if check_partial_due && !arenas_expire.is_due_at(now) {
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
        let Some(_fork_gate) = crate::internal::atomic::ForkGateGuard::try_enter::<P>() else {
            return;
        };
        let Some(_purge_guard) = PURGE_GUARD.try_lock() else {
            return;
        };

        // Clear `subproc.purge_expire` before loading `max_arena` and scanning
        // arenas on every path so a racing `schedule_purge` or
        // `on_purge_delay_changed` can re-arm it without ever being overwritten
        // by a post-scan `clear()`. Order this RMW before loading each arena's
        // `purge_expire` (paired with `schedule_purge`'s and
        // `on_purge_delay_changed`'s `SeqCst` fences between arena writes and
        // `subproc.arm`). Other threads still fast-exit via `Unscheduled` or
        // `PURGE_GUARD.is_locked()`.
        let _ = self.purge_expire_cell().take();
        core::sync::atomic::fence(Ordering::SeqCst);

        let max_arena = self.arena_count(Ordering::Acquire);
        if max_arena == 0 {
            return;
        }

        let mut purge_budget = (max_arena / 4) + 1;
        let mut visited = 0usize;
        let mut all_visited = true;
        let mut min_pending = PurgeExpire::Unscheduled;
        for arena in ArenaRingIter::for_subproc(self, max_arena, tseq) {
            visited += 1;
            match arena.try_purge::<P>(now, mode, immediate_drain) {
                PurgeOutcome::Idle => {}
                PurgeOutcome::Pending(expire) => {
                    min_pending = min_pending.min_scheduled(expire);
                }
                PurgeOutcome::Purged => {
                    if !visit_all {
                        if purge_budget <= 1 {
                            all_visited = visited >= max_arena;
                            break;
                        }
                        purge_budget -= 1;
                    }
                }
            }
        }

        // Re-arm `subproc.purge_expire` monotonically via `arm` (never clearing
        // post-scan). When all arenas were visited and none are pending, leave
        // any concurrent schedule/tighten intact; when pending arenas remain,
        // sleep until `max(min_pending, delay/10)` so we avoid wasted wakeups
        // before the earliest deadline while still batching rapid expirations.
        let throttle = || now_ms.map(|t| PurgeExpire::schedule(Some(t), (delay_ms / 10).max(1)));
        let rearm = if immediate_drain {
            if all_visited {
                PurgeExpire::Unscheduled
            } else {
                PurgeExpire::DUE_NOW
            }
        } else if !all_visited {
            if arenas_expire == PurgeExpire::DUE_NOW {
                PurgeExpire::DUE_NOW
            } else {
                throttle().unwrap_or(arenas_expire)
            }
        } else if min_pending != PurgeExpire::Unscheduled {
            throttle().map_or(min_pending, |t| min_pending.max_scheduled(t))
        } else {
            PurgeExpire::Unscheduled
        };

        if self.purge_expire_cell().arm(rearm) && rearm != PurgeExpire::DUE_NOW {
            core::sync::atomic::fence(Ordering::SeqCst);
            if purge_delay::<P>() != PurgeDelay::DelayedMs(delay_ms) {
                on_purge_delay_changed::<P>();
            }
        }
    }
}

/// Tightens already-scheduled arena and subprocess purge deadlines when
/// `PurgeDelay` is reduced or switched to immediate purging.
#[inline(never)]
pub(crate) fn on_purge_delay_changed<P: Pal>() {
    core::sync::atomic::fence(Ordering::SeqCst);
    let subproc = crate::allocator::init::current_subproc();
    let count = subproc.arena_count(Ordering::Acquire);
    if count == 0 {
        return;
    }
    let target = match purge_delay::<P>() {
        PurgeDelay::Disabled => return,
        PurgeDelay::Immediate => PurgeExpire::DUE_NOW,
        PurgeDelay::DelayedMs(ms) => match PurgeExpire::schedule(P::Services::clock_now_ms(), ms) {
            PurgeExpire::At(ms) => PurgeExpire::At(ms),
            PurgeExpire::Unscheduled | PurgeExpire::Deferred => return,
        },
    };
    let mut any_tightened = false;
    for arena in ArenaRingIter::for_subproc(subproc, count, 0) {
        any_tightened |= arena.purge_expire_cell().try_tighten(target);
    }
    if any_tightened {
        // Order tightened arena deadlines before reading/arming
        // `subproc.purge_expire`, paired with `try_purge_arenas`'s pre-scan
        // `take()` + `SeqCst` fence before reading each arena's deadline.
        core::sync::atomic::fence(Ordering::SeqCst);
        let _ = subproc.purge_expire_cell().arm(target);
    } else {
        let _ = subproc.purge_expire_cell().try_tighten(target);
    }
}

impl Tld {
    /// Purge due ranges in this thread's subprocess's arenas.
    pub(crate) fn collect_arenas<P: Pal>(&self, mode: PurgeMode, scope: VisitScope) {
        self.subproc()
            .try_purge_arenas::<P>(mode, scope, self.thread_seq());
    }
}

#[cfg(test)]
mod tests {
    use core::mem::MaybeUninit;
    use core::ptr::{self, NonNull};

    use super::*;
    use crate::allocator::arena::Arena;
    use crate::allocator::options::{OptionId, OptionOverrides};
    use crate::allocator::scalar::AtomicPurgeExpire;
    use crate::internal::bitmap::{TestBinnedBitmap, TestBitmap};
    use crate::pal::ActivePal as P;

    fn with_purge_fixture(test: impl FnOnce(ArenaRef)) {
        let mut free_storage = TestBinnedBitmap::<1>::zeroed();
        let mut committed_storage = TestBitmap::<1>::zeroed();
        let mut purge_storage = TestBitmap::<1>::zeroed();
        let _ = free_storage.init(64);
        let _ = committed_storage.init(64);
        let _ = purge_storage.init(64);
        let free_ptr = free_storage.as_mut_ptr();
        let committed_ptr = committed_storage.as_mut_ptr();
        let purge_ptr = purge_storage.as_mut_ptr();
        // SAFETY: stack bitmaps and arena header stay live throughout `test`, and
        // `slices_committed` remains all clear so `purge_range` never touches OS memory.
        unsafe {
            let mut arena = MaybeUninit::<Arena>::zeroed();
            let arena_raw = arena.as_mut_ptr();
            ptr::addr_of_mut!((*arena_raw).memid).write(MemId::None);
            ptr::addr_of_mut!((*arena_raw).slice_count).write(64);
            ptr::addr_of_mut!((*arena_raw).purge_expire).write(AtomicPurgeExpire::unscheduled());
            ptr::addr_of_mut!((*arena_raw).slices_free).write(NonNull::new(free_ptr));
            ptr::addr_of_mut!((*arena_raw).slices_committed).write(NonNull::new(committed_ptr));
            ptr::addr_of_mut!((*arena_raw).slices_purge).write(NonNull::new(purge_ptr));
            let arena = ArenaRef::from_published(NonNull::new_unchecked(arena_raw));
            test(arena);
        }
    }

    #[test]
    fn contended_aligned_purge_retains_purge_bits_without_splitting() {
        let mut options = OptionOverrides::lock::<P>();
        // 2 MiB = 32 slices; forces aligned stride 32.
        options.set::<P>(
            OptionId::MinimalPurgeSize,
            (2 * crate::allocator::config::MIB) as i64,
        );
        with_purge_fixture(|arena| {
            // Queue slices [0..32), with slice 0 still allocated (clear in `slices_free`)
            // and slices [1..32) free.
            arena.slices_purge().set_range(0, 32);
            arena.slices_free().set_range(1, 31);
            assert!(arena.purge_expire_cell().try_schedule(PurgeExpire::At(1)));

            // Scheduled purge must not split [1..32) into single-slice purges and must
            // retain all 32 purge bits for when slice 0 is freed.
            assert_eq!(
                arena.try_purge::<P>(10, PurgeMode::Scheduled, false),
                PurgeOutcome::Idle
            );
            assert!(arena.slices_purge().all_set(0, 32));

            // Once slice 0 is freed and rescheduled, the whole 2 MiB run purges cleanly.
            arena.slices_free().set_range(0, 1);
            assert!(arena.purge_expire_cell().try_schedule(PurgeExpire::At(11)));
            assert_eq!(
                arena.try_purge::<P>(20, PurgeMode::Scheduled, false),
                PurgeOutcome::Purged
            );
            assert!(arena.slices_purge().all_clear(0, 32));
        });
    }

    #[test]
    fn force_purge_and_immediate_drain_clear_sub_stride_queued_slices() {
        let mut options = OptionOverrides::lock::<P>();
        // 192 KiB = 3 slices, normalized to power-of-two stride 4 (256 KiB).
        options.set::<P>(
            OptionId::MinimalPurgeSize,
            (192 * crate::allocator::config::KIB) as i64,
        );
        with_purge_fixture(|arena| {
            arena.slices_free().set_range(0, 3);
            arena.slices_purge().set_range(0, 3);
            assert!(arena.purge_expire_cell().try_schedule(PurgeExpire::At(1)));

            // Scheduled purge leaves the 3-slice sub-stride run queued.
            assert_eq!(
                arena.try_purge::<P>(10, PurgeMode::Scheduled, false),
                PurgeOutcome::Idle
            );
            assert!(arena.slices_purge().all_set(0, 3));

            // Forced purge uses `minslices = 1` and drains it even after deadline cleared.
            assert_eq!(
                arena.try_purge::<P>(10, PurgeMode::Force, false),
                PurgeOutcome::Purged
            );
            assert!(arena.slices_purge().all_clear(0, 3));

            // Switching to immediate purge (`ignore_deadline = true`) drains a
            // pending future deadline while still honoring `minslices` alignment
            // (4 slices for 192 KiB normalized to stride 4).
            arena.slices_free().set_range(0, 4);
            arena.slices_purge().set_range(0, 4);
            assert!(
                arena
                    .purge_expire_cell()
                    .try_schedule(PurgeExpire::At(10_000))
            );
            assert_eq!(
                arena.try_purge::<P>(10, PurgeMode::Scheduled, false),
                PurgeOutcome::Pending(PurgeExpire::At(10_000))
            );
            assert_eq!(
                arena.try_purge::<P>(10, PurgeMode::Scheduled, true),
                PurgeOutcome::Purged
            );
            assert!(arena.slices_purge().all_clear(0, 4));
        });
    }
}
