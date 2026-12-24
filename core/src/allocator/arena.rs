//! Arena management

use core::marker::PhantomData;
use core::mem::{ManuallyDrop, size_of};
use core::num::NonZeroUsize;
use core::ops::ControlFlow;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::allocator::block::ThreadFreeWord;
use crate::allocator::config::{
    ARENA_MAX_SIZE, ARENA_MIN_OBJ_SIZE, BIN_COUNT, MAX_ARENAS, MIB, PAGE_ALIGN,
    PAGE_MAX_OVERALLOC_ALIGN, PAGE_MAX_START_BLOCK_ALIGN2, PAGE_MIN_COMMIT_SIZE,
};
use crate::allocator::heap::{HeapRef, Subproc};
use crate::allocator::init::is_preloading;
use crate::allocator::layout::{LayoutRequest, Zeroed};
use crate::allocator::memid::{CommittedBytes, InitiallyZero, MemId, ReservedBytes};
use crate::allocator::model_trace::model_event;
use crate::allocator::options::{self, error_message};
use crate::allocator::os::{self, OsAllocation};
use crate::allocator::page::{
    Abandoned, AbandonedDisposition, AllFreePage, DestroyedPage, DetachedPage, HeldPage,
    LARGE_MAX_OBJ_SIZE, LARGE_PAGE_SIZE, MEDIUM_MAX_OBJ_SIZE, MEDIUM_PAGE_SIZE, OwnedAbandonedPage,
    PAGE_OSPAGE_BLOCK_ALIGN2, Page, PageAbandonOutcome, PageHandle, PagePtr, Published,
    SMALL_MAX_OBJ_SIZE, SMALL_PAGE_SIZE, Uninit, Unpublished, bin_from_block_size,
};
use crate::allocator::page_map;
use crate::allocator::ptr::ptr_is_aligned;
use crate::allocator::scalar::{
    Alignment, ArenaIndex, BlockSize, DiagnosticError, NumaNode, PageCapacity, ReservedBlockCount,
    SliceCount,
};
use crate::allocator::thread_heap::{HeapToken, ThreadHeapLocal, ThreadScope};
use crate::allocator::tracking;
use crate::internal::atomic::ForkGateGuard;
use crate::internal::{DEBUG_MODE, align_up, alloc_debug_assert, mem_is_zero};
use crate::pal::{HugePageOps, Memory as _, Pal};

pub use crate::allocator::config::{
    ARENA_BCHUNK_BITS, ARENA_BIN_COUNT, ARENA_MAX_CHUNK_OBJ_SIZE, ARENA_MIN_SIZE,
    ARENA_SLICE_ALIGN, ARENA_SLICE_SHIFT, ARENA_SLICE_SIZE, META_PAGE_SIZE,
    PAGE_BLOCK_START_MAX_OFFSET, size_of_slices, slices_for_size,
};

const fn page_slice_count(page_size: usize) -> SliceCount {
    let slices = slices_for_size(page_size);
    assert!(slices > 0 && slices <= u32::MAX as usize);
    match SliceCount::from_usize(slices) {
        Some(count) => count,
        None => unreachable!(),
    }
}

const SMALL_PAGE_SLICE_COUNT: SliceCount = page_slice_count(SMALL_PAGE_SIZE);
const MEDIUM_PAGE_SLICE_COUNT: SliceCount = page_slice_count(MEDIUM_PAGE_SIZE);
const LARGE_PAGE_SLICE_COUNT: SliceCount = page_slice_count(LARGE_PAGE_SIZE);

mod abandoned;
pub(crate) mod meta;
mod metadata;
pub(crate) mod model;
pub(crate) mod os_memory;
mod purge;

pub use metadata::max_slice_count;
#[cfg(test)]
pub(crate) use model::set_slice_count_for_test;
pub(crate) use model::{
    AllowPinned, Arena, ArenaAllocation, ArenaPages, ArenaPagesRef, ArenaRef, MatchNuma,
    PageArenaMembership, SliceRange, arena_matches_request,
};
use os_memory::{ARENA_RESERVE_MAX_COUNT, ArenaOsAllocRequest, arena_os_alloc_aligned};
pub(crate) use os_memory::{can_manage_region_span, has_arena_slot_available, manage_os_memory};
pub use os_memory::{eager_commit_enabled, reserve_os_memory};
#[cfg(all(test, not(miri)))]
pub(crate) use purge::{GROWTH_STEP_SLICES, IDLE_ELSEWHERE_SLICES};
pub(crate) use purge::{PurgeMode, VisitScope, free_slices, on_purge_delay_changed};

fn clamp_arena_max_object_size(bytes: usize) -> usize {
    let max_limit = ARENA_MAX_SIZE - ARENA_SLICE_SIZE;
    let aligned = align_up(bytes.min(max_limit), ARENA_SLICE_SIZE);
    aligned.clamp(ARENA_MIN_OBJ_SIZE, max_limit)
}

#[inline]
pub(crate) fn arena_max_object_size() -> usize {
    clamp_arena_max_object_size(options::arena_max_object_size())
}

/// Whether a page for blocks of `size` bytes may come from an arena. Without a
/// page allocator there is nowhere else for it to come from.
#[inline]
fn fits_arena<P: Pal>(size: usize) -> bool {
    !P::Memory::SOURCE.has_os_alloc() || size <= arena_max_object_size()
}

pub(crate) fn set_arena_max_object_size<P: Pal>(bytes: usize) {
    let clamped = clamp_arena_max_object_size(bytes);
    options::OptionId::ArenaMaxObjectSize.set::<P>(clamped as i64);
}

/// Exclusive claim on a range cleared from an arena's free-slice bitmap.
///
/// Dropping an unpublished claim atomically returns the range to the free
/// bitmap. Dirty and committed state are deliberately not rolled back, matching
/// the allocator's existing failed-commit semantics.
struct ClaimedArenaSlices {
    allocation: ArenaAllocation,
}

impl ClaimedArenaSlices {
    /// Claim `slice_count` free slices of `arena`. Dropping the claim gives them
    /// back; [`Self::publish`] keeps them.
    fn try_claim(arena: ArenaRef, slice_count: SliceCount, tseq: usize) -> Option<Self> {
        let count = slice_count.get() as usize;
        let slices_free = arena.slices_free();
        let start = slices_free.try_find_and_clear(tseq, count)?;

        let arena_slices = arena.slice_count();
        let Ok(range) = SliceRange::new(start, count, arena_slices) else {
            alloc_debug_assert!(false);
            // The successful bitmap claim above owns this exact range,
            // so failure to represent it must return those bits before exit.
            slices_free.set_range(start, count);
            return None;
        };
        let memid = arena.create_memid(range);
        Some(Self {
            allocation: ArenaAllocation::new(arena, range, memid),
        })
    }

    #[inline(always)]
    fn arena(&self) -> ArenaRef {
        self.allocation.arena()
    }

    #[inline(always)]
    fn range(&self) -> SliceRange {
        self.allocation.range()
    }

    #[inline(always)]
    fn memid(&self) -> MemId {
        self.allocation.memid()
    }

    #[inline(always)]
    fn memid_mut(&mut self) -> &mut MemId {
        self.allocation.memid_mut()
    }

    #[inline(always)]
    fn publish(self) -> ArenaAllocation {
        let claim = core::mem::ManuallyDrop::new(self);
        claim.allocation
    }
}

impl Drop for ClaimedArenaSlices {
    fn drop(&mut self) {
        let range = self.range();
        self.arena()
            .slices_free()
            .set_range(range.start_usize(), range.count_usize());
    }
}

struct PendingFreshPage<'a, P: Pal> {
    start: NonNull<u8>,
    alloc_size: usize,
    memid: MemId,
    heap_page_bit: Option<(ArenaPagesRef<'a>, usize)>,
    separate_page_meta: Option<PagePtr>,
    partial_commit: usize,
    _pal: PhantomData<P>,
}

impl<'a, P: Pal> PendingFreshPage<'a, P> {
    /// # Safety
    ///
    /// `start` must be a live allocation described by `alloc_size` and `memid`,
    /// which this transaction now owns: dropping it frees the allocation.
    unsafe fn new(start: NonNull<u8>, alloc_size: usize, memid: MemId) -> Self {
        Self {
            start,
            alloc_size,
            memid,
            heap_page_bit: None,
            separate_page_meta: None,
            partial_commit: 0,
            _pal: PhantomData,
        }
    }

    #[inline(always)]
    fn start(&self) -> *mut u8 {
        self.start.as_ptr()
    }

    #[inline(always)]
    fn memid(&self) -> MemId {
        self.memid
    }

    #[inline(always)]
    fn set_initially_zero(&mut self, initially_zero: bool) {
        self.memid.set_initially_zero(initially_zero);
    }

    /// Set the page's start bit in its heap's page table for its arena. The
    /// transaction holds the page's slices, so no other page of the heap
    /// starts there; rollback clears the bit again.
    fn install_heap_page_bit(&mut self, table: ArenaPagesRef<'a>) -> bool {
        let Some(a) = self.memid.as_arena() else {
            alloc_debug_assert!(false);
            return false;
        };
        let index = a.range().start_usize();
        if a.arena() != table.arena() || !table.pages().set_bit(index) {
            alloc_debug_assert!(false);
            return false;
        }
        self.heap_page_bit = Some((table, index));
        true
    }

    /// The metadata slot of an arena page: the slot of its first slice, which
    /// the transaction holds with the slices. Zeroed here, and again on
    /// rollback.
    fn claim_separate_page_meta(&mut self) -> Option<PagePtr> {
        let a = self.memid.as_arena()?;
        let page = a.arena().page_at_slice::<P>(a.range().start_usize());
        // SAFETY: an unused slot is zero, or kept from a released page whose
        // block size was cleared.
        alloc_debug_assert!(unsafe { page.block_size_raw() } == 0);
        // SAFETY: the slot belongs to the slices this transaction holds; no
        // other thread reads or writes it before the page is registered.
        unsafe { crate::pal::memset_fast::<P>(page.as_ptr().cast::<u8>(), 0, size_of::<Page>()) };
        self.separate_page_meta = Some(page);
        Some(page)
    }

    /// Commit the first `size` bytes of an arena page's slices.
    fn commit_prefix(&mut self, size: CommittedBytes) -> Option<()> {
        let a = self.memid.as_arena()?;
        if size.get() > self.alloc_size {
            alloc_debug_assert!(false);
            return None;
        }
        let start = a.arena().slice_start::<P>(a.range().start_usize()).as_ptr();
        // SAFETY: the bytes are the start of the slices this transaction holds.
        unsafe { os::commit::<P>(start, size.get()) }.ok()?;
        self.partial_commit = size.get();
        Some(())
    }

    /// # Safety
    /// The pending page metadata and ownership word must be fully initialized,
    /// and the page-map lifecycle must remain initialized through registration.
    unsafe fn register(self, page: HeldPage<'_>) -> Option<RegisteredFreshPage<'a, P>> {
        if unsafe { page.live().register_in_page_map::<P>() } {
            Some(RegisteredFreshPage {
                _pending: self,
                page: page.ptr(),
            })
        } else {
            None
        }
    }
}

#[cfg(test)]
impl<'a, P: Pal> PendingFreshPage<'a, P> {
    /// Set a page bit in `table` as if this transaction held slice `index`.
    fn set_heap_page_bit_for_test(&mut self, table: ArenaPagesRef<'a>, index: usize) {
        assert!(table.pages().set_bit(index));
        self.heap_page_bit = Some((table, index));
    }

    #[cfg(not(miri))]
    fn set_separate_page_meta_for_test(&mut self, page: PagePtr) {
        self.separate_page_meta = Some(page);
    }

    fn set_partial_commit_for_test(&mut self, committed: usize) {
        self.partial_commit = committed;
    }
}

/// Rollback: release everything the transaction still holds.
impl<P: Pal> Drop for PendingFreshPage<'_, P> {
    #[cold]
    #[inline(never)]
    fn drop(&mut self) {
        if let Some((table, index)) = self.heap_page_bit {
            table.pages().clear_bit(index);
        }
        model_event!(@record_release self.memid, self.partial_commit);
        if self.partial_commit > 0
            && let Some(arena_memid) = self.memid.as_arena()
        {
            // SAFETY: the transaction holds the range and gives it up below.
            unsafe {
                arena_memid
                    .arena()
                    .reconcile_partial_commit(arena_memid.range(), self.partial_commit);
            }
        }
        if let Some(page) = self.separate_page_meta {
            // SAFETY: the slot belongs to the slices the transaction holds.
            unsafe {
                crate::pal::memset_fast::<P>(page.as_ptr().cast::<u8>(), 0, size_of::<Page>())
            };
        }
        // SAFETY: the transaction owns this allocation and its memid, and
        // nothing uses either after this.
        unsafe { free_slices::<P>(self.start(), self.alloc_size, self.memid()) };
    }
}

struct RegisteredFreshPage<'a, P: Pal> {
    _pending: PendingFreshPage<'a, P>,
    page: PagePtr,
}

impl<P: Pal> RegisteredFreshPage<'_, P> {
    #[inline(always)]
    fn publish(self) -> PageHandle<Uninit> {
        let registered = ManuallyDrop::new(self);
        // SAFETY: registration publishes fully prepared page metadata, while
        // this consuming boundary retains exclusive initialization ownership.
        unsafe { PageHandle::<Uninit>::new_unchecked(registered.page) }
    }
}

