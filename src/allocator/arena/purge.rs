//! Arena purge scheduling, free dispatch, and collection helpers.
//!
//! These helpers keep delayed purge state and OS decommit handoff together
//! while the parent arena module retains page allocation and lifecycle logic.

use core::sync::atomic::Ordering;

use super::{
    ARENA_SLICE_SIZE, ArenaPtr, ArenaRingIter, SliceRange, meta, size_of_slices, slices_for_size,
};
use crate::allocator::heap::SubprocPtr;
use crate::allocator::init::is_preloading;
use crate::allocator::memid::MemId;
use crate::allocator::model_trace::model_event;
use crate::allocator::options::{arena_purge_delay, error_message};
use crate::allocator::os;
use crate::allocator::scalar::{DiagnosticError, PurgeDelay, PurgeExpire};
use crate::allocator::thread_heap::TldPtr;
use crate::allocator::tracking;
use crate::internal::alloc_debug_assert;
use crate::internal::bitmap::BCHUNK_BITS;

impl ArenaPtr {
    /// # Safety
    /// `self` must identify live initialized arena metadata whose slice/free/purge bitmaps cover
    /// `range`. The range must still be allocated (clear in `slices_free`), the arena's subprocess and
    /// expiration fields must remain live, and teardown must not race this atomic publication.
    unsafe fn schedule_purge(self, range: SliceRange) {
        let slice_index = range.start_usize();
        let slice_count = range.count_usize();
        // SAFETY: the typed arena remains live during scheduling, so its initialized
        // immutable allocation policy may be read before any purge bitmap mutation.
        let is_pinned = unsafe { self.memid().is_pinned() };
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
        // SAFETY: the initialized free bitmap covers `range`; scheduling begins while its allocated
        // slices remain clear under the caller-owned arena transition.
        alloc_debug_assert!(unsafe { self.slices_free().all_clear(slice_index, slice_count) });
        // Without a monotonic clock, keep slices queued in `slices_purge` with
        // `PurgeExpire::Deferred` so steady-state frees do not synchronously thrash
        // `os_decommit`/`os_commit`; explicit `collect(true)` (`force = true`)
        // purges every queued slice immediately.
        let expire = PurgeExpire::schedule(crate::pal::clock_now_ms(), delay_ms);
        // SAFETY: the arena expiration field is aligned, initialized, and live; this atomic CAS
        // publishes the first delayed expiration.
        if unsafe { self.purge_expire_cell().try_schedule(expire) } {
            // SAFETY: the live arena metadata names its live subprocess under the no-teardown contract.
            let subproc = unsafe { self.subproc() };
            // SAFETY: the subprocess expiration field is aligned and initialized; this atomic update
            // publishes the arena's first expiration through the shared scheduling protocol.
            let _ = unsafe { subproc.purge_expire_cell().try_schedule(expire) };
        }
        // SAFETY: the initialized purge bitmap covers `range`; this atomic set publishes exactly the
        // scheduled slices while teardown is excluded.
        let _ = unsafe { self.slices_purge() }.set_range(slice_index, slice_count);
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
            // SAFETY: the arena memid resolves live initialized metadata, whose stable
            // `slice_count` bounds every valid allocation range.
            let arena_slice_count = unsafe { arena_ptr.slice_count().get() as usize };
            alloc_debug_assert!(size.is_multiple_of(ARENA_SLICE_SIZE));
            alloc_debug_assert!(slice_count * ARENA_SLICE_SIZE == size);
            alloc_debug_assert!(slice_end <= arena_slice_count);
            // SAFETY: the decoded arena and range remain live; this reads only the initialized,
            // stable information-slice boundary.
            alloc_debug_assert!(unsafe { arena_ptr.range_is_after_info_slices(range) });
            // SAFETY: the decoded arena remains live; this reads its stable information-slice
            // boundary solely to reject an invalid range before mutation.
            if !unsafe { arena_ptr.range_is_after_info_slices(range) }
                || slice_end > arena_slice_count
            {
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

            // SAFETY: the initialized free bitmap covers the validated range, and the caller owns
            // this atomic free publication.
            let all_inuse = unsafe { arena_ptr.slices_free() }.set_range(slice_index, slice_count);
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

impl ArenaPtr {
    #[inline(never)]
    /// # Safety
    /// `self` must identify a live initialized non-pinned arena whose free and committed bitmaps cover
    /// `range`. The range must remain claimed/clear in `slices_free`; its backing and optional commit
    /// callback state must remain valid, stable, and non-unwinding through the synchronous OS purge.
    ///
    /// Returns `Decommitted` when no slice of `range` is committed afterwards.
    unsafe fn purge_range(self, range: SliceRange) -> os::PurgeEffect {
        let slice_index = range.start_usize();
        let slice_count = range.count_usize();
        #[cfg(debug_assertions)]
        // SAFETY: the contract guarantees live non-pinned arena metadata and cleared free bits across
        // `range`.
        unsafe {
            alloc_debug_assert!(!self.memid().is_pinned());
            alloc_debug_assert!(self.slices_free().all_clear(slice_index, slice_count));
        }

        let slices_committed = unsafe { self.slices_committed() };
        let already_committed = slices_committed.popcount_range(slice_index, slice_count);
        if already_committed == 0 {
            return os::PurgeEffect::Decommitted;
        }

        let purge_run = |run_start: usize, run_len: usize| -> os::PurgeEffect {
            let run_size = size_of_slices(run_len);
            // SAFETY: `run_start..run_start + run_len` lies within `range`.
            let run_p = unsafe { self.slice_start(run_start).as_ptr() };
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

    /// # Safety
    /// `self` must identify a live initialized arena whose free, purge, and committed bitmaps cover
    /// `range`. The range must be scheduled and free, its backing/callback state must satisfy
    /// `ArenaPtr::purge_range`, and arena teardown must not race. Concurrent allocation attempts are allowed:
    /// a successful free-bitmap claim gives this call exclusive range ownership until restoration.
    ///
    /// Returns whether it claimed the range: `false` means an allocation holds part of it.
    unsafe fn try_purge_range(self, range: SliceRange) -> bool {
        let slice_index = range.start_usize();
        let slice_count = range.count_usize();
        alloc_debug_assert!(slice_count < BCHUNK_BITS);
        // SAFETY: the initialized free bitmap covers `range`; this conditional atomic clear claims the
        // otherwise-free run exclusively for the purge attempt.
        let slices_free = unsafe { self.slices_free() };
        if slices_free.try_clear_in_chunk(slice_index, slice_count) {
            model_event!(CPClaim, self.as_ptr().addr(), slice_index, slice_count);
            // SAFETY: the successful clear makes the range exclusively claimed, and the contract keeps
            // its arena backing, bitmaps, and callback state valid through purge.
            let effect = unsafe { self.purge_range(range) };
            alloc_debug_assert!(
                effect == os::PurgeEffect::StillCommitted
                    // SAFETY: the initialized committed bitmap covers the exclusively claimed range;
                    // this reads the required post-decommit state before restoring its free bits.
                    || unsafe { self.slices_committed().all_clear(slice_index, slice_count) }
            );
            model_event!(CPFree, self.as_ptr().addr(), slice_index, slice_count);
            // SAFETY: this restores exactly the free bits atomically claimed above before releasing the
            // purge attempt.
            slices_free.set_range(slice_index, slice_count);
            true
        } else {
            false
        }
    }

    /// # Safety
    /// `self` and every subrange of `range` must satisfy `ArenaPtr::try_purge_range`.
    unsafe fn try_purge_visit(self, range: SliceRange) -> bool {
        // SAFETY: the caller supplies the live arena/bitmap/backing epoch for the complete range.
        if unsafe { self.try_purge_range(range) } {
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
            // SAFETY: `single` is an in-bounds subrange and inherits the caller's live arena,
            // backing, bitmap, and no-teardown guarantees.
            any_purged |= unsafe { self.try_purge_range(single) };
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

impl ArenaPtr {
    /// # Safety
    /// `self` must identify live initialized arena/subprocess metadata with initialized expiration and
    /// purge bitmaps. Scheduled ranges, their backing, and optional callback state must remain valid
    /// through synchronous visitation; teardown/backing or callback invalidation must not race, and
    /// callbacks must not unwind. Concurrent allocation attempts are serialized by free-bitmap claims.
    unsafe fn try_purge(self, now: i64, mode: PurgeMode) -> PurgeOutcome {
        // SAFETY: the contract keeps initialized arena policy metadata live and readable.
        if unsafe { self.memid().is_pinned() } {
            return PurgeOutcome::Idle;
        }

        // SAFETY: the contract keeps the aligned initialized expiration atomic live; this relaxed load
        // is the scheduling-policy snapshot.
        let expire = unsafe { self.purge_expire_cell().load(Ordering::Relaxed) };
        if mode == PurgeMode::Scheduled {
            if expire == PurgeExpire::Unscheduled {
                return PurgeOutcome::Idle;
            }
            if expire.is_pending_at(now) {
                return PurgeOutcome::Pending;
            }
        }

        // SAFETY: the aligned live expiration field is cleared atomically before scheduled ranges are
        // visited.
        unsafe { self.purge_expire_cell().clear(Ordering::Release) };
        let mut any_purged = false;
        // SAFETY: OS purge configuration is initialized and stable during arena collection.
        let minslices = slices_for_size(os::minimal_purge_size());
        let arena_slices = unsafe { self.slice_count() };
        // SAFETY: the initialized purge bitmap belongs to this live arena; visitation is synchronous,
        // and `any_purged`, arena backing, and callback state remain valid throughout.
        let purge_map = unsafe { self.slices_purge() };
        let _ = purge_map.drain_aligned_ranges(minslices, |slice_index, slice_count| {
            if let Ok(range) = SliceRange::new(slice_index, slice_count, arena_slices) {
                any_purged |= unsafe { self.try_purge_visit(range) };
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

impl SubprocPtr {
    /// # Safety
    /// `self` must identify live initialized subprocess metadata, including its arena registry and
    /// expiration atomic. Registered arenas and their backing must remain live during guarded
    /// visitation; registry teardown/destruction must not race, and `tseq` must be its valid seed.
    unsafe fn try_purge_arenas(self, mode: PurgeMode, scope: VisitScope, tseq: usize) {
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
        // SAFETY: the contract keeps the aligned initialized subprocess expiration field live; acquire
        // observes its expiration publication. Purge bitmap traversal uses its own atomic protocol.
        let arenas_expire = unsafe { self.purge_expire_cell().load(Ordering::Acquire) };
        if !visit_all && !force && !arenas_expire.is_due_at(now) {
            return;
        }

        // SAFETY: the live subprocess registry remains initialized and stable; this typed count reads
        // its current bounded high-water mark.
        let max_arena = unsafe { self.arena_count(Ordering::Relaxed) };
        if max_arena == 0 {
            return;
        }

        let Some(_fork_gate) = crate::internal::atomic::ForkGateGuard::try_enter() else {
            return;
        };
        static PURGE_GUARD: crate::internal::atomic::AtomicTryLock =
            crate::internal::atomic::AtomicTryLock::new();
        let Some(_purge_guard) = PURGE_GUARD.try_lock() else {
            return;
        };

        if let PurgeExpire::At(ms) = arenas_expire
            && ms > now
        {
            // SAFETY: the subprocess expiration field stays live; the purge guard serializes this
            // policy update and release publishes the shortened delay.
            unsafe {
                self.purge_expire_cell().set_deadline(
                    PurgeExpire::from_raw(now.saturating_add(delay_ms / 10)),
                    Ordering::Release,
                );
            }
        }
        let mut purge_budget = (max_arena / 4) + 1;
        let mut all_visited = true;
        let mut any_purged = false;
        let mut any_pending = false;
        for arena in unsafe { ArenaRingIter::for_subproc(self, max_arena, tseq) } {
            // SAFETY: the registry entry is live under the subprocess/guard contract; its
            // purge bitmap, backing, and callback state remain stable for this visit.
            match unsafe { arena.try_purge(now, mode) } {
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
            // SAFETY: the aligned live subprocess expiration field is cleared atomically once no
            // arena has remaining pending work (including resetting the clockless `Deferred`
            // sentinel after a complete forced drain so subsequent scheduled purges can publish).
            unsafe { self.purge_expire_cell().clear(Ordering::Release) };
        }
    }
}

impl TldPtr {
    /// # Safety
    /// `self` must identify live initialized current-thread TLD metadata. Its
    /// subprocess association/registry and thread sequence must remain stable;
    /// teardown or arena destruction/relink must not race this synchronous
    /// collection.
    pub(crate) unsafe fn collect_arenas(self, mode: PurgeMode, scope: VisitScope) {
        // SAFETY: the wrapper contract keeps TLD fields readable and its associated subprocess live;
        // the extracted association and sequence satisfy the synchronous guarded traversal.
        unsafe {
            self.subproc()
                .unwrap_unchecked()
                .try_purge_arenas(mode, scope, self.thread_seq())
        };
    }
}