impl ArenaRef {
    /// Publish whole committed slices back into `slices_committed` and release
    /// any sub-slice committed tail from subprocess stats.
    ///
    /// # Safety
    /// The caller must exclusively own `range`'s release transition.
    unsafe fn reconcile_partial_commit(self, range: SliceRange, committed_bytes: usize) {
        let full_slices = committed_bytes / ARENA_SLICE_SIZE;
        alloc_debug_assert!(range.count_usize() >= full_slices);
        if full_slices > 0 {
            let _ = self
                .slices_committed()
                .set_range(range.start_usize(), full_slices);
        }
        let extra = committed_bytes % ARENA_SLICE_SIZE;
        if extra > 0 {
            self.subproc().stats().committed.decrease(extra);
        }
    }
}

impl<P: Pal> Drop for RegisteredFreshPage<'_, P> {
    fn drop(&mut self) {
        // SAFETY: construction proves this exact page is registered; the
        // pending allocation remains live until its field drops afterward.
        unsafe { self.page.as_live().unregister_from_page_map::<P>() };
    }
}

impl ArenaRef {
    /// Claim `slice_count` slices of this arena and set them up as asked.
    /// Concurrent attempts are decided by the free bitmap: everything done to
    /// the range here is done while this call holds its claim.
    fn try_alloc_at<P: Pal>(
        self,
        slice_count: SliceCount,
        commit: bool,
        tseq: usize,
    ) -> Option<(NonNull<u8>, ArenaAllocation)> {
        // A fork must not land between the claim and its dirty bits: the child
        // could then copy the free and dirty bitmaps from before this claim and
        // the slices from after its owner wrote to them, and hand the slices out
        // as never-used, zeroed memory.
        let _fork_gate = ForkGateGuard::enter::<P>();
        let mut claim = ClaimedArenaSlices::try_claim(self, slice_count, tseq)?;
        // SAFETY (every `unsafe` block below): each acts on the slices `claim`
        // holds. They lie in this arena's backing, and until the claim is
        // published or dropped nothing else commits, decommits or hands them out.
        let slice_count = slice_count.get() as usize;
        let range = claim.range();
        let slice_index = range.start_usize();
        model_event!(
            CClaim,
            self.as_ptr().addr(),
            slice_index,
            slice_count,
            commit
        );

        let p = self.slice_start::<P>(slice_index).as_non_null();
        // Where the OS overcommits, an eagerly committed arena's memory is not counted as committed
        // when it is reserved: a committed slice is counted the first time it is handed out, here.
        // (A slice that is not committed is counted when it is committed, below.) This has to be
        // read before the dirty bits are set. Other arenas were counted in full when reserved; see
        // `os::charged_on_first_use`.
        let slices_committed = self.slices_committed();
        let slices_dirty = self.slices_dirty();
        let arena_memid = self.memid();
        let initially_zero = arena_memid.initially_zero();
        let already_committed = slices_committed.popcount_range(slice_index, slice_count);
        // Dirty bits are kept only in an arena that started zeroed, and are
        // only ever set; nothing else sets them in a claimed range.
        let already_dirty = if initially_zero {
            slices_dirty.popcount_range(slice_index, slice_count)
        } else {
            0
        };
        let mut first_use_of_committed = 0usize;
        if already_committed > 0 && os::charged_on_first_use(arena_memid) {
            if already_committed == slice_count {
                first_use_of_committed = slice_count - already_dirty;
            } else {
                let _ = slices_committed.for_each_run(
                    slice_index,
                    slice_count,
                    true,
                    |run_start, run_len| {
                        first_use_of_committed +=
                            run_len - slices_dirty.popcount_range(run_start, run_len);
                        core::ops::ControlFlow::Continue(())
                    },
                );
            }
        }
        let mark_dirty = |claim: &mut ClaimedArenaSlices| {
            if initially_zero {
                // A slice is still zero exactly when it was never dirty, i.e. when
                // marking it dirty now finds its bit clear. A range that is all
                // dirty already stays so; setting its bits would change nothing.
                let never_dirty =
                    already_dirty < slice_count && slices_dirty.set_range(slice_index, slice_count);
                claim.memid_mut().set_initially_zero(never_dirty);
            }
        };
        let commit_run = |run_start: usize, run_len: usize| -> Option<InitiallyZero> {
            alloc_debug_assert!(SliceRange::new(run_start, run_len, self.slice_count()).is_ok());
            // The run lies in the claimed range (see above).
            let start = self.slice_start::<P>(run_start).as_ptr();
            let is_zero = unsafe { os::commit::<P>(start, size_of_slices(run_len)) }.ok()?;
            let _ = slices_committed.set_range(run_start, run_len);
            model_event!(CRun, self.as_ptr().addr(), run_start, run_len, 0, is_zero.0);
            Some(is_zero)
        };
        let charge_first_use = || {
            if first_use_of_committed > 0 {
                self.subproc()
                    .stats()
                    .committed
                    .increase(size_of_slices(first_use_of_committed));
            }
        };
        let commit_uncommitted_runs = || -> bool {
            slices_committed
                .for_each_run(slice_index, slice_count, false, |run_start, run_len| {
                    if commit_run(run_start, run_len).is_some() {
                        if initially_zero {
                            // Record the freshly committed sub-run as dirty so a
                            // later sub-run failure cannot leave it charged in
                            // `stats.committed` yet uncharged in `slices_dirty`.
                            let _ = slices_dirty.set_range(run_start, run_len);
                        }
                        ControlFlow::Continue(())
                    } else {
                        ControlFlow::Break(())
                    }
                })
                .is_continue()
        };

        if commit {
            if already_committed < slice_count {
                if already_committed == 0 {
                    let commit_zero = commit_run(slice_index, slice_count)?;
                    mark_dirty(&mut claim);
                    if commit_zero.0 {
                        claim.memid_mut().set_initially_zero(true);
                    }
                } else {
                    // Mixed committed/decommitted range: commit only the truly
                    // uncommitted sub-runs so `Platform::os_commit` never receives
                    // already-committed slices, and never mark the whole range
                    // `initially_zero` (already-committed slices may contain stale bytes).
                    if !commit_uncommitted_runs() {
                        return None;
                    }
                    mark_dirty(&mut claim);
                }
                if DEBUG_MODE
                    && claim.memid().initially_zero()
                    && !unsafe { mem_is_zero(p.as_ptr(), size_of_slices(slice_count)) }
                {
                    error_message::<P>(
                        DiagnosticError::Corruption,
                        format_args!(
                            "internal error: arena allocation was not zero-initialized!\n"
                        ),
                    );
                    claim.memid_mut().set_initially_zero(false);
                }
            } else {
                unsafe { os::reuse::<P>(p.as_ptr(), size_of_slices(slice_count)) };
                mark_dirty(&mut claim);
            }
            charge_first_use();

            claim.memid_mut().set_initially_committed(true);

            if claim.memid().initially_zero() {
                unsafe { tracking::mem_defined(p.as_ptr(), slice_count * ARENA_SLICE_SIZE) };
            } else {
                // SAFETY: the published claim owns this live slice range, which tracking transitions to
                // undefined before the allocation becomes visible.
                unsafe { tracking::mem_undefined(p.as_ptr(), slice_count * ARENA_SLICE_SIZE) };
            }
        } else if already_committed == slice_count {
            mark_dirty(&mut claim);
            charge_first_use();
            claim.memid_mut().set_initially_committed(true);
        } else if already_committed == 0 {
            mark_dirty(&mut claim);
            claim.memid_mut().set_initially_committed(false);
        } else {
            // Mixed committed/uncommitted range on a commit-on-demand allocation:
            // charge any first-use overcommit slices, then decommit only the
            // actually committed sub-runs so `slices_committed`, OS state, and
            // `stats.committed` stay consistent. If any sub-run cannot transition
            // to uncommitted, commit the remaining uncommitted sub-runs instead.
            mark_dirty(&mut claim);
            charge_first_use();
            let mut all_decommitted = true;
            let _ = slices_committed.for_each_run(
                slice_index,
                slice_count,
                true,
                |run_start, run_len| {
                    let run_p = self.slice_start::<P>(run_start).as_ptr();
                    let run_size = size_of_slices(run_len);
                    let effective = unsafe { os::decommit_effective::<P>(run_p, run_size) };
                    model_event!(CRun, self.as_ptr().addr(), run_start, run_len, 1, effective);
                    if effective {
                        slices_committed.clear_range(run_start, run_len);
                    } else {
                        all_decommitted = false;
                    }
                    core::ops::ControlFlow::Continue(())
                },
            );
            if all_decommitted {
                claim.memid_mut().set_initially_committed(false);
            } else {
                if !commit_uncommitted_runs() {
                    return None;
                }
                claim.memid_mut().set_initially_committed(true);
            }
        }

        alloc_debug_assert!(self.slices_free().all_clear(slice_index, slice_count));
        if commit {
            alloc_debug_assert!(slices_committed.all_set(slice_index, slice_count));
            alloc_debug_assert!(claim.memid().initially_committed());
        }
        alloc_debug_assert!(slices_dirty.all_set(slice_index, slice_count));
        model_event!(
            CSetup,
            self.as_ptr().addr(),
            slice_index,
            claim.memid().initially_committed(),
            claim.memid().initially_zero()
        );

        Some((p, claim.publish()))
    }

    pub(crate) fn matches_request(
        self,
        match_numa: MatchNuma,
        numa_node: NumaNode,
        allow_pinned: AllowPinned,
    ) -> bool {
        arena_matches_request(
            self.numa_node(),
            self.memid().is_pinned(),
            match_numa,
            numa_node,
            allow_pinned,
        )
    }
}

fn arena_start_index(
    hseq: usize,
    hcount: usize,
    tseq: usize,
    arena_cycle: ArenaIndex,
) -> ArenaIndex {
    let arena_cycle = arena_cycle.get() as usize;
    if arena_cycle <= 1 {
        // SAFETY: zero is in the arena-index domain.
        return unsafe { ArenaIndex::new_unchecked(0) };
    }
    if hseq == 0 || hcount <= 1 {
        // SAFETY: modulo by the nonzero bounded arena cycle produces an index
        // below `arena_cycle`, which is already an ArenaIndex value.
        return unsafe { ArenaIndex::new_unchecked((tseq % arena_cycle) as u16) };
    }

    let frac = (arena_cycle * 256) / hcount;
    let start = if frac == 0 {
        hseq % arena_cycle
    } else {
        let hspot = hseq % hcount;
        let mut start = (frac * hspot) / 256;
        if frac >= 512 {
            start += tseq % (frac / 256);
        }
        start
    };
    alloc_debug_assert!(start < arena_cycle);
    // SAFETY: the calculation above proves `start < arena_cycle`; the input
    // ArenaIndex bounds the cycle to the arena table domain.
    unsafe { ArenaIndex::new_unchecked(start as u16) }
}

/// Where `heap`'s walk over `count` arenas begins: `(cycle, start)`, for a
/// walk that rotates the first `cycle = count - 1` of them to begin at
/// `start` and visits the last one last. `None` if `count` is no arena count.
fn ring_start(heap: HeapRef<'_>, tseq: usize, count: usize) -> Option<(usize, usize)> {
    let cycle = count.saturating_sub(1);
    let cycle_idx = ArenaIndex::from_usize(cycle)?;
    let hcount = heap.subproc().heap_count_cell().load(Ordering::Relaxed);
    let start = arena_start_index(heap.heap_seq(), hcount, tseq, cycle_idx);
    Some((cycle, start.get() as usize))
}

/// The `i`-th position of the walk that [`ring_start`] describes.
#[inline(always)]
const fn ring_position(i: usize, cycle: usize, start: usize) -> usize {
    if i >= cycle {
        i
    } else if i + start >= cycle {
        i + start - cycle
    } else {
        i + start
    }
}

/// Zero-cost ring iterator over a subprocess's published arena registry in
/// allocation or purge preference order.
pub(super) struct ArenaRingIter {
    subproc: Option<&'static Subproc>,
    count: usize,
    cycle: usize,
    start: usize,
    offset: usize,
}

impl ArenaRingIter {
    const fn empty() -> Self {
        Self {
            subproc: None,
            count: 0,
            cycle: 0,
            start: 0,
            offset: 0,
        }
    }

    /// Iterate `heap`'s subprocess arenas in allocation preference order
    /// (cycling `0..count-1` from `arena_start_index`, followed by `count-1`).
    /// The iterator keeps the subprocess, not the heap.
    pub(super) fn for_heap(heap: HeapRef<'_>, tseq: usize) -> Self {
        let subproc = heap.subproc();
        let count = subproc.arena_count(Ordering::Relaxed);
        let Some((cycle, start)) = ring_start(heap, tseq, count) else {
            alloc_debug_assert!(false);
            return Self::empty();
        };
        Self {
            subproc: Some(subproc),
            count,
            cycle,
            start,
            offset: 0,
        }
    }

    /// Iterate `0..max_arena` on `subproc` starting at `start` and wrapping once.
    pub(super) fn for_subproc(subproc: &'static Subproc, max_arena: usize, start: usize) -> Self {
        Self {
            subproc: Some(subproc),
            count: max_arena,
            cycle: max_arena,
            start: if max_arena == 0 { 0 } else { start % max_arena },
            offset: 0,
        }
    }
}

impl Iterator for ArenaRingIter {
    type Item = ArenaRef;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let subproc = self.subproc?;
        while self.offset < self.count {
            let i = self.offset;
            self.offset += 1;
            let idx = ring_position(i, self.cycle, self.start);
            let Some(arena_idx) = ArenaIndex::from_usize(idx) else {
                alloc_debug_assert!(false);
                continue;
            };
            if let Some(arena) = subproc.arena_at(arena_idx) {
                return Some(arena);
            }
        }
        None
    }
}

/// Visits arenas matching `(match_numa, numa_node, allow_large)` in uniform
/// per-node ring order and returns the first `Some` produced by `visit`.
///
/// On the unrestricted single-node fast path, iterates `ArenaRingIter` directly
/// with zero stack filtering array. On filtered/multi-node paths, filters via
/// [`Subproc::arena_slot_matches`] (zero remote-socket arena header reads) and
/// applies [`arena_start_index`] over the matching subset for uniform per-node
/// distribution.
#[inline]
fn find_suitable_arena<T>(
    heap: HeapRef<'_>,
    tseq: usize,
    match_numa: MatchNuma,
    numa_node: NumaNode,
    allow_large: bool,
    visit: impl FnMut(ArenaRef) -> Option<T>,
) -> Option<T> {
    if numa_node.is_any() && allow_large && match_numa.get() {
        return ArenaRingIter::for_heap(heap, tseq).find_map(visit);
    }
    find_suitable_arena_filtered(heap, tseq, match_numa, numa_node, allow_large, visit)
}

#[inline(never)]
fn find_suitable_arena_filtered<T>(
    heap: HeapRef<'_>,
    tseq: usize,
    match_numa: MatchNuma,
    numa_node: NumaNode,
    allow_large: bool,
    visit: impl FnMut(ArenaRef) -> Option<T>,
) -> Option<T> {
    let subproc = heap.subproc();
    let total = subproc.arena_count(Ordering::Acquire);
    let allow_pinned = AllowPinned::new(allow_large);
    let mut matching = [ArenaIndex::new(0)?; MAX_ARENAS];
    let mut count = 0usize;
    for arena_idx in ArenaIndex::iter_up_to(total) {
        if subproc.arena_slot_matches(arena_idx, match_numa, numa_node, allow_pinned) {
            matching[count] = arena_idx;
            count += 1;
        }
    }
    // `count <= MAX_ARENAS`, so there is always a start.
    let (cycle, start) = ring_start(heap, tseq, count)?;
    (0..count)
        .filter_map(|i| subproc.arena_at(matching[ring_position(i, cycle, start)]))
        .find_map(visit)
}

/// Returns whether an arena published in `since..current` matches
/// `(numa_node, allow_large)` and has room for `slice_count` slices at all.
/// A claim can still miss (it does not cross bitmap chunks, and others may
/// fill the arena first); the caller then reserves its own.
fn has_suitable_arena_since(
    subproc: &'static Subproc,
    since: usize,
    current: usize,
    slice_count: SliceCount,
    numa_node: NumaNode,
    allow_large: bool,
) -> bool {
    let needed = slice_count.get() as usize;
    let allow_pinned = AllowPinned::new(allow_large);
    ArenaIndex::iter_up_to(current)
        .skip(since)
        .filter_map(|i| subproc.arena_at(i))
        .any(|arena| {
            arena.matches_request(MatchNuma::new(true), numa_node, allow_pinned)
                && (arena.slice_count().get() as usize).saturating_sub(arena.info_slices())
                    >= needed
        })
}

/// Which backing sources `alloc_fresh_page_backing` may draw from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PageBackingScope {
    /// Unrestricted (`NumaNode::Any` or singleton pages): local arenas + local
    /// reservation, foreign arenas if needed, then raw OS fallback.
    AnyArenaAndOs,
    /// Multi-node regular page pass 1: local arenas + local reservation only
    /// (leaves foreign abandoned reclaim ahead of foreign slices and raw OS).
    LocalArenaOnly,
    /// Multi-node regular page pass 2 (after foreign abandoned reclaim failed):
    /// foreign arenas, then raw OS fallback.
    ForeignArenaAndOs,
}

impl HeapRef<'_> {
    /// Allocate from the first arena matching `match_numa` that has room.
    fn try_find_free_arena_matching<P: Pal>(
        self,
        slice_count: SliceCount,
        commit: bool,
        allow_large: bool,
        tseq: usize,
        numa_node: NumaNode,
        match_numa: MatchNuma,
    ) -> Option<(NonNull<u8>, ArenaAllocation)> {
        find_suitable_arena(self, tseq, match_numa, numa_node, allow_large, |arena| {
            let (start, allocation) = arena.try_alloc_at::<P>(slice_count, commit, tseq)?;
            arena.note_growth::<P>(allocation.range());
            Some((start, allocation))
        })
    }

    /// Allocate from a NUMA-local arena of this heap, reserving a fresh local
    /// arena when needed (without falling back to foreign NUMA arenas).
    fn try_alloc_arena_local<P: Pal>(
        self,
        slice_count: SliceCount,
        commit: bool,
        allow_large: bool,
        tseq: usize,
        numa_node: NumaNode,
    ) -> Option<(NonNull<u8>, ArenaAllocation)> {
        let subproc = self.subproc();
        // Snapshot `arena_count` before scanning so a concurrent reservation
        // racing with Step 1 is noticed under the reserve lock instead of
        // causing a duplicate reservation.
        let mut arena_count = subproc.arena_count(Ordering::Acquire);
        let claim_local = || {
            self.try_find_free_arena_matching::<P>(
                slice_count,
                commit,
                allow_large,
                tseq,
                numa_node,
                MatchNuma::new(true),
            )
        };

        // 1. Fast path: claim from an existing arena suitable for `numa_node`.
        if let Some(found) = claim_local() {
            return Some(found);
        }
        if is_preloading() || options::disallow_os_alloc::<P>() {
            return None;
        }

        // 2. Reserve a new arena for `numa_node` (while the registry has room)
        //    instead of stealing from a foreign NUMA node.
        while arena_count <= ARENA_RESERVE_MAX_COUNT {
            let published_meanwhile = {
                let _lock = subproc.arena_reserve_lock().lock::<P>();
                let current_count = subproc.arena_count(Ordering::Acquire);
                let published = has_suitable_arena_since(
                    subproc,
                    arena_count,
                    current_count,
                    slice_count,
                    numa_node,
                    allow_large,
                );
                if !published {
                    // SAFETY: the reserve lock and function contract keep the subprocess
                    // registry/stats live; reserve callbacks remain valid and non-unwinding
                    // for the synchronous growth attempt.
                    unsafe {
                        subproc.reserve_arena::<P>(
                            ReservedBytes::new(size_of_slices(slice_count.get() as usize)),
                            numa_node,
                            allow_large,
                        )
                    }
                    .ok()?;
                }
                arena_count = current_count;
                published
            };

            // 3. Claim from the arena published just now, by this thread or another.
            if let Some(found) = claim_local() {
                return Some(found);
            }
            // Another thread's arena filled before this one reached it: look
            // again from there, and reserve our own if nothing else appeared.
            if !published_meanwhile {
                return None;
            }
        }
        None
    }

    /// Allocate from the arenas that `scope` allows: a NUMA-local one, reserving it
    /// when needed, before a foreign one, which serves when the arena cap or a failed
    /// reservation leaves no local room.
    fn try_alloc_arena<P: Pal>(
        self,
        slice_count: SliceCount,
        commit: bool,
        allow_large: bool,
        tseq: usize,
        numa_node: NumaNode,
        scope: PageBackingScope,
    ) -> Option<(NonNull<u8>, ArenaAllocation)> {
        if (slice_count.get() as usize).saturating_mul(ARENA_SLICE_SIZE) > ARENA_MAX_SIZE {
            return None;
        }
        if scope != PageBackingScope::ForeignArenaAndOs {
            let local =
                self.try_alloc_arena_local::<P>(slice_count, commit, allow_large, tseq, numa_node);
            if local.is_some() || scope == PageBackingScope::LocalArenaOnly {
                return local;
            }
        }
        if numa_node.is_any() {
            return None;
        }
        self.try_find_free_arena_matching::<P>(
            slice_count,
            commit,
            allow_large,
            tseq,
            numa_node,
            MatchNuma::new(false),
        )
    }

    /// # Safety
    /// `size` must be nonzero. Allocator OS state and every stored arena commit or
    /// primitive allocation callback and opaque argument must remain valid for
    /// synchronous invocation and must not unwind.
    #[inline(never)]
    pub(crate) unsafe fn alloc_aligned_from_arenas<P: Pal>(
        self,
        size: usize,
        alignment: usize,
        commit: bool,
        allow_large: bool,
        numa_node: NumaNode,
    ) -> Option<OsAllocation> {
        alloc_debug_assert!(size > 0);

        if let Ok(layout) = LayoutRequest::aligned_at(size, alignment, 0, Zeroed::No) {
            let req_size = layout.requested();
            let req_align_raw = layout.alignment().map_or(0, Alignment::get);
            if !options::disallow_arena_alloc()
                && req_size.get() >= ARENA_MIN_OBJ_SIZE
                && req_size.get() <= arena_max_object_size()
                && req_align_raw <= ARENA_SLICE_ALIGN
                && let Some(slice_count) = SliceCount::from_usize(slices_for_size(req_size.get()))
                && let Some((p, allocation)) = self.try_alloc_arena::<P>(
                    slice_count,
                    commit,
                    allow_large,
                    0,
                    numa_node,
                    PageBackingScope::AnyArenaAndOs,
                )
            {
                return Some(OsAllocation {
                    ptr: p,
                    memid: allocation.memid(),
                });
            }
        }

        // SAFETY: the contract keeps OS configuration and callbacks live for this
        // synchronous fallback attempt.
        unsafe {
            arena_os_alloc_aligned::<P>(
                ArenaOsAllocRequest {
                    size,
                    alignment,
                    align_offset: 0,
                    numa_node,
                },
                commit,
                allow_large,
            )
        }
    }
}

impl<'t> HeapToken<'t> {
    /// Search the current heap's arenas matching `match_numa` for an abandoned
    /// page and return its claimed ownership capability.
    /// The pages of a bin all have its block size, which is at least
    /// `block_size`. They need not all have `slice_count` slices: a compact
    /// page ([`Self::alloc_compact_page`]) has fewer.
    fn try_find_abandoned_page<P: Pal>(
        &mut self,
        slice_count: SliceCount,
        block_size: BlockSize,
        numa_node: NumaNode,
        match_numa: MatchNuma,
    ) -> Option<OwnedAbandonedPage<Unpublished>> {
        let Some(heap_ptr) = self.heap() else {
            alloc_debug_assert!(false);
            return None;
        };
        let tseq = self.tld().thread_seq();
        let slice_count_usize = slice_count.get() as usize;

        let bin = bin_from_block_size(block_size);
        alloc_debug_assert!(bin.as_usize() < BIN_COUNT);
        if !heap_ptr.has_abandoned(bin, numa_node, match_numa) {
            return None;
        }

        find_suitable_arena(heap_ptr, tseq, match_numa, numa_node, true, |arena| {
            let arena_pages = heap_ptr.arena_pages(arena)?;
            let slice_index = arena_pages.find_and_claim_abandoned::<P>(bin, tseq)?;
            // SAFETY: the live bitmap's atomic claim transfers ownership of
            // one matching abandoned page; this epoch projects and records it.
            let owned_page = unsafe {
                let page = arena.page_at_slice::<P>(slice_index);
                heap_ptr.dec_abandoned_count(bin, arena.numa_node());
                let stats = self.stats();
                stats.pages_reclaim_on_alloc.increase(1);
                stats.pages_abandoned.decrease(1);
                OwnedAbandonedPage::unpublished_unchecked(page)
            };
            let page_ptr = owned_page.held();
            alloc_debug_assert!(page_ptr.is_owned());
            alloc_debug_assert!(page_ptr.is_abandoned());
            alloc_debug_assert!(arena_pages.has_page(page_ptr.live()));
            owned_page.collect_free_lists::<P>(false);
            crate::pal::probe::page_reclaim(
                page_ptr.start().as_ptr().addr(),
                block_size.get(),
                usize::from(page_ptr.used().get()),
                0,
            );
            let page_slices = page_ptr
                .memid()
                .as_arena()
                .map_or(0, |a| a.range().count().get() as usize);
            alloc_debug_assert!(page_slices > 0 && page_slices <= slice_count_usize);
            alloc_debug_assert!(arena.slices_free().all_clear(slice_index, page_slices));
            let committed = page_ptr.slice_committed();
            alloc_debug_assert!(
                committed.is_some() || arena.slices_committed().all_set(slice_index, page_slices)
            );
            alloc_debug_assert!(arena.slices_dirty().all_set(slice_index, page_slices));
            // SAFETY: the owned abandoned page preserves geometry and
            // backing through these assertion-only metadata reads.
            unsafe {
                alloc_debug_assert!(ptr_is_aligned(page_ptr.slice_start(), PAGE_ALIGN));
                alloc_debug_assert!(
                    page_map::lookup::<P, _>(page_ptr.start().as_ptr()) == Some(page_ptr.ptr())
                );
                alloc_debug_assert!(page_ptr.block_size().get() == block_size.get());
                alloc_debug_assert!(!page_ptr.is_full());
            }
            Some(owned_page)
        })
    }

    /// Arena slices when the request fits an arena (according to `scope`), else
    /// an OS allocation aligned for `block_alignment` (unless `scope` is
    /// [`PageBackingScope::LocalArenaOnly`]). The page bit is set in the heap's table.
    // `&mut` is the token's exclusivity: it changes the heap's page tables.
    #[allow(clippy::needless_pass_by_ref_mut)]
    fn alloc_fresh_page_backing<P: Pal>(
        &mut self,
        slice_count: SliceCount,
        block_size: BlockSize,
        block_alignment: Option<Alignment>,
        commit: bool,
        numa_node: NumaNode,
        scope: PageBackingScope,
    ) -> Option<PendingFreshPage<'t, P>> {
        let block_alignment = block_alignment.map_or(0, Alignment::get);
        let os_align = block_alignment > PAGE_MAX_OVERALLOC_ALIGN;
        let allow_large = true;
        let page_alignment = ARENA_SLICE_ALIGN;
        let tld = self.tld();

        let slice_count_usize = slice_count.get() as usize;
        let alloc_size = size_of_slices(slice_count_usize);
        let try_arena =
            !options::disallow_arena_alloc() && !os_align && fits_arena::<P>(block_size.get());
        let arena_pending = if try_arena {
            let Some(heap_ptr) = self.heap() else {
                alloc_debug_assert!(false);
                return None;
            };
            let thread_seq = tld.thread_seq();
            let arena_allocation = heap_ptr.try_alloc_arena::<P>(
                slice_count,
                commit,
                allow_large,
                thread_seq,
                numa_node,
                scope,
            );
            if let Some((arena_start, allocation)) = arena_allocation {
                let arena = allocation.arena();
                let memid = allocation.memid();
                // SAFETY: the claim published just above is this allocation.
                let mut pending =
                    unsafe { PendingFreshPage::<P>::new(arena_start, alloc_size, memid) };
                if let Some(table) = heap_ptr.ensure_arena_pages::<P>(arena)
                    && pending.install_heap_page_bit(table)
                {
                    Some(pending)
                } else {
                    drop(pending);
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        let pending = if let Some(pending) = arena_pending {
            pending
        } else if scope == PageBackingScope::LocalArenaOnly {
            return None;
        } else {
            let (alignment, align_offset) = if os_align {
                (block_alignment, page_alignment)
            } else {
                (page_alignment, 0)
            };
            let request = ArenaOsAllocRequest {
                size: alloc_size,
                alignment,
                align_offset,
                numa_node,
            };
            // OS-backed fallback pages do not support arena slice-level
            // commit-on-demand, so always request committed backing here.
            // SAFETY: the fresh-area contract keeps OS state and callbacks live for the synchronous allocation result.
            let alloc = unsafe { arena_os_alloc_aligned::<P>(request, true, allow_large) }?;
            // SAFETY: the OS allocator returned this live allocation and matching
            // memid; both are now exclusively owned by the pending transaction.
            unsafe { PendingFreshPage::<P>::new(alloc.ptr, alloc_size, alloc.memid) }
        };
        let start = pending.start();
        alloc_debug_assert!(ptr_is_aligned(start, PAGE_ALIGN));
        alloc_debug_assert!(
            !os_align || ptr_is_aligned(unsafe { start.add(page_alignment) }, block_alignment)
        );
        Some(pending)
    }
}

const fn page_info_size() -> usize {
    align_up(size_of::<Page>(), 16)
}

#[inline]
fn page_block_start_offset(block_size: BlockSize, os_align: bool) -> usize {
    page_block_start_offset_with(
        block_size.get(),
        os_align,
        os::page_size(),
        page_info_size(),
    )
}

/// `page_block_start_offset` for a given OS page size and page header size
/// (`pageBlockStartOffset` in `formal/Rimalloc/Spec/Arith.lean`, whose
/// `blockStart_le` bounds it by `PAGE_ALIGN`).
pub(super) fn page_block_start_offset_with(
    block_size: usize,
    os_align: bool,
    os_page_size: usize,
    info_size: usize,
) -> usize {
    if os_align {
        return PAGE_ALIGN;
    }
    if block_size.is_multiple_of(os_page_size)
        && (os_page_size <= PAGE_ALIGN / 4
            || (cfg!(feature = "guarded")
                && os_page_size <= PAGE_ALIGN
                && block_size > os_page_size))
    {
        align_up(info_size, os_page_size)
    } else if block_size.is_power_of_two() && block_size <= PAGE_MAX_START_BLOCK_ALIGN2 {
        align_up(info_size, block_size)
    } else if block_size.is_multiple_of(PAGE_OSPAGE_BLOCK_ALIGN2) {
        align_up(info_size, PAGE_OSPAGE_BLOCK_ALIGN2)
    } else {
        info_size
    }
}

impl HeapToken<'_> {
    /// Allocate, initialize, register, and publish one fresh uninitialized page.
    /// The page's geometry is checked against `slice_count`: a request whose
    /// blocks do not fit gives `None`.
    fn alloc_fresh_page<P: Pal>(
        &mut self,
        slice_count: SliceCount,
        block_size: BlockSize,
        block_alignment: Option<Alignment>,
        commit: bool,
        numa_node: NumaNode,
        scope: PageBackingScope,
    ) -> Option<PageHandle<Uninit>> {
        let block_size_raw = block_size.get();
        let block_alignment_raw = block_alignment.map_or(0, Alignment::get);
        let os_align = block_alignment_raw > PAGE_MAX_OVERALLOC_ALIGN;
        let slice_count_usize = slice_count.get() as usize;
        let alloc_size = size_of_slices(slice_count_usize);
        let mut pending = self.alloc_fresh_page_backing::<P>(
            slice_count,
            block_size,
            block_alignment,
            commit,
            numa_node,
            scope,
        )?;
        let slice_start = pending.start();
        let mut memid = pending.memid();

        let (page_ptr, block_start) = if memid.is_arena() {
            let Some(page_meta_ptr) = pending.claim_separate_page_meta() else {
                alloc_debug_assert!(false);
                return None;
            };
            let block_start = if block_size_raw >= size_of::<usize>()
                && block_size_raw <= PAGE_BLOCK_START_MAX_OFFSET
                && block_size_raw.is_power_of_two()
            {
                block_size_raw
            } else {
                0
            };
            (page_meta_ptr, block_start)
        } else {
            // SAFETY: `slice_start` is the non-null aligned base of this live OS page.
            (
                unsafe { PagePtr::new_unchecked(slice_start.cast::<Page>()) },
                page_block_start_offset(block_size, os_align),
            )
        };

        // The blocks must fit the slices: `slice_count` is the caller's.
        let reserved = if os_align {
            1
        } else {
            alloc_size.saturating_sub(block_start) / block_size_raw
        };
        let fits = block_size_raw
            .checked_mul(reserved)
            .and_then(|bytes| bytes.checked_add(block_start))
            .is_some_and(|end| end <= alloc_size);
        let Some(reserved) = u16::try_from(reserved).ok().filter(|&r| r > 0 && fits) else {
            alloc_debug_assert!(false);
            return None;
        };

        let mut commit_size = CommittedBytes::new(0);
        if !memid.initially_committed() {
            let mut commit_size_raw = align_up(block_start + block_size_raw, PAGE_MIN_COMMIT_SIZE);
            if commit_size_raw > alloc_size {
                commit_size_raw = alloc_size;
            }
            commit_size = CommittedBytes::new(commit_size_raw);
            pending.commit_prefix(commit_size)?;
            model_event!(@record_commit memid, commit_size.get());
        }
        if !memid.initially_zero() && !memid.is_arena() {
            // SAFETY: colocated page metadata lies within this transaction's live
            // writable backing and must be initialized before field publication.
            unsafe {
                crate::pal::memset_fast::<P>(page_ptr.as_ptr().cast::<u8>(), 0, size_of::<Page>())
            };
        }

        if memid.initially_committed() {
            if memid.initially_zero() {
                // SAFETY: the committed initially-zero backing belongs exclusively
                // to this transaction and tracking covers its exact slice extent.
                unsafe { tracking::mem_defined(slice_start, alloc_size) };
            } else {
                // SAFETY: the committed nonzero backing belongs exclusively to this
                // transaction and tracking covers its exact slice extent.
                unsafe { tracking::mem_undefined(slice_start, alloc_size) };
            }
        }
        if DEBUG_MODE
            && memid.initially_zero()
            && memid.initially_committed()
            // SAFETY: the committed live backing covers the complete pending page
            // extent and remains readable during this diagnostic scan.
            && !unsafe { mem_is_zero(slice_start, alloc_size) }
        {
            error_message::<P>(
                DiagnosticError::Corruption,
                format_args!("internal error: page memory was not zero initialized.\n"),
            );
            memid.set_initially_zero(false);
            if block_start > 0 {
                // SAFETY: this transaction exclusively owns the live page metadata
                // extent and may restore it after the zero-state diagnostic fails.
                unsafe {
                    crate::pal::memset_fast::<P>(
                        page_ptr.as_ptr().cast::<u8>(),
                        0,
                        size_of::<Page>(),
                    )
                };
            }
        }

        // SAFETY: the pending transaction exclusively owns this live page metadata
        // location. The checked layout values initialize its coupled reserved,
        // start, block-size, commit, MemId, and zero-state fields before registration.
        unsafe {
            page_ptr.set_up_geometry(
                ReservedBlockCount::new(reserved),
                slice_start.add(block_start),
                block_size_raw,
                NonZeroUsize::new(commit_size.get()),
                &memid,
            );
        };
        // SAFETY: the page's geometry is set up above, and this transaction
        // alone holds it until it hands the page to its caller.
        let fresh = unsafe { page_ptr.as_held() };
        alloc_debug_assert!(fresh.free().is_empty());
        alloc_debug_assert!(fresh.slice_start() == slice_start);

        // SAFETY: the fresh page is transaction-exclusive and not yet registered
        // in `page_map` or `pages_abandoned`; initialize `xthread_free` directly to
        // `(None, Owned)` before `pending.register` publishes the page (`Release`).
        unsafe {
            page_ptr
                .thread_free_cell()
                .store_relaxed(ThreadFreeWord::owned_empty());
        }
        // Keep memid diagnostics and page metadata synchronized before the pending
        // transaction enters registered state.
        pending.set_initially_zero(memid.initially_zero());
        // SAFETY: all page metadata and the owner word are initialized above; the
        // pending backing and page-map lifecycle remain live through registration.
        let registered = (unsafe { pending.register(fresh) })?;

        let stats = self.stats();
        stats.pages.increase(1);
        stats.page_bins[fresh.stats_bin()].increase(1);
        crate::pal::probe::page_new(fresh.start().as_ptr().addr(), block_size_raw, alloc_size);

        alloc_debug_assert!(ptr_is_aligned(fresh.slice_start(), PAGE_ALIGN));
        alloc_debug_assert!(
            // SAFETY: registration published the page's block area in the page map.
            unsafe { page_map::lookup::<P, _>(fresh.start().as_ptr()) } == Some(page_ptr)
        );
        alloc_debug_assert!(fresh.block_size().get() == block_size_raw);
        alloc_debug_assert!(fresh.is_abandoned());
        alloc_debug_assert!(fresh.is_owned());

        Some(registered.publish())
    }
}

#[must_use = "the page-state capability must be consumed by the page allocator"]
pub(crate) enum ArenaPageAllocation<'h> {
    Claimed(OwnedAbandonedPage<Unpublished>),
    Fresh(DetachedPage<'h>),
}

impl<'h> ArenaPageAllocation<'h> {
    /// The page, which either capability holds.
    #[inline(always)]
    fn held(&self) -> HeldPage<'_> {
        match self {
            Self::Claimed(page) => page.held(),
            Self::Fresh(page) => page.held(),
        }
    }
}

impl HeapToken<'_> {
    /// Complete fresh-page initialization or release the still-uninitialized page
    /// through its matching allocation identity.
    /// The token carries the rest of what it needs: an exclusive current-thread
    /// heap, callbacks that neither unwind nor re-enter, and no racing teardown.
    ///
    /// # Safety
    /// `page` must be a fresh page registered in the page map, with its MemId,
    /// geometry and backing set up, no used blocks, empty lists and links, and
    /// its thread-free owner bit claimed.
    /// The returned proof is not tied to the token: the caller must not use it past
    /// its own borrow of the token.
    unsafe fn finish_fresh_page<'h, P: Pal>(
        &mut self,
        page: PageHandle<Uninit>,
    ) -> Option<DetachedPage<'h>> {
        // SAFETY: the caller proves `self` is the live current-thread owner and
        // `page` is its registered uninitialized-page capability.
        match unsafe { self.init_page::<P>(page) } {
            Ok(detached) => Some(detached),
            Err(page) => {
                // SAFETY: failed initialization returns the same live, registered,
                // detached page with no used blocks; returning its owner to the
                // abandoned state preserves the claimed thread-free owner bit.
                unsafe { page.held().set_theap(None) };
                model_event!(Abandon, page.held().addr());
                // SAFETY: the failed-init page remains registered with stable MemId
                // and geometry, has no used blocks or queue links, and the owner
                // transition above established abandoned claimed ownership.
                let all_free = unsafe { page.into_all_free_after_failed_init() };
                let _ = all_free.release_to_arena::<P>(Some(self.local()));
                None
            }
        }
    }

    /// A claimed abandoned page, or a fresh one from this heap's arenas.
    /// The token carries the rest of what it needs: an exclusive current-thread
    /// heap, callbacks that neither unwind nor re-enter, and no racing teardown.
    ///
    /// # Safety
    /// The returned proof is not tied to the token: the caller must not use it past
    /// its own borrow of the token.
    unsafe fn alloc_regular_page<'h, P: Pal>(
        &mut self,
        slice_count: SliceCount,
        block_size: BlockSize,
        numa_node: NumaNode,
    ) -> Option<ArenaPageAllocation<'h>> {
        // 1. Local abandoned page (or any abandoned page on single-node).
        if let Some(page) = self.try_find_abandoned_page::<P>(
            slice_count,
            block_size,
            numa_node,
            MatchNuma::new(true),
        ) {
            return Some(ArenaPageAllocation::Claimed(page));
        }

        // 2. Another node's abandoned page, once many of this size lie idle.
        if !numa_node.is_any()
            && self.heap().is_some_and(|heap| {
                heap.has_abandoned_backlog(
                    bin_from_block_size(block_size),
                    size_of_slices(slice_count.get() as usize),
                )
            })
            && let Some(page) = self.try_find_abandoned_page::<P>(
                slice_count,
                block_size,
                numa_node,
                MatchNuma::new(false),
            )
        {
            return Some(ArenaPageAllocation::Claimed(page));
        }

        let slice_count_usize = slice_count.get() as usize;
        let commit = slice_count_usize <= slices_for_size(PAGE_MIN_COMMIT_SIZE)
            // Allocator OS configuration is initialized and stable for this
            // policy read during fresh-page selection.
            || options::page_commit_on_demand().commits_up_front(os::has_overcommit());

        // 3. Fresh local arena page (on single-node, also covers raw OS fallback).
        let primary_scope = if numa_node.is_any() {
            PageBackingScope::AnyArenaAndOs
        } else {
            PageBackingScope::LocalArenaOnly
        };
        let mut fresh = self.alloc_fresh_page::<P>(
            slice_count,
            block_size,
            None,
            commit,
            numa_node,
            primary_scope,
        );
        if fresh.is_none() && !numa_node.is_any() {
            // 4. Any foreign abandoned page: reuse already-committed remote pages
            //    before carving fresh foreign arena slices or raw OS mappings.
            if let Some(page) = self.try_find_abandoned_page::<P>(
                slice_count,
                block_size,
                numa_node,
                MatchNuma::new(false),
            ) {
                return Some(ArenaPageAllocation::Claimed(page));
            }
            // 5. Last-resort fallback: borrow from a foreign arena or map raw OS backing.
            fresh = self.alloc_fresh_page::<P>(
                slice_count,
                block_size,
                None,
                commit,
                numa_node,
                PageBackingScope::ForeignArenaAndOs,
            );
        }
        let page_uninit = fresh?;
        alloc_debug_assert!(
            page_uninit
                .held()
                .memid()
                .as_arena()
                .is_none_or(|a| a.range().count() == slice_count)
        );
        // SAFETY: the regular-allocation contract keeps the current thread heap
        // and returned registered page stable through consuming init-or-cleanup.
        unsafe { self.finish_fresh_page::<P>(page_uninit) }.map(ArenaPageAllocation::Fresh)
    }

    /// The token carries the rest of what it needs: an exclusive current-thread
    /// heap, callbacks that neither unwind nor re-enter, and no racing teardown.
    ///
    /// # Safety
    /// The returned proof is not tied to the token: the caller must not use it past
    /// its own borrow of the token.
    #[inline(never)]
    unsafe fn alloc_singleton_page<'h, P: Pal>(
        &mut self,
        block_size: BlockSize,
        block_alignment: Option<Alignment>,
        numa_node: NumaNode,
    ) -> Option<ArenaPageAllocation<'h>> {
        let block_size_raw = block_size.get();
        let block_alignment_raw = block_alignment.map_or(0, Alignment::get);
        let os_align = block_alignment_raw > PAGE_MAX_OVERALLOC_ALIGN;
        let info_size = page_block_start_offset(block_size, os_align);
        let full_size = info_size.checked_add(block_size_raw)?;
        let slice_count = slices_for_size(full_size);
        let slice_count = SliceCount::from_usize(slice_count)?;
        let page_uninit = self.alloc_fresh_page::<P>(
            slice_count,
            block_size,
            block_alignment,
            true,
            numa_node,
            PageBackingScope::AnyArenaAndOs,
        )?;
        alloc_debug_assert!(page_uninit.held().reserved().get() == 1);
        // SAFETY: the singleton-allocation contract keeps the current thread heap
        // and returned registered page stable through consuming init-or-cleanup.
        unsafe { self.finish_fresh_page::<P>(page_uninit) }.map(ArenaPageAllocation::Fresh)
    }

    /// A fresh page of the fewest slices that hold one block of `block_size`,
    /// for a medium block when no arena has a run of free slices as long as a
    /// regular medium page (a small fixed-region heap, or one fragmented close
    /// to exhaustion). It is an ordinary page of its bin, only with fewer
    /// blocks: whatever fits those slices.
    ///
    /// The token carries the rest of what it needs: an exclusive current-thread
    /// heap, callbacks that neither unwind nor re-enter, and no racing teardown.
    ///
    /// # Safety
    /// The returned proof is not tied to the token: the caller must not use it past
    /// its own borrow of the token.
    #[inline(never)]
    unsafe fn alloc_compact_page<'h, P: Pal>(
        &mut self,
        block_size: BlockSize,
        numa_node: NumaNode,
    ) -> Option<ArenaPageAllocation<'h>> {
        let info_size = page_block_start_offset(block_size, false);
        let full_size = info_size.checked_add(block_size.get())?;
        let slice_count = SliceCount::from_usize(slices_for_size(full_size))?;
        let page_uninit = self.alloc_fresh_page::<P>(
            slice_count,
            block_size,
            None,
            true,
            numa_node,
            PageBackingScope::AnyArenaAndOs,
        )?;
        // SAFETY: the regular-allocation contract keeps the current thread heap
        // and returned registered page stable through consuming init-or-cleanup.
        unsafe { self.finish_fresh_page::<P>(page_uninit) }.map(ArenaPageAllocation::Fresh)
    }

    /// The token carries the rest of what it needs: an exclusive current-thread
    /// heap, callbacks that neither unwind nor re-enter, and no racing teardown.
    ///
    /// # Safety
    /// The returned proof is not tied to the token: the caller must not use it past
    /// its own borrow of the token.
    #[inline(never)]
    pub(crate) unsafe fn alloc_page_from_arenas<'h, P: Pal>(
        &mut self,
        block_size: BlockSize,
        block_alignment: Option<Alignment>,
    ) -> Option<ArenaPageAllocation<'h>> {
        let block_size_raw = block_size.get();
        let block_alignment_raw = block_alignment.map_or(0, Alignment::get);
        let numa_node = os::effective_numa_node::<P>();
        let allocation = if block_alignment_raw > PAGE_MAX_OVERALLOC_ALIGN
            || !fits_arena::<P>(block_size_raw)
        {
            unsafe { self.alloc_singleton_page::<P>(block_size, block_alignment, numa_node) }
        } else if block_size_raw <= SMALL_MAX_OBJ_SIZE {
            unsafe { self.alloc_regular_page::<P>(SMALL_PAGE_SLICE_COUNT, block_size, numa_node) }
        } else if block_size_raw <= MEDIUM_MAX_OBJ_SIZE {
            // Fall back to a compact page when no arena can fit a full 512 KiB
            // medium page (for example small fixed-region arenas).
            unsafe { self.alloc_regular_page::<P>(MEDIUM_PAGE_SLICE_COUNT, block_size, numa_node) }
                .or_else(|| unsafe { self.alloc_compact_page::<P>(block_size, numa_node) })
        } else if block_size_raw <= LARGE_MAX_OBJ_SIZE {
            // Fall back to a singleton page when an arena cannot fit a full 4 MiB
            // large page (for example 2-4 MiB fixed-region kernel heaps).
            unsafe { self.alloc_regular_page::<P>(LARGE_PAGE_SLICE_COUNT, block_size, numa_node) }
                .or_else(|| unsafe {
                    self.alloc_singleton_page::<P>(block_size, block_alignment, numa_node)
                })
        } else {
            unsafe { self.alloc_singleton_page::<P>(block_size, block_alignment, numa_node) }
        };
        let allocation = allocation?;
        let page = allocation.held();
        alloc_debug_assert!(ptr_is_aligned(page.slice_start(), PAGE_ALIGN));
        alloc_debug_assert!(
            // SAFETY: a live page's block area is registered in the page map.
            unsafe { page_map::lookup::<P, _>(page.start().as_ptr()) } == Some(page.ptr())
        );
        alloc_debug_assert!(
            block_alignment_raw <= PAGE_MAX_OVERALLOC_ALIGN
                || ptr_is_aligned(page.start().as_ptr(), block_alignment_raw)
        );
        Some(allocation)
    }
}

impl AllFreePage<'_, Abandoned> {
    /// Consume one all-free page through page-map removal, accounting, arena-bit
    /// release, and backing release.
    ///
    /// The page's state is in its type: an all-free abandoned page belongs to
    /// no heap and no abandoned set, and this thread holds its claim, so
    /// nothing else can reach it. `current_theap`, when given, is the calling
    /// thread's heap, whose statistics take the release; otherwise the page's
    /// heap's do. The returned proof names the released page and must not be
    /// used to reach it.
    pub(crate) fn release_to_arena<P: Pal>(
        self,
        current_theap: Option<ThreadHeapLocal<'_>>,
    ) -> DestroyedPage {
        self.release_to_arena_or_quarantine::<P>(current_theap, false)
    }

    /// Like [`release_to_arena`](Self::release_to_arena), except when
    /// `quarantine_arena_slices` is `true` an arena-backed page keeps its
    /// slices allocated rather than returning still-protected memory to the
    /// arena. Direct OS-backed pages are still unmapped (which clears their
    /// protection).
    pub(crate) fn release_to_arena_or_quarantine<P: Pal>(
        self,
        current_theap: Option<ThreadHeapLocal<'_>>,
        quarantine_arena_slices: bool,
    ) -> DestroyedPage {
        let page_ptr = self.held();
        // SAFETY (every `unsafe` block below): this thread alone can reach the
        // page (above), which is still registered in the page map and, for an
        // arena page, still holds its slices and its heap's page bit. Each is
        // given up exactly once here, in the order the protocol requires.

        #[cfg(debug_assertions)]
        {
            alloc_debug_assert!(ptr_is_aligned(page_ptr.slice_start(), PAGE_ALIGN));
            alloc_debug_assert!(
                unsafe { page_map::lookup::<P, _>(page_ptr.start().as_ptr()) }
                    == Some(page_ptr.ptr())
            );
            alloc_debug_assert!(page_ptr.is_owned());
            alloc_debug_assert!(page_ptr.all_free());
            alloc_debug_assert!(page_ptr.is_abandoned());
            alloc_debug_assert!(self.is_unlinked());
        }
        let arena_membership = if page_ptr.memid().is_arena() {
            // SAFETY: an arena page keeps its start bit in its heap's table until
            // this release clears it below.
            Some(unsafe { PageArenaMembership::of(page_ptr).unwrap_unchecked() })
        } else {
            None
        };

        crate::pal::probe::page_free(
            page_ptr.start().as_ptr().addr(),
            page_ptr.block_size().get(),
        );
        let stats_bin = page_ptr.stats_bin();
        if let Some(current_theap) = current_theap {
            let stats = current_theap.stats();
            stats.page_bins[stats_bin].decrease(1);
            stats.pages.decrease(1);
        } else {
            // Bin before pages, as the multi-threaded protocol orders them.
            let heap = page_ptr.heap();
            let stats = heap.stats();
            stats.page_bins[stats_bin].decrease(1);
            stats.pages.decrease(1);
        }

        if DEBUG_MODE
            && !page_ptr.is_full()
            && let Some(membership) = arena_membership.as_ref()
        {
            let bin = bin_from_block_size(page_ptr.block_size());
            let arena = membership.arena();
            let range = membership.range();
            let slice_index = range.start_usize();
            let slice_count = range.count_usize();
            let arena_pages = membership.arena_pages();
            alloc_debug_assert!(arena.slices_free().all_clear(slice_index, slice_count));
            let committed = page_ptr.slice_committed();
            alloc_debug_assert!(
                committed.is_some() || arena.slices_committed().all_set(slice_index, slice_count)
            );
            alloc_debug_assert!(!arena_pages.abandoned(bin).is_set(slice_index));
            alloc_debug_assert!(arena_pages.pages().is_set(slice_index));
        }

        // Unregister the page before clearing its arena publication or backing.
        model_event!(Release, page_ptr.addr());
        // SAFETY: the page is still registered, and this release is the only
        // one (see above).
        unsafe { page_ptr.live().unregister_from_page_map::<P>() };
        // The page's backing, read while its metadata still describes a page:
        // an arena page's metadata slot is given up below.
        let slice_start = page_ptr.slice_start();
        let full_size = page_ptr.live().full_size().get();
        let memid = page_ptr.memid();
        let is_arena = arena_membership.is_some();
        if let Some(membership) = arena_membership {
            let arena = membership.arena();
            let range = membership.range();
            let slice_index = range.start_usize();
            let slice_count = range.count_usize();
            let arena_pages = membership.arena_pages();
            arena_pages.pages().clear_bit(slice_index);
            let committed = page_ptr.slice_committed();
            model_event!(
                @record_release memid,
                committed.map_or(0, core::num::NonZeroUsize::get)
            );
            if let Some(committed) = committed {
                // SAFETY: the decoded arena range bounds `committed`; publish
                // committed coverage and reconcile tail stats after clearing the page bit.
                // Negative control for the trace replay: forget the on-demand commits.
                #[cfg(not(rimalloc_model_trace_mutant = "skip-reconcile"))]
                unsafe {
                    arena.reconcile_partial_commit(range, committed.get())
                };
                #[cfg(rimalloc_model_trace_mutant = "skip-reconcile")]
                let _ = committed;
            } else {
                alloc_debug_assert!(arena.slices_committed().all_set(slice_index, slice_count));
            }
        }
        // SAFETY: all registration and arena publication has been removed in the
        // required order. Clear separated arena metadata (when arena-backed),
        // consume the backing once, and terminalize the all-free capability
        // without any subsequent page access.
        unsafe {
            self.destroy_after_unregister(is_arena, || {
                if !(is_arena && quarantine_arena_slices) {
                    free_slices::<P>(slice_start, full_size, memid);
                }
            })
        }
    }
}

impl OwnedAbandonedPage<Published> {
    /// Map a claimed abandoned arena page in its arena's abandoned bitmap, then
    /// give up the claim. Such a page is published but unmapped when it was full
    /// at the time it was abandoned; frees have since made room in it.
    ///
    /// The claim is returned unchanged for a page that is not in an arena, is
    /// still full or is already mapped, and when the calling thread has no
    /// thread heap for the page's heap.
    #[inline(never)]
    pub(crate) fn try_reabandon_to_arena<P: Pal>(
        self,
    ) -> Result<AbandonedDisposition<'static>, Self> {
        let scope = ThreadScope::new();
        let page_ptr = self.page();
        let page = self.held();
        alloc_debug_assert!(ptr_is_aligned(page.slice_start(), PAGE_ALIGN));
        alloc_debug_assert!(
            // SAFETY: a live page's block area is registered in the page map.
            unsafe { page_map::lookup::<P, _>(page.start().as_ptr()) } == Some(page_ptr)
        );
        alloc_debug_assert!(page.is_owned());
        alloc_debug_assert!(page.is_abandoned());
        alloc_debug_assert!(!page.all_free());
        alloc_debug_assert!(!page.is_singleton());

        if !page.memid().is_arena() || page.is_full() || page.is_abandoned_mapped() {
            return Err(self);
        }
        // SAFETY: the claim keeps the page live.
        let Some(theap_ptr) = (unsafe { page_ptr.associated_theap_peek::<P>() }) else {
            return Err(self);
        };
        // SAFETY: the peek returns the calling thread's own thread heap for the
        // page's heap, or nothing.
        let theap = unsafe { ThreadHeapLocal::new_unchecked(&scope, theap_ptr) };

        // The abandon below counts the page again.
        let stats = theap.stats();
        stats.pages_reabandon_full.increase(1);
        stats.pages_abandoned.adjust_decrease(1);
        // SAFETY: an arena page that is not mapped has nothing published but
        // its count, which was just taken back.
        let unpublished = unsafe { self.assume_unpublished() };
        match unpublished.abandon_to_arena::<P>(theap) {
            PageAbandonOutcome::Abandoned => Ok(AbandonedDisposition::Mapped),
            // SAFETY: the abandon released the page.
            PageAbandonOutcome::Destroyed => Ok(AbandonedDisposition::Destroyed(unsafe {
                DestroyedPage::new_unchecked(page_ptr)
            })),
        }
    }
}

// Lazy transparent huge pages (Rust-only).
/// Arena memory brought into use above which huge pages are requested.
pub const THP_ARENA_THRESHOLD: usize = 8 * MIB;

/// Arena memory brought into use so far, as [`thp_newly_used`] counts it. It only grows:
/// using memory again causes no page faults that huge pages could save.
static ARENA_USED_BYTES: AtomicUsize = AtomicUsize::new(0);
pub(crate) static THP_ARMED: AtomicBool = AtomicBool::new(false);

/// Whether huge pages have been requested for the arenas (one-way).
#[doc(hidden)]
#[inline]
pub fn thp_armed() -> bool {
    THP_ARMED.load(Ordering::Acquire)
}

/// The size of a huge page.
const THP_REGION_SIZE: usize = 2 * MIB;
const THP_REGION_SLICES: usize = THP_REGION_SIZE / ARENA_SLICE_SIZE;

/// How many bytes count as brought into use when a page of `size` bytes, in memory never
/// used before, grows from `before` to `after` of its `reserved` blocks.
///
/// A page counts once all its blocks are in use. Each thread holds a partly used page of
/// every size it allocates, so counting pages as they are handed out would give a server
/// with many threads huge pages that stay mostly empty. A page larger than a huge page
/// counts a quarter at once: only a few of the regions already in use when huge pages are
/// requested are converted.
const fn thp_newly_used(size: usize, before: usize, after: usize, reserved: usize) -> usize {
    if size > THP_REGION_SIZE && reserved > 1 {
        if before == 0 { size / 4 } else { 0 }
    } else if after == reserved {
        size
    } else {
        0
    }
}

impl ArenaRef {
    /// Turn the 2 MiB regions of this arena whose slices have all been handed out
    /// into huge pages, at most `budget` of them.
    ///
    /// The kernel copies each region while the caller waits, so the budget is what
    /// was in use when huge pages were armed, not what the arena can hold. A region
    /// in partial use is left alone: collapsing it would make the rest resident.
    fn collapse_dense_regions<P: Pal>(self, huge_pages: HugePageOps, budget: &mut usize) {
        let slices = self.slice_count().get() as usize;
        let start = self.start().as_non_null().addr().get();
        // An arena is slice-aligned, which need not be region-aligned.
        let mut index = (start.next_multiple_of(THP_REGION_SIZE) - start) / ARENA_SLICE_SIZE;
        while *budget > 0 && index + THP_REGION_SLICES <= slices {
            if self.slices_dirty().all_set(index, THP_REGION_SLICES) {
                // SAFETY: the region lies in this live arena's mapping.
                unsafe {
                    (huge_pages.collapse)(
                        self.slice_start::<P>(index).as_non_null(),
                        THP_REGION_SIZE,
                    );
                }
                *budget -= 1;
            }
            index += THP_REGION_SLICES;
        }
    }
}

impl Subproc {
    /// Arm transparent huge pages on all existing arenas and future reservations.
    fn arm_thp_arenas<P: Pal>(&'static self) {
        let Some(huge_pages) = P::Memory::TRANSPARENT_HUGE_PAGES else {
            return;
        };
        if self.arena_count(Ordering::Acquire) == 0 || THP_ARMED.swap(true, Ordering::AcqRel) {
            return;
        }
        // Pairs with the fence in `advise_published_arena`: either this sees an arena
        // that is being published now, or its publisher sees `THP_ARMED`.
        core::sync::atomic::fence(Ordering::SeqCst);
        let count = self.arena_count(Ordering::Acquire);
        crate::pal::probe::huge_pages_begin(count);
        // SAFETY: registered arenas stay live, and each arena's header starts its mapping.
        unsafe {
            for arena in ArenaRingIter::for_subproc(self, count, 0) {
                let slices = arena.slice_count().get() as usize;
                (huge_pages.enable)(arena.start().as_non_null(), size_of_slices(slices));
            }
        }
        // Only now, with every arena advised: other threads keep faulting memory in
        // meanwhile, and whatever they touch before the advice has to be copied.
        let mut budget = THP_ARENA_THRESHOLD / THP_REGION_SIZE;
        for arena in ArenaRingIter::for_subproc(self, count, 0) {
            arena.collapse_dense_regions::<P>(huge_pages, &mut budget);
        }
        crate::pal::probe::huge_pages_end(count);
    }

    /// Ask for huge pages on a mapping whose arenas were just published, if they were
    /// armed after the OS layer mapped it and before `arm_thp_arenas` could see it.
    /// The arenas of several NUMA nodes are reserved at about the time a process that
    /// starts many threads crosses the threshold, and one that is missed stays on
    /// base pages for good.
    ///
    /// # Safety
    /// `start..start + size` must be the live mapping of published arenas.
    unsafe fn advise_published_arena<P: Pal>(start: NonNull<u8>, size: usize) {
        let Some(huge_pages) = P::Memory::TRANSPARENT_HUGE_PAGES else {
            return;
        };
        core::sync::atomic::fence(Ordering::SeqCst);
        if THP_ARMED.load(Ordering::Relaxed) {
            // SAFETY: the caller's live mapping. Advising it twice changes nothing.
            unsafe { (huge_pages.enable)(start, size) };
        }
    }

    /// Count `bytes` of arena memory brought into use, and arm huge pages on first crossing the
    /// threshold.
    fn thp_bytes_used<P: Pal>(&'static self, bytes: usize) {
        // Once armed the count is no longer needed.
        if bytes == 0 || THP_ARMED.load(Ordering::Relaxed) {
            return;
        }
        let prev = ARENA_USED_BYTES.fetch_add(bytes, Ordering::Relaxed);
        if prev + bytes < THP_ARENA_THRESHOLD {
            return;
        }
        // Only the threshold crossing (`prev < THP_ARENA_THRESHOLD`) needs a
        // `SeqCst` fence against a concurrent `Config::set_allow_thp(true)` ->
        // `on_thp_enabled()`; once already above the threshold, `on_thp_enabled()`
        // observes `ARENA_USED_BYTES >= THP_ARENA_THRESHOLD` directly.
        if prev < THP_ARENA_THRESHOLD {
            core::sync::atomic::fence(Ordering::SeqCst);
        }
        if !options::thp_policy().is_enabled() {
            return;
        }
        self.arm_thp_arenas::<P>();
    }
}

impl ThreadHeapLocal<'_> {
    /// Count what `page` brings into use by growing from `before` blocks to its capacity.
    pub(crate) fn thp_page_extended<P: Pal>(self, page: HeldPage<'_>, before: PageCapacity) {
        if P::Memory::TRANSPARENT_HUGE_PAGES.is_none() {
            return;
        }
        let memid = page.memid();
        if memid.is_arena() && memid.initially_zero() {
            let reserved = page.reserved().as_usize();
            self.tld().subproc().thp_bytes_used::<P>(thp_newly_used(
                reserved * page.block_size().get(),
                before.as_usize(),
                page.capacity().as_usize(),
                reserved,
            ));
        }
    }
}

/// Arm transparent huge pages immediately if THP is enabled after arena
/// usage has already crossed [`THP_ARENA_THRESHOLD`].
pub(crate) fn on_thp_enabled<P: Pal>() {
    if P::Memory::TRANSPARENT_HUGE_PAGES.is_none() || THP_ARMED.load(Ordering::Relaxed) {
        return;
    }
    core::sync::atomic::fence(Ordering::SeqCst);
    if !options::thp_policy().is_enabled()
        || ARENA_USED_BYTES.load(Ordering::Relaxed) < THP_ARENA_THRESHOLD
    {
        return;
    }
    crate::allocator::init::current_subproc().arm_thp_arenas::<P>();
}

#[cfg(test)]
mod claim_tests {
    use super::*;
    use crate::allocator::arena::Arena;
    #[cfg(not(miri))]
    use crate::allocator::init::tests::is_child_running;
    #[cfg(not(miri))]
    use crate::allocator::page::bins::bin_block_size;
    use crate::internal::bitmap::{BinnedBitmap, Bitmap, TestBinnedBitmap, TestBitmap};
    use crate::test_pal::TestPal as P;
    use core::mem::MaybeUninit;
    use core::ptr;

    #[test]
    fn arena_start_index_stays_inside_the_typed_cycle_domain() {
        let index = |value| ArenaIndex::from_usize(value).expect("test cycle is arena-bounded");
        assert_eq!(arena_start_index(7, 4, 11, index(0)).get(), 0);
        assert_eq!(arena_start_index(7, 4, 11, index(1)).get(), 0);
        assert_eq!(arena_start_index(0, 4, 3, index(2)).get(), 1);
        assert_eq!(arena_start_index(7, 1, 4, index(3)).get(), 1);
        assert_eq!(arena_start_index(7, 0, 7, index(5)).get(), 2);
        assert_eq!(
            arena_start_index(
                321,
                50_000,
                9,
                index(crate::allocator::config::MAX_ARENAS - 1)
            )
            .get() as usize,
            321 % (crate::allocator::config::MAX_ARENAS - 1)
        );

        for cycle in 2..crate::allocator::config::MAX_ARENAS {
            let start = arena_start_index(cycle * 3, cycle / 2 + 2, cycle * 5, index(cycle));
            assert!((start.get() as usize) < cycle);
        }
    }

    /// `fork` copies memory while the other threads keep running. If it could
    /// land between a slice claim and the claim's dirty bits, the child could
    /// get the bitmaps from before the claim and the slices from after their
    /// owner wrote to them, and hand them out as never-used, zeroed memory. So
    /// a claim holds the fork gate, and cannot run while a fork is in progress.
    #[test]
    fn a_slice_claim_waits_for_a_fork_in_progress() {
        use core::alloc::Layout;
        use core::time::Duration;
        use std::sync::mpsc;

        use crate::Allocator;
        use crate::internal::atomic::{fork_prepare, fork_reopen};

        // Without arenas, which other tests turn off for a while, there is no slice to claim.
        let _options = crate::allocator::options::OptionOverrides::<P>::lock();
        let rimalloc = Allocator::<P>::new();
        let (ready, is_ready) = mpsc::channel();
        let (go, may_go) = mpsc::channel::<()>();
        let (done, is_done) = mpsc::channel();
        let claimer = std::thread::spawn(move || {
            // The thread's heap exists before the gate closes.
            let small = Layout::from_size_align(64, 8).unwrap();
            let first = rimalloc.allocate(small).unwrap();
            ready.send(()).unwrap();
            may_go.recv().unwrap();
            // A size class this thread has no page for, so it claims slices.
            let other = Layout::from_size_align(3000, 8).unwrap();
            let second = rimalloc.allocate(other).unwrap();
            done.send(()).unwrap();
            // SAFETY: both blocks are live and freed once with their layouts.
            unsafe {
                rimalloc.deallocate(first.cast(), small);
                rimalloc.deallocate(second.cast(), other);
            }
        });
        is_ready.recv().unwrap();

        fork_prepare::<P>();
        go.send(()).unwrap();
        let waited = is_done.recv_timeout(Duration::from_millis(100)).is_err();
        fork_reopen();

        claimer.join().unwrap();
        assert!(waited, "a slice claim ran while a fork was in progress");
    }

    fn with_claim_fixture(test: impl FnOnce(ArenaRef, *mut BinnedBitmap)) {
        let mut bitmap_storage = TestBinnedBitmap::<1>::zeroed();
        let bitmap = bitmap_storage.as_mut_ptr();
        // SAFETY: the stack bitmap and arena remain live throughout `test`.
        unsafe {
            BinnedBitmap::init_in_place(bitmap, 16);
            assert!(BinnedBitmap::from_raw(bitmap).set_range(5, 3));

            let mut arena = MaybeUninit::<Arena>::zeroed();
            let arena_raw = arena.as_mut_ptr();
            ptr::addr_of_mut!((*arena_raw).slice_count).write(16);
            ptr::addr_of_mut!((*arena_raw).slices_free).write(NonNull::new(bitmap));
            let arena = ArenaRef::from_published(NonNull::new_unchecked(arena_raw));

            test(arena, bitmap);
        }
    }

    #[test]
    fn claimed_arena_slices_drop_restores_exact_free_range() {
        with_claim_fixture(|arena, bitmap| {
            let claim = ClaimedArenaSlices::try_claim(arena, SliceCount::from_usize(3).unwrap(), 0)
                .unwrap();
            assert_eq!(claim.range().start_usize(), 5);
            assert_eq!(claim.range().count_usize(), 3);
            // SAFETY: the fixture bitmap has 16 initialized bits.
            assert!(unsafe { BinnedBitmap::from_raw(bitmap) }.all_clear(5, 3));

            drop(claim);
            // SAFETY: dropping the unpublished claim restores its exact range.
            assert!(unsafe { BinnedBitmap::from_raw(bitmap) }.all_set(5, 3));
        });
    }

    #[test]
    fn published_arena_slices_keep_the_range_claimed() {
        with_claim_fixture(|arena, bitmap| {
            let claim = ClaimedArenaSlices::try_claim(arena, SliceCount::from_usize(3).unwrap(), 0)
                .unwrap();
            let allocation = claim.publish();
            assert_eq!(allocation.range().start_usize(), 5);
            assert_eq!(allocation.range().count_usize(), 3);
            // SAFETY: publication transfers the allocation while intentionally
            // leaving its exact free-bitmap range cleared.
            assert!(unsafe { BinnedBitmap::from_raw(bitmap) }.all_clear(5, 3));

            // Restore the fixture's free bits before releasing bitmap storage.
            // SAFETY: the fixture still owns its live bitmap allocation and
            // restores the same in-range bits before deallocation.
            assert!(unsafe { BinnedBitmap::from_raw(bitmap) }.set_range(5, 3));
        });
    }

    #[cfg(not(miri))]
    #[test]
    fn pending_fresh_page_rollback_clears_heap_bit_and_separate_metadata() {
        let mut bitmap_storage = TestBitmap::<1>::zeroed();
        let bitmap = bitmap_storage.as_mut_ptr();
        // SAFETY: all raw fixtures are initialized and remain live through the
        // pending transaction; the None memid makes backing release a no-op.
        unsafe {
            Bitmap::init_in_place(bitmap, 16);

            let mut arena_pages = MaybeUninit::<ArenaPages>::zeroed();
            ptr::addr_of_mut!((*arena_pages.as_mut_ptr()).pages).write(NonNull::new(bitmap));
            let mut backing = MaybeUninit::<u8>::uninit();
            let mut page_meta = MaybeUninit::<Page>::zeroed();
            let page_meta_ptr = PagePtr::new_unchecked(page_meta.as_mut_ptr());
            page_meta_ptr.set_block_size_raw(128);

            let arena_pages_nn = NonNull::new_unchecked(arena_pages.as_mut_ptr());
            let backing_nn = NonNull::new_unchecked(backing.as_mut_ptr());
            let mut pending = PendingFreshPage::<P>::new(backing_nn, 1, MemId::none());
            pending.set_heap_page_bit_for_test(ArenaPagesRef::for_test(arena_pages_nn), 5);
            pending.set_separate_page_meta_for_test(page_meta_ptr);
            assert!(Bitmap::from_raw(bitmap).is_set(5));

            drop(pending);
            assert!(Bitmap::from_raw(bitmap).all_clear(5, 1));
            assert_eq!(page_meta_ptr.block_size_raw(), 0);

            page_meta_ptr.set_block_size_raw(256);
            let mut reused = PendingFreshPage::<P>::new(backing_nn, 1, MemId::none());
            reused.set_heap_page_bit_for_test(ArenaPagesRef::for_test(arena_pages_nn), 5);
            reused.set_separate_page_meta_for_test(page_meta_ptr);
            drop(reused);
            assert!(Bitmap::from_raw(bitmap).all_clear(5, 1));
            assert_eq!(page_meta_ptr.block_size_raw(), 0);
        }
    }

    #[test]
    fn pending_fresh_page_drop_restores_heap_bit_for_reuse() {
        let mut bitmap_storage = TestBitmap::<1>::zeroed();
        let bitmap = bitmap_storage.as_mut_ptr();
        // SAFETY: raw bitmap fixtures remain initialized and live through both
        // pending transactions; the None memid makes backing release a no-op.
        unsafe {
            Bitmap::init_in_place(bitmap, 16);
            let mut arena_pages = MaybeUninit::<ArenaPages>::zeroed();
            ptr::addr_of_mut!((*arena_pages.as_mut_ptr()).pages).write(NonNull::new(bitmap));
            let arena_pages_nn = NonNull::new_unchecked(arena_pages.as_mut_ptr());
            let mut backing = MaybeUninit::<u8>::uninit();
            let backing_nn = NonNull::new_unchecked(backing.as_mut_ptr());

            for _ in 0..2 {
                let mut pending = PendingFreshPage::<P>::new(backing_nn, 1, MemId::none());
                pending.set_heap_page_bit_for_test(ArenaPagesRef::for_test(arena_pages_nn), 5);
                assert!(Bitmap::from_raw(bitmap).is_set(5));
                drop(pending);
                assert!(Bitmap::from_raw(bitmap).all_clear(5, 1));
            }
        }
    }

    /// Regression: rolling back a `PendingFreshPage` after a partial commit-on-demand
    /// commit must mark the full committed slices in `arena.slices_committed` and deduct
    /// any sub-slice remainder from `subproc.stats.committed`.
    #[test]
    fn pending_fresh_page_rollback_reconciles_partial_commit_slices_and_stats() {
        let mut free_storage = TestBinnedBitmap::<1>::zeroed();
        let mut committed_storage = TestBitmap::<1>::zeroed();
        let mut backing = std::vec![0u8; 4 * ARENA_SLICE_SIZE];
        let mut subproc = MaybeUninit::<crate::allocator::heap::Subproc>::zeroed();
        let mut arena = MaybeUninit::<Arena>::zeroed();

        // SAFETY: stack fixtures stay live until after `PendingFreshPage` drops.
        unsafe {
            let free_bm = free_storage.as_mut_ptr();
            let committed_bm = committed_storage.as_mut_ptr();
            BinnedBitmap::init_in_place(free_bm, 16);
            Bitmap::init_in_place(committed_bm, 16);

            let subproc_raw = subproc.as_mut_ptr();
            let arena_raw = arena.as_mut_ptr();
            ptr::addr_of_mut!((*arena_raw).subproc).write(NonNull::new(subproc_raw));
            ptr::addr_of_mut!((*arena_raw).slice_count).write(16);
            ptr::addr_of_mut!((*arena_raw).info_slices).write(1);
            ptr::addr_of_mut!((*arena_raw).slices_free).write(NonNull::new(free_bm));
            ptr::addr_of_mut!((*arena_raw).slices_committed).write(NonNull::new(committed_bm));
            // Pinned arena skips OS purge scheduling while still releasing free bits.
            ptr::addr_of_mut!((*arena_raw).memid).write(MemId::os(
                None,
                ReservedBytes::new(16 * ARENA_SLICE_SIZE),
                crate::allocator::memid::InitiallyCommitted(false),
                InitiallyZero(true),
                crate::allocator::memid::Pinned(true),
            ));

            let arena_ptr = ArenaRef::from_published(NonNull::new_unchecked(arena_raw));
            let range = SliceRange::new(5, 4, arena_ptr.slice_count()).expect("valid range");
            let memid = MemId::arena(
                arena_ptr,
                range,
                crate::allocator::memid::InitiallyCommitted(false),
                InitiallyZero(true),
                crate::allocator::memid::Pinned(true),
            );

            // Simulate a 2.5-slice partial commit (`2 * 64 KiB + 4096`) already charged to stats.
            let partial = 2 * ARENA_SLICE_SIZE + 4096;
            (*subproc_raw).stats().committed.increase(partial);

            let mut pending = PendingFreshPage::<P>::new(
                NonNull::new_unchecked(backing.as_mut_ptr()),
                4 * ARENA_SLICE_SIZE,
                memid,
            );
            pending.set_partial_commit_for_test(partial);
            drop(pending);

            // Slices 5 and 6 must now be marked committed; slices 7 and 8 stay uncommitted.
            let committed_ref = Bitmap::from_raw(committed_bm);
            assert!(committed_ref.all_set(5, 2));
            assert!(committed_ref.all_clear(7, 2));
            // Slices 5..9 must be returned to `slices_free`.
            assert!(BinnedBitmap::from_raw(free_bm).all_set(5, 4));
            // The sub-slice 4096-byte remainder must be deducted, leaving 2 full slices charged.
            assert_eq!(
                (*subproc_raw).stats().committed.current(),
                (2 * ARENA_SLICE_SIZE) as i64
            );
        }
    }

    /// Using arena memory past the threshold arms huge pages (arming is one-way, so this
    /// holds whatever other tests in the process have allocated).
    #[test]
    fn arena_pages_past_the_threshold_arm_huge_pages() {
        const { assert!(<P as Pal>::Memory::TRANSPARENT_HUGE_PAGES.is_some()) };
        let mut options = crate::allocator::options::OptionOverrides::<P>::lock();
        options.set_enabled(crate::allocator::options::OptionId::AllowThp, true);
        // SAFETY: each block is allocated and freed once on this thread.
        unsafe {
            // Blocks that reuse what other tests freed count for nothing, so keep going.
            let mut blocks = std::vec::Vec::new();
            while !THP_ARMED.load(Ordering::Relaxed) && blocks.len() < 512 {
                blocks.push(crate::allocator::alloc::malloc::<P>(
                    THP_ARENA_THRESHOLD / 8,
                ));
                assert!(!blocks.last().unwrap().is_null());
            }
            assert!(THP_ARMED.load(Ordering::Relaxed));
            for p in blocks {
                crate::allocator::free::free::<P>(p);
            }
        }
    }

    /// Pages that were handed out but barely used do not arm huge pages, however many there
    /// are; memory that is filled does.
    #[cfg(not(miri))]
    #[test]
    fn huge_pages_wait_for_memory_in_use() {
        const TEST: &str = "allocator::arena::claim_tests::huge_pages_wait_for_memory_in_use";
        if !is_child_running(
            "RIMALLOC_THP_USE_TEST_CHILD",
            TEST,
            &[("RIMALLOC_ALLOW_THP", "1")],
        ) {
            return;
        }

        const THREADS: usize = 24;
        // The first bins, whose pages hold many more blocks than are linked at a time.
        const BINS: usize = 27;
        const { assert!(THREADS * BINS * ARENA_SLICE_SIZE > 4 * THP_ARENA_THRESHOLD) };
        let all_hold = std::sync::Barrier::new(THREADS);
        std::thread::scope(|scope| {
            for _ in 0..THREADS {
                scope.spawn(|| {
                    // SAFETY: each block is freed once, by the thread that allocated it.
                    unsafe {
                        let blocks: [_; BINS] = core::array::from_fn(|i| {
                            crate::allocator::alloc::malloc::<P>(bin_block_size(i + 1))
                        });
                        assert!(blocks.iter().all(|p| !p.is_null()));
                        all_hold.wait();
                        for p in blocks {
                            crate::allocator::free::free::<P>(p);
                        }
                    }
                });
            }
        });
        assert!(!THP_ARMED.load(Ordering::Relaxed));

        // The memory that the threads left behind does not count when it is used again, so
        // allocate more than that.
        let bytes = THREADS * BINS * ARENA_SLICE_SIZE + 2 * THP_ARENA_THRESHOLD;
        // SAFETY: each block is freed once on this thread.
        unsafe {
            let blocks: std::vec::Vec<_> = (0..bytes / 1024)
                .map(|_| crate::allocator::alloc::malloc::<P>(1024))
                .collect();
            assert!(blocks.iter().all(|p| !p.is_null()));
            assert!(THP_ARMED.load(Ordering::Relaxed));
            assert!(
                crate::test_pal::THP_ENABLE_CALLS.load(Ordering::Relaxed) > 0,
                "arming did not ask the platform for huge pages on any arena"
            );
            for p in blocks {
                crate::allocator::free::free::<P>(p);
            }
        }
    }

    #[test]
    fn a_page_counts_as_used_when_it_is_full_or_larger_than_a_huge_page() {
        let small = ARENA_SLICE_SIZE;
        assert_eq!(thp_newly_used(small, 0, 4, 64), 0);
        assert_eq!(thp_newly_used(small, 60, 64, 64), small);
        assert_eq!(thp_newly_used(small, 0, 64, 64), small);
        let large = 2 * THP_REGION_SIZE;
        assert_eq!(thp_newly_used(large, 0, 1, 8), large / 4);
        assert_eq!(thp_newly_used(large, 7, 8, 8), 0);
        // A block with a page to itself is in use as a whole.
        assert_eq!(thp_newly_used(large, 0, 1, 1), large);
    }

    /// Arming collapses only regions whose slices are all in use, which an arena's own
    /// metadata is.
    #[test]
    fn arena_metadata_counts_as_used() {
        // SAFETY: the block is freed once.
        unsafe { crate::allocator::free::free::<P>(crate::allocator::alloc::malloc::<P>(1)) };
        let subproc = crate::allocator::init::current_subproc();
        let count = subproc.arena_count(Ordering::Acquire);
        assert!(count > 0);
        for arena in ArenaRingIter::for_subproc(subproc, count, 0) {
            assert!(arena.slices_dirty().all_set(0, arena.info_slices()));
        }
    }

    #[cfg(not(miri))]
    #[test]
    fn thp_armed_waits_for_allow_thp_and_arms_when_enabled() {
        const { assert!(<P as Pal>::Memory::TRANSPARENT_HUGE_PAGES.is_some()) };
        const TEST: &str =
            "allocator::arena::claim_tests::thp_armed_waits_for_allow_thp_and_arms_when_enabled";
        if !is_child_running(
            "RIMALLOC_THP_LATCH_TEST_CHILD",
            TEST,
            &[("RIMALLOC_ALLOW_THP", "0")],
        ) {
            return;
        }

        options::load::<P>();
        assert!(!options::thp_policy().is_enabled());
        assert!(!THP_ARMED.load(Ordering::Acquire));

        // Ensure at least one real arena exists before crossing the threshold
        // so `arm_thp_arenas()` asks for huge pages on a live mapping.
        let layout = core::alloc::Layout::from_size_align(64, 8).unwrap();
        let block = crate::Allocator::<P>::new().allocate(layout).unwrap();
        let subproc = crate::allocator::init::current_subproc();
        assert!(subproc.arena_count(Ordering::Acquire) > 0);

        // Crossing the threshold while `allow_thp == 0` must not latch `THP_ARMED`.
        subproc.thp_bytes_used::<P>(THP_ARENA_THRESHOLD);
        assert!(!THP_ARMED.load(Ordering::Acquire));
        assert_eq!(crate::test_pal::THP_ENABLE_CALLS.load(Ordering::Relaxed), 0);

        // Enabling THP afterwards must arm immediately because arena usage
        // has already reached the threshold.
        crate::Config::<P>::set_allow_thp(true);
        assert!(THP_ARMED.load(Ordering::Acquire));
        assert!(crate::test_pal::THP_ENABLE_CALLS.load(Ordering::Relaxed) > 0);

        // From then on a new mapping asks for them itself.
        assert_eq!(crate::test_pal::THP_MAPPINGS.load(Ordering::Relaxed), 0);
        crate::Config::<P>::reserve_os_memory(64 * MIB, true, true).unwrap();
        assert_eq!(crate::test_pal::THP_MAPPINGS.load(Ordering::Relaxed), 1);

        // SAFETY: `block` was allocated above with `layout`.
        unsafe { crate::Allocator::<P>::new().deallocate(block.cast(), layout) };
    }

    /// Runs `test` with a subprocess and a heap of their own, so that it can
    /// publish stub arenas without touching the process's registry.
    fn with_stub_registry(test: impl FnOnce(&'static Subproc, HeapRef<'_>)) {
        use crate::allocator::heap::{HeapMeta, HeapPtr};

        let subproc = Box::into_raw(Box::new(Subproc::new_main()));
        // SAFETY: both boxes are live and reached only through `test` until
        // they are dropped below.
        unsafe {
            let heap = Box::into_raw(Box::new(HeapMeta::new_main(NonNull::new_unchecked(
                subproc,
            ))));
            test(
                &*subproc,
                HeapRef::new_unchecked(HeapPtr::new(heap).unwrap()),
            );
            drop(Box::from_raw(heap));
            drop(Box::from_raw(subproc));
        }
    }

    /// Writes the header of an unpinned, committed stub arena of `slices`
    /// slices on `node`, ready for `Subproc::register_arena`. Its bitmaps stay
    /// unset.
    ///
    /// # Safety
    /// `raw` must be zeroed and writable for one `Arena`.
    unsafe fn init_stub_arena(
        raw: *mut Arena,
        subproc: &'static Subproc,
        node: NumaNode,
        slices: usize,
    ) {
        use crate::allocator::memid::{InitiallyCommitted, InitiallyZero, Pinned};
        use crate::allocator::scalar::AtomicPurgeExpire;

        // SAFETY: the caller's `raw` is writable for each field.
        unsafe {
            ptr::addr_of_mut!((*raw).subproc).write(Some(NonNull::from(subproc)));
            ptr::addr_of_mut!((*raw).slice_count).write(slices);
            ptr::addr_of_mut!((*raw).info_slices).write(1);
            ptr::addr_of_mut!((*raw).numa_node).write(node);
            ptr::addr_of_mut!((*raw).purge_expire).write(AtomicPurgeExpire::unscheduled());
            ptr::addr_of_mut!((*raw).memid).write(MemId::os(
                None,
                ReservedBytes::new(slices * ARENA_SLICE_SIZE),
                InitiallyCommitted(true),
                InitiallyZero(false),
                Pinned(false),
            ));
        }
    }

    #[test]
    fn multi_node_arena_selection_prefers_local_and_falls_back_on_exhaustion() {
        use core::alloc::Layout;

        use crate::allocator::config::MAX_ARENAS;

        crate::allocator::init::prepare::<P>();

        const SLICES: usize = 8;

        let backing_layout =
            Layout::from_size_align(SLICES * ARENA_SLICE_SIZE, ARENA_SLICE_ALIGN).unwrap();
        let backing0 = unsafe { std::alloc::alloc_zeroed(backing_layout) };
        let backing2 = unsafe { std::alloc::alloc_zeroed(backing_layout) };
        assert!(!backing0.is_null() && !backing2.is_null());
        let mut free0 = TestBinnedBitmap::<1>::zeroed();
        let mut comm0 = TestBitmap::<1>::zeroed();
        let mut dirty0 = TestBitmap::<1>::zeroed();
        let mut free2 = TestBinnedBitmap::<1>::zeroed();
        let mut comm2 = TestBitmap::<1>::zeroed();
        let mut dirty2 = TestBitmap::<1>::zeroed();

        // Arena 0 on Node 0 has slices 1..8 free; Arena 1 on sparse Node 2 has slices 1..2 free.
        free0.init(SLICES).init_set_range(1, SLICES - 1);
        comm0.init(SLICES).init_set_range(0, SLICES);
        dirty0.init(SLICES).init_set_range(0, SLICES);
        free2.init(SLICES).init_set_range(1, 1);
        comm2.init(SLICES).init_set_range(0, SLICES);
        dirty2.init(SLICES).init_set_range(0, SLICES);

        with_stub_registry(|subproc_ref, heap_ref| unsafe {
            for (arena, node, free_bm, comm_bm, dirty_bm) in [
                (
                    backing0.cast::<Arena>(),
                    NumaNode::Node(0),
                    free0.as_mut_ptr(),
                    comm0.as_mut_ptr(),
                    dirty0.as_mut_ptr(),
                ),
                (
                    backing2.cast::<Arena>(),
                    NumaNode::Node(2),
                    free2.as_mut_ptr(),
                    comm2.as_mut_ptr(),
                    dirty2.as_mut_ptr(),
                ),
            ] {
                init_stub_arena(arena, subproc_ref, node, SLICES);
                ptr::addr_of_mut!((*arena).slices_free).write(NonNull::new(free_bm));
                ptr::addr_of_mut!((*arena).slices_committed).write(NonNull::new(comm_bm));
                ptr::addr_of_mut!((*arena).slices_dirty).write(NonNull::new(dirty_bm));
                assert!(subproc_ref.register_arena(arena));
            }

            // NUMA-sharded `abandoned_count` avoids scanning Node 2 when only Node 0
            // has abandoned pages, while still spotting foreign pages on fallback.
            let bin = crate::allocator::scalar::Bin::new(1).unwrap();
            assert!(!heap_ref.has_abandoned(bin, NumaNode::Node(2), MatchNuma::new(true)));
            heap_ref.inc_abandoned_count(bin, NumaNode::Node(0));
            assert!(heap_ref.has_abandoned(bin, NumaNode::Node(0), MatchNuma::new(true)));
            assert!(!heap_ref.has_abandoned(bin, NumaNode::Node(2), MatchNuma::new(true)));
            assert!(heap_ref.has_abandoned(bin, NumaNode::Node(2), MatchNuma::new(false)));
            heap_ref.dec_abandoned_count(bin, NumaNode::Node(0));
            assert_eq!(heap_ref.abandoned_total(bin), 0);

            // `has_suitable_arena_since`:
            // - A Node 2 waiter that saw count=0 while Node 0 reserved (0..1) still needs its own reservation.
            let one = SliceCount::from_usize(1).unwrap();
            let too_big = SliceCount::from_usize(SLICES).unwrap();
            assert!(!has_suitable_arena_since(
                subproc_ref,
                0,
                1,
                one,
                NumaNode::Node(2),
                true
            ));
            // - Once Node 2's arena is published (0..2), another Node 2 waiter avoids double-reserving
            //   for a request it could hold, but not for one larger than the whole arena.
            assert!(has_suitable_arena_since(
                subproc_ref,
                0,
                2,
                one,
                NumaNode::Node(2),
                true
            ));
            assert!(!has_suitable_arena_since(
                subproc_ref,
                0,
                2,
                too_big,
                NumaNode::Node(2),
                true
            ));

            // Simulate a full arena registry in this isolated `Subproc` (`> MAX_ARENAS - 4`)
            // so `reserve_arena` fails cleanly without touching process-global options or OS memory.
            subproc_ref
                .arena_count_cell()
                .store(MAX_ARENAS - 3, Ordering::Release);

            // Local-only allocation for Node 2 claims from Arena 1 (Node 2), NOT Arena 0 (Node 0).
            let (_, alloc_n2) = heap_ref
                .try_alloc_arena::<P>(
                    one,
                    true,
                    true,
                    0,
                    NumaNode::Node(2),
                    PageBackingScope::LocalArenaOnly,
                )
                .expect("local Node 2 slice must be claimed");
            assert_eq!(alloc_n2.arena().numa_node(), NumaNode::Node(2));

            // Arena 1 (Node 2) is now full and registry growth is capped:
            // - `LocalArenaOnly` must return `None` (letting `alloc_regular_page`
            //   reclaim foreign abandoned pages before carving fresh foreign slices).
            assert!(
                heap_ref
                    .try_alloc_arena::<P>(
                        one,
                        true,
                        true,
                        0,
                        NumaNode::Node(2),
                        PageBackingScope::LocalArenaOnly
                    )
                    .is_none()
            );
            // - `AnyArenaAndOs` gracefully falls back to Arena 0 (Node 0) instead of OOM.
            let (_, fallback_n2) = heap_ref
                .try_alloc_arena::<P>(
                    one,
                    true,
                    true,
                    0,
                    NumaNode::Node(2),
                    PageBackingScope::AnyArenaAndOs,
                )
                .expect("foreign fallback must prevent spurious OOM");
            assert_eq!(fallback_n2.arena().numa_node(), NumaNode::Node(0));

            // Allocation for Node 0 always claims from Arena 0 (Node 0).
            let (_, alloc_n0) = heap_ref
                .try_alloc_arena::<P>(
                    one,
                    true,
                    true,
                    0,
                    NumaNode::Node(0),
                    PageBackingScope::AnyArenaAndOs,
                )
                .expect("local Node 0 slice must be claimed");
            assert_eq!(alloc_n0.arena().numa_node(), NumaNode::Node(0));
        });
        // SAFETY: the registry that held the two arenas is gone.
        unsafe {
            std::alloc::dealloc(backing0, backing_layout);
            std::alloc::dealloc(backing2, backing_layout);
        }
    }

    #[test]
    fn arena_search_distributes_uniformly_across_clustered_node_arenas() {
        use core::alloc::Layout;

        // Clustered layout: Node 0 owns [0, 1, 2], Node 2 owns [3, 4, 5].
        let nodes = [
            NumaNode::Node(0),
            NumaNode::Node(0),
            NumaNode::Node(0),
            NumaNode::Node(2),
            NumaNode::Node(2),
            NumaNode::Node(2),
        ];
        let layout = Layout::from_size_align(size_of::<Arena>(), 64).unwrap();
        let mut ptrs = [ptr::null_mut::<Arena>(); 6];
        with_stub_registry(|subproc_ref, heap_ref| unsafe {
            for (raw, node) in ptrs.iter_mut().zip(nodes) {
                *raw = std::alloc::alloc_zeroed(layout).cast::<Arena>();
                assert!(!raw.is_null());
                init_stub_arena(*raw, subproc_ref, node, 8);
                assert!(subproc_ref.register_arena(*raw));
            }

            // For Node 2 ([3, 4, 5]), `cycle = 2`, so `tseq = 0` starts on Arena 3
            // and `tseq = 1` starts on Arena 4 (zero bias toward Arena 3).
            let first_t0 = find_suitable_arena(
                heap_ref,
                0,
                MatchNuma::new(true),
                NumaNode::Node(2),
                true,
                Some,
            )
            .expect("Node 2 has arenas");
            let first_t1 = find_suitable_arena(
                heap_ref,
                1,
                MatchNuma::new(true),
                NumaNode::Node(2),
                true,
                Some,
            )
            .expect("Node 2 has arenas");
            assert_eq!(first_t0.index().get(), 3);
            assert_eq!(first_t1.index().get(), 4);
            // All 3 Node 2 arenas are visited and none of Node 0's.
            let mut visited = Vec::new();
            let _: Option<()> = find_suitable_arena(
                heap_ref,
                1,
                MatchNuma::new(true),
                NumaNode::Node(2),
                true,
                |arena| {
                    visited.push(arena.index().get());
                    None
                },
            );
            assert_eq!(visited, [4, 3, 5]);
        });
        for p in ptrs {
            // SAFETY: the registry that held the arenas is gone.
            unsafe { std::alloc::dealloc(p.cast::<u8>(), layout) };
        }
    }
}
