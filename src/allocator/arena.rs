//! Arena management

use core::mem::size_of;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::allocator::config::{
    ARENA_MAX_SIZE, ARENA_MIN_OBJ_SIZE, BIN_COUNT, MIB, PAGE_ALIGN, PAGE_MAX_OVERALLOC_ALIGN,
    PAGE_MAX_START_BLOCK_ALIGN2, PAGE_MIN_COMMIT_SIZE,
};
use crate::allocator::heap::{HeapPtr, SubprocPtr};
use crate::allocator::init::is_preloading;
use crate::allocator::memid::MemId;
use crate::allocator::options::OptionId;
use crate::allocator::os::{OsAllocation, os_has_overcommit, os_reuse};
use crate::allocator::page::{
    LARGE_MAX_OBJ_SIZE, LARGE_PAGE_SIZE, MEDIUM_MAX_OBJ_SIZE, MEDIUM_PAGE_SIZE,
    PAGE_OSPAGE_BLOCK_ALIGN2, Page, PagePtr, SMALL_MAX_OBJ_SIZE, SMALL_PAGE_SIZE,
    bin_from_block_size,
};
use crate::allocator::scalar::{ArenaIndex, DiagnosticError, SliceCount};
use crate::allocator::tracking::{track_mem_defined, track_mem_undefined};
use crate::internal::bitmap::{BCHUNK_SIZE, Bitmap};
use crate::internal::{DEBUG_MODE, align_up, alloc_debug_assert, mem_is_zero};

pub(crate) use crate::allocator::config::{
    ARENA_BCHUNK_BITS, ARENA_BIN_COUNT, ARENA_MAX_CHUNK_OBJ_SIZE, ARENA_MIN_SIZE,
    ARENA_SLICE_ALIGN, ARENA_SLICE_SHIFT, ARENA_SLICE_SIZE, META_PAGE_SIZE,
    PAGE_BLOCK_START_MAX_OFFSET, size_of_slices, slices_for_size,
};

const fn page_slice_count(page_size: usize) -> crate::allocator::scalar::SliceCount {
    let slices = slices_for_size(page_size);
    assert!(slices > 0 && slices <= u32::MAX as usize);
    match crate::allocator::scalar::SliceCount::from_usize(slices) {
        Some(count) => count,
        None => unreachable!(),
    }
}

const SMALL_PAGE_SLICE_COUNT: crate::allocator::scalar::SliceCount =
    page_slice_count(SMALL_PAGE_SIZE);
const MEDIUM_PAGE_SLICE_COUNT: crate::allocator::scalar::SliceCount =
    page_slice_count(MEDIUM_PAGE_SIZE);
const LARGE_PAGE_SLICE_COUNT: crate::allocator::scalar::SliceCount =
    page_slice_count(LARGE_PAGE_SIZE);

mod abandoned;
pub(crate) mod meta;
mod metadata;
pub(crate) mod model;
pub(crate) mod os_memory;
mod purge;

#[cfg(rimalloc_pal = "hooks")]
pub(crate) use metadata::arena_max_slice_count;
pub(crate) use model::{
    AllowPinned, Arena, ArenaAllocation, ArenaPages, ArenaPtr, MatchNuma, PageArenaMembership,
    SliceRange,
};
#[cfg(rimalloc_pal = "hooks")]
pub(crate) use os_memory::manage_os_memory;
use os_memory::{ArenaOsAllocRequest, arena_os_alloc_aligned};
pub(crate) use os_memory::{arena_eager_commit_enabled, reserve_os_memory};
pub(crate) use purge::{PurgeMode, VisitScope, arenas_free_slices};

fn arena_max_object_size() -> usize {
    let max_size = align_up(OptionId::ArenaMaxObjectSize.get_size(), ARENA_SLICE_SIZE);
    if max_size <= ARENA_MIN_OBJ_SIZE {
        ARENA_MIN_OBJ_SIZE
    } else if max_size >= ARENA_MAX_SIZE - BCHUNK_SIZE {
        ARENA_MAX_SIZE - BCHUNK_SIZE
    } else {
        max_size
    }
}

/// Exclusive claim on a range cleared from an arena's free-slice bitmap.
///
/// Dropping an unpublished claim atomically returns the range to the free
/// bitmap. Dirty and committed state are deliberately not rolled back, matching
/// the allocator's existing failed-commit semantics.
struct ClaimedArenaSlices {
    allocation: crate::allocator::arena::ArenaAllocation,
}

impl ClaimedArenaSlices {
    /// # Safety
    ///
    /// `arena` and its free bitmap must remain initialized and live until this
    /// claim is published or dropped, with concurrent arena teardown excluded.
    unsafe fn try_claim(arena: ArenaPtr, slice_count: SliceCount, tseq: usize) -> Option<Self> {
        let count = slice_count.get() as usize;
        // SAFETY: the caller guarantees live arena metadata and free bitmap;
        // the bitmap operation atomically transfers one matching range.
        let slices_free = unsafe { arena.slices_free() };
        let start = slices_free.try_find_and_clear(tseq, count)?;

        let arena_slices = unsafe { arena.slice_count() };
        let Ok(range) = crate::allocator::arena::SliceRange::new(start, count, arena_slices) else {
            alloc_debug_assert!(false);
            // SAFETY: the successful bitmap claim above owns this exact range,
            // so failure to represent it must return those bits before exit.
            slices_free.set_range(start, count);
            return None;
        };
        // SAFETY: `range` is a checked range in this initialized arena.
        let memid = unsafe { arena.create_memid(range) };
        Some(Self {
            allocation: crate::allocator::arena::ArenaAllocation::new(arena, range, memid),
        })
    }

    #[inline(always)]
    fn arena(&self) -> ArenaPtr {
        self.allocation.arena()
    }

    #[inline(always)]
    fn range(&self) -> crate::allocator::arena::SliceRange {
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
    fn publish(self) -> crate::allocator::arena::ArenaAllocation {
        let claim = core::mem::ManuallyDrop::new(self);
        claim.allocation
    }
}

impl Drop for ClaimedArenaSlices {
    fn drop(&mut self) {
        let range = self.range();
        // SAFETY: an unpublished value exclusively owns this exact cleared
        // free-bitmap range, and its construction contract keeps the bitmap
        // live through this drop.
        unsafe { self.arena().slices_free() }.set_range(range.start_usize(), range.count_usize());
    }
}

struct PendingFreshPage {
    start: core::ptr::NonNull<u8>,
    alloc_size: usize,
    memid: MemId,
    heap_page_bit: Option<(core::ptr::NonNull<ArenaPages>, usize)>,
    separate_page_meta: Option<PagePtr>,
    partial_commit: usize,
}

impl PendingFreshPage {
    /// # Safety
    ///
    /// `start` must be a live allocation described by `alloc_size` and `memid`.
    /// Its arena/heap metadata must outlive this pending value, with concurrent
    /// teardown excluded.
    unsafe fn new(start: *mut u8, alloc_size: usize, memid: MemId) -> Self {
        // SAFETY: required by this constructor's contract.
        let start = unsafe { core::ptr::NonNull::new_unchecked(start) };
        Self {
            start,
            alloc_size,
            memid,
            heap_page_bit: None,
            separate_page_meta: None,
            partial_commit: 0,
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

    /// # Safety
    /// `arena_pages` must remain live until publication or rollback, and this
    /// pending allocation must exclusively own its currently clear page bit.
    unsafe fn install_heap_page_bit(
        &mut self,
        arena_pages: NonNull<ArenaPages>,
        index: usize,
    ) -> bool {
        // SAFETY: the caller provides a live heap arena-pages bitmap and the
        // allocation's checked arena slice index. A true result proves this
        // transaction changed the bit from clear to set.
        if !unsafe { Bitmap::from_raw((*arena_pages.as_ptr()).pages) }.set_bit(index) {
            alloc_debug_assert!(false);
            return false;
        }
        self.heap_page_bit = Some((arena_pages, index));
        true
    }

    /// # Safety
    /// `page` must identify the live separate metadata slot for this pending
    /// allocation. The transaction must exclusively own its initialization,
    /// and the slot must remain writable through publication or rollback.
    #[inline(always)]
    unsafe fn set_separate_page_meta(&mut self, page: PagePtr) {
        self.separate_page_meta = Some(page);
    }

    #[inline(always)]
    fn set_partial_commit(&mut self, committed: usize) {
        self.partial_commit = committed;
    }

    /// # Safety
    /// The pending page metadata and ownership word must be fully initialized,
    /// and the page-map lifecycle must remain initialized through registration.
    unsafe fn register(self, page: PagePtr) -> Option<RegisteredFreshPage> {
        // SAFETY: the caller guarantees initialized live page metadata.
        if unsafe { page.register_in_page_map() } {
            Some(RegisteredFreshPage {
                _pending: self,
                page,
            })
        } else {
            None
        }
    }

    #[cold]
    #[inline(never)]
    /// # Safety
    /// This may be called exactly once, and only while this value is being
    /// dropped. It releases every resource still owned by the transaction
    /// without disarming the fields.
    unsafe fn rollback(&mut self) {
        if let Some((arena_pages, index)) = self.heap_page_bit {
            // SAFETY: the transaction installed and still owns this exact bit.
            unsafe { Bitmap::from_raw((*arena_pages.as_ptr()).pages) }.clear_bit(index);
        }
        if self.partial_commit > 0
            && let Some(arena_memid) = self.memid.as_arena()
        {
            let arena = arena_memid.arena();
            let slice_index = arena_memid.range().start_usize();
            let full_slices = self.partial_commit / ARENA_SLICE_SIZE;
            if full_slices > 0 {
                // SAFETY: the transaction still exclusively owns this arena slice range.
                let _ = unsafe { arena.slices_committed() }.set_range(slice_index, full_slices);
            }
            let extra = self.partial_commit % ARENA_SLICE_SIZE;
            if extra > 0 {
                // SAFETY: the live arena names its subprocess statistics.
                unsafe { (*arena.subproc().stats()).committed.decrease(extra) };
            }
        }
        if let Some(page) = self.separate_page_meta {
            // SAFETY: the pending allocation exclusively initialized this
            // arena-owned metadata slot, which outlives the transaction.
            unsafe { crate::pal::memset_fast(page.as_ptr().cast::<u8>(), 0, size_of::<Page>()) };
        }
        // SAFETY: the transaction still owns this allocation and its memid.
        unsafe { arenas_free_slices(self.start(), self.alloc_size, self.memid()) };
    }
}

impl Drop for PendingFreshPage {
    fn drop(&mut self) {
        // SAFETY: Drop runs exactly once and does not access the transaction
        // after rollback releases its remaining resources.
        unsafe { self.rollback() };
    }
}

struct RegisteredFreshPage {
    _pending: PendingFreshPage,
    page: PagePtr,
}

impl RegisteredFreshPage {
    #[inline(always)]
    fn publish(self) -> crate::allocator::page::PageHandle<crate::allocator::page::Uninit> {
        let registered = core::mem::ManuallyDrop::new(self);
        // SAFETY: registration publishes fully prepared page metadata, while
        // this consuming boundary retains exclusive initialization ownership.
        unsafe {
            crate::allocator::page::PageHandle::<crate::allocator::page::Uninit>::new_unchecked(
                registered.page,
            )
        }
    }
}

impl Drop for RegisteredFreshPage {
    fn drop(&mut self) {
        // SAFETY: construction proves this exact page is registered; the
        // pending allocation remains live until its field drops afterward.
        unsafe { self.page.unregister_from_page_map() };
    }
}

impl ArenaPtr {
    /// # Safety
    /// `self` must identify live initialized registered arena metadata whose free, dirty, committed,
    /// and accounting bitmap backing remains live through the claim. Its reserved slice backing and
    /// subprocess stats must remain valid, and teardown must not race. Concurrent allocation attempts
    /// are permitted through the bitmap claim protocol. When `commit` is true, the claimed OS range must
    /// remain suitable for the arena commit/reuse and tracking operations until publication completes;
    /// any stored commit callback and its opaque argument must remain valid for synchronous invocation
    /// and the callback must not unwind.
    unsafe fn try_alloc_at(
        self,
        slice_count: crate::allocator::scalar::SliceCount,
        commit: bool,
        tseq: usize,
    ) -> Option<(NonNull<u8>, crate::allocator::arena::ArenaAllocation)> {
        // SAFETY: arena allocation excludes concurrent teardown and keeps the
        // arena bitmap live until the claim is published or rolled back.
        let mut claim = unsafe { ClaimedArenaSlices::try_claim(self, slice_count, tseq)? };
        let slice_count = slice_count.get() as usize;
        let range = claim.range();
        let slice_index = range.start_usize();

        let p = unsafe { self.slice_start(slice_index) }.as_non_null();
        // Where the OS overcommits, an eagerly committed arena's memory is not counted as committed
        // when it is reserved: a committed slice is counted the first time it is handed out, here.
        // (A slice that is not committed is counted when it is committed, below.) This has to be
        // read before the dirty bits are set. An arena that did not start out zeroed keeps no dirty
        // bits, so every use of its committed slices counts as the first.
        // SAFETY: the claim keeps this range's bits in the live arena's bitmaps stable, and the
        // arena prefix and OS configuration stay initialized for the allocation epoch.
        let slices_committed = unsafe { self.slices_committed() };
        let slices_dirty = unsafe { self.slices_dirty() };
        let arena_memid = unsafe { self.memid() };
        let initially_zero = arena_memid.initially_zero();
        let already_committed = slices_committed.popcount_range(slice_index, slice_count);
        let mut first_use_of_committed = 0usize;
        if already_committed > 0 && os_has_overcommit() && !arena_memid.is_pinned() {
            if !initially_zero {
                first_use_of_committed = already_committed;
            } else if already_committed == slice_count {
                first_use_of_committed =
                    slice_count - slices_dirty.popcount_range(slice_index, slice_count);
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
                let is_zero = slices_dirty.set_range(slice_index, slice_count);
                claim.memid_mut().set_initially_zero(is_zero);
            }
        };
        let commit_run =
            |run_start: usize, run_len: usize| -> Option<crate::allocator::memid::InitiallyZero> {
                let Ok(sub_range) =
                    crate::allocator::arena::SliceRange::new(run_start, run_len, unsafe {
                        self.slice_count()
                    })
                else {
                    alloc_debug_assert!(false);
                    return None;
                };
                let is_zero = unsafe {
                    self.commit_range(
                        sub_range,
                        crate::allocator::memid::CommittedBytes::new(size_of_slices(run_len)),
                    )
                }?;
                let _ = slices_committed.set_range(run_start, run_len);
                Some(is_zero)
            };
        let charge_first_use = || {
            if first_use_of_committed > 0 {
                // SAFETY: the live arena's subprocess statistics are updated atomically.
                unsafe {
                    (*self.subproc().stats())
                        .committed
                        .increase(size_of_slices(first_use_of_committed));
                }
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
                        core::ops::ControlFlow::Continue(())
                    } else {
                        core::ops::ControlFlow::Break(())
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
                    crate::allocator::options::error_message(
                        DiagnosticError::Corruption,
                        format_args!(
                            "internal error: arena allocation was not zero-initialized!\n"
                        ),
                    );
                    claim.memid_mut().set_initially_zero(false);
                }
            } else {
                unsafe { os_reuse(p.as_ptr(), size_of_slices(slice_count)) };
                mark_dirty(&mut claim);
            }
            charge_first_use();

            claim.memid_mut().set_initially_committed(true);

            if claim.memid().initially_zero() {
                unsafe { track_mem_defined(p.as_ptr(), slice_count * ARENA_SLICE_SIZE) };
            } else {
                // SAFETY: the published claim owns this live slice range, which tracking transitions to
                // undefined before the allocation becomes visible.
                unsafe { track_mem_undefined(p.as_ptr(), slice_count * ARENA_SLICE_SIZE) };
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
                    let run_p = unsafe { self.slice_start(run_start).as_ptr() };
                    let run_size = size_of_slices(run_len);
                    if unsafe { crate::allocator::os::os_decommit_effective(run_p, run_size) } {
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

        alloc_debug_assert!(unsafe { self.slices_free().all_clear(slice_index, slice_count) });
        if commit {
            alloc_debug_assert!(slices_committed.all_set(slice_index, slice_count));
            alloc_debug_assert!(claim.memid().initially_committed());
        }
        alloc_debug_assert!(slices_dirty.all_set(slice_index, slice_count));

        Some((p, claim.publish()))
    }

    /// # Safety
    /// `self` must remain live registered arena metadata with stable MemId,
    /// pinned, and NUMA fields during the check. Registry/backing teardown or relinking must not race; allocator
    /// protocol bitmap updates are permitted.
    unsafe fn matches_request(
        self,
        match_numa: crate::allocator::arena::MatchNuma,
        numa_node: crate::allocator::scalar::NumaNode,
        allow_pinned: crate::allocator::arena::AllowPinned,
    ) -> bool {
        // SAFETY: the function contract keeps the registered arena prefix and its
        // initialized MemId pinned flag readable for this snapshot.
        if !allow_pinned.get() && unsafe { self.memid().is_pinned() } {
            return false;
        }
        // SAFETY: the live stable arena prefix keeps its NUMA node readable.
        let arena_numa = unsafe { self.numa_node() };
        arena_numa.is_suitable_for(numa_node) == match_numa.get()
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

/// Zero-cost ring iterator over a subprocess's published arena registry in
/// allocation or purge preference order.
pub(super) struct ArenaRingIter {
    subproc: Option<SubprocPtr>,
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
    ///
    /// # Safety
    /// `heap` must remain live and initialized with a stable subprocess
    /// association and registry for the lifetime of the iterator.
    pub(super) unsafe fn for_heap(heap: HeapPtr, tseq: usize) -> Self {
        let Some(subproc) = (unsafe { heap.subproc() }) else {
            alloc_debug_assert!(false);
            return Self::empty();
        };
        let (hseq, hcount) = unsafe {
            (
                heap.heap_seq(),
                subproc.heap_count_cell().load(Ordering::Relaxed),
            )
        };
        let count = unsafe { subproc.arena_count(core::sync::atomic::Ordering::Relaxed) };
        let cycle = count.saturating_sub(1);
        let Some(arena_cycle_idx) = ArenaIndex::from_usize(cycle) else {
            alloc_debug_assert!(false);
            return Self::empty();
        };
        let start = arena_start_index(hseq, hcount, tseq, arena_cycle_idx).get() as usize;
        Self {
            subproc: Some(subproc),
            count,
            cycle,
            start,
            offset: 0,
        }
    }

    /// Iterate `0..max_arena` on `subproc` starting at `start` and wrapping once.
    ///
    /// # Safety
    /// `subproc` and its registry must remain live for the lifetime of the iterator.
    pub(super) unsafe fn for_subproc(subproc: SubprocPtr, max_arena: usize, start: usize) -> Self {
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
    type Item = ArenaPtr;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let subproc = self.subproc?;
        while self.offset < self.count {
            let i = self.offset;
            self.offset += 1;
            let idx = if i < self.cycle {
                let mut idx = i + self.start;
                if idx >= self.cycle {
                    idx -= self.cycle;
                }
                idx
            } else {
                i
            };
            let Some(arena_idx) = ArenaIndex::from_usize(idx) else {
                alloc_debug_assert!(false);
                continue;
            };
            if let Some(arena) = unsafe { subproc.arena_at(arena_idx) } {
                return Some(arena);
            }
        }
        None
    }
}

/// Iterate arenas matching the requested pinned and NUMA policy.
///
/// # Safety
/// Same registry stability requirements as [`ArenaRingIter::for_heap`], plus
/// each arena's pinned and NUMA fields must remain stable during filtering.
unsafe fn suitable_arenas(
    heap: HeapPtr,
    tseq: usize,
    match_numa: bool,
    numa_node: crate::allocator::scalar::NumaNode,
    allow_large: bool,
) -> impl Iterator<Item = ArenaPtr> {
    let match_numa = crate::allocator::arena::MatchNuma::new(match_numa);
    let allow_pinned = crate::allocator::arena::AllowPinned::new(allow_large);
    unsafe { ArenaRingIter::for_heap(heap, tseq) }
        .filter(move |&arena| unsafe { arena.matches_request(match_numa, numa_node, allow_pinned) })
}

impl HeapPtr {
    /// # Safety
    /// `self` must remain live and initialized with a stable subprocess association. The heap/subprocess,
    /// arena registry, every visited arena, and its bitmap/backing storage must remain live; teardown or
    /// registry relinking must not race. Concurrent slice claims and registry growth are permitted
    /// through their allocator protocols. When `commit` is true, any stored commit callback and opaque
    /// argument must remain valid for synchronous invocation and the callback must not unwind.
    unsafe fn try_find_free_arena(
        self,
        slice_count: crate::allocator::scalar::SliceCount,
        alignment: crate::allocator::scalar::Alignment,
        commit: bool,
        allow_large: bool,
        tseq: usize,
        numa_node: crate::allocator::scalar::NumaNode,
    ) -> Option<(NonNull<u8>, crate::allocator::arena::ArenaAllocation)> {
        alloc_debug_assert!(alignment.get() <= ARENA_SLICE_ALIGN);
        if alignment.get() > ARENA_SLICE_ALIGN {
            return None;
        }

        let found = unsafe { suitable_arenas(self, tseq, true, numa_node, allow_large) }
            .find_map(|arena| unsafe { arena.try_alloc_at(slice_count, commit, tseq) });
        if found.is_some() || numa_node.is_any() {
            return found;
        }

        unsafe { suitable_arenas(self, tseq, false, numa_node, allow_large) }
            .find_map(|arena| unsafe { arena.try_alloc_at(slice_count, commit, tseq) })
    }

    /// # Safety
    /// `self` must remain live and initialized with a stable subprocess association. The heap/subprocess,
    /// arena registry, and visited arena metadata/backing must remain live; teardown and registry
    /// relinking must not race.
    /// Concurrent arena claims and registry growth remain permitted through their allocator protocols.
    /// When `commit` is true, any stored commit callback and opaque argument must remain valid for
    /// synchronous invocation and the callback must not unwind.
    unsafe fn try_alloc_arena(
        self,
        slice_count: crate::allocator::scalar::SliceCount,
        alignment: crate::allocator::scalar::Alignment,
        commit: bool,
        allow_large: bool,
        tseq: usize,
        numa_node: crate::allocator::scalar::NumaNode,
    ) -> Option<(NonNull<u8>, crate::allocator::arena::ArenaAllocation)> {
        alloc_debug_assert!(alignment.get() <= ARENA_SLICE_ALIGN);
        if (slice_count.get() as usize).saturating_mul(ARENA_SLICE_SIZE) > ARENA_MAX_SIZE {
            return None;
        }
        // SAFETY: the allocator call contract keeps the borrowed heap, its subprocess registry, and
        // visited arenas live; the returned allocation value is initialized only after a successful
        // bitmap claim.
        if let Some((p, allocation)) = unsafe {
            self.try_find_free_arena(slice_count, alignment, commit, allow_large, tseq, numa_node)
        } {
            return Some((p, allocation));
        }
        if is_preloading() {
            return None;
        }
        if OptionId::DisallowOsAlloc.is_enabled() {
            return None;
        }

        let Some(subproc) = (unsafe { self.subproc() }) else {
            alloc_debug_assert!(false);
            return None;
        };
        // SAFETY: the function contract keeps the subprocess and initialized arena-count atomic live.
        let arena_count = unsafe { subproc.arena_count(core::sync::atomic::Ordering::Relaxed) };
        {
            // SAFETY: the live subprocess owns this initialized reserve lock; the guard serializes
            // registry growth and releases the same lock at scope exit.
            let _lock = unsafe { subproc.arena_reserve_lock() }.lock();
            // SAFETY: the held reserve lock stabilizes registry growth while the live subprocess count
            // is compared with the pre-lock snapshot.
            if arena_count == unsafe { subproc.arena_count(core::sync::atomic::Ordering::Relaxed) }
            {
                // SAFETY: the reserve lock and function contract keep the subprocess registry/stats live;
                // reserve callbacks remain valid and non-unwinding for the synchronous growth attempt.
                let _ = unsafe {
                    subproc.reserve_arena(
                        crate::allocator::memid::ReservedBytes::new(size_of_slices(
                            slice_count.get() as usize,
                        )),
                        crate::allocator::scalar::NumaNode::Any,
                        allow_large,
                    )
                };
            }
        }

        // SAFETY: after reserve growth, the allocator contract still keeps the heap registry and arenas
        // live for a second synchronous claim attempt.
        unsafe {
            self.try_find_free_arena(slice_count, alignment, commit, allow_large, tseq, numa_node)
        }
    }

    /// # Safety
    /// `size` must be nonzero. `self` must be a live initialized
    /// borrowed heap with a stable subprocess association. Allocator OS state and
    /// every stored arena commit or primitive allocation callback and opaque argument
    /// must remain valid for synchronous invocation and must not unwind. Heap,
    /// subprocess, arena registry, and backing teardown must not race; concurrent
    /// arena claims and growth may proceed through their atomic protocols.
    #[inline(never)]
    pub(crate) unsafe fn alloc_aligned_from_arenas(
        self,
        size: usize,
        alignment: usize,
        commit: bool,
        allow_large: bool,
    ) -> Option<OsAllocation> {
        alloc_debug_assert!(size > 0);

        if let Ok(layout) = crate::allocator::layout::LayoutRequest::aligned_at(
            size,
            alignment,
            0,
            crate::allocator::layout::Zeroed::No,
        ) {
            let req_size = layout.requested();
            let req_align = layout.alignment();
            let req_align_raw = req_align.map_or(0, crate::allocator::scalar::Alignment::get);
            if !OptionId::DisallowArenaAlloc.is_enabled()
                && req_size.get() >= ARENA_MIN_OBJ_SIZE
                && req_size.get() <= arena_max_object_size()
                && req_align_raw <= ARENA_SLICE_ALIGN
                && let Some(slice_count) = crate::allocator::scalar::SliceCount::from_usize(
                    slices_for_size(req_size.get()),
                )
            {
                let arena_alignment = req_align.unwrap_or_else(|| unsafe {
                    crate::allocator::scalar::Alignment::new_unchecked(1)
                });
                // SAFETY: the function contract keeps the heap association, registry, and
                // visited arena backing live while the allocation result is produced.
                if let Some((p, allocation)) = unsafe {
                    self.try_alloc_arena(
                        slice_count,
                        arena_alignment,
                        commit,
                        allow_large,
                        0,
                        crate::allocator::scalar::NumaNode::Any,
                    )
                } {
                    return Some(OsAllocation {
                        ptr: p,
                        memid: allocation.memid(),
                    });
                }
            }
        }

        // SAFETY: the contract keeps OS configuration and callbacks live for this
        // synchronous fallback attempt.
        unsafe {
            arena_os_alloc_aligned(
                ArenaOsAllocRequest {
                    size,
                    alignment,
                    align_offset: 0,
                },
                commit,
                allow_large,
            )
        }
    }
}

impl crate::allocator::thread_heap::ThreadHeapLocal {
    /// Search the current heap's suitable arenas for a matching abandoned page and
    /// return its claimed ownership capability.
    ///
    /// # Safety
    /// `self` must identify the current thread's live initialized thread heap, with
    /// its heap/TLD association and heap arena-page table stable for this operation.
    /// The heap, subprocess arena registry, matching arena metadata/backing, page
    /// metadata, encoding keys, abandoned counters, and local stats must remain
    /// live; the current thread must exclusively own local `theap` and stats
    /// mutation. Teardown or non-protocol relinking must not race. Every page
    /// selectable from the chosen abandoned bitmap must have this `block_size` and
    /// a live arena MemId range of exactly `slice_count`; the abandoned, free,
    /// committed, and dirty bitmaps must be initialized and cover that range.
    /// Competing abandoned claims and remote frees may proceed only through their
    /// atomic protocols. Callbacks and diagnostics reached while collecting the
    /// claimed page must remain valid, non-reentrant for these objects, and
    /// non-unwinding. A successful return is the sole ownership capability for the
    /// claimed page; `None` retains no claim.
    unsafe fn try_find_abandoned_page(
        self,
        slice_count: crate::allocator::scalar::SliceCount,
        block_size: crate::allocator::scalar::BlockSize,
    ) -> Option<crate::allocator::page::OwnedAbandonedPage> {
        // SAFETY: the raw contract keeps the current thread heap and its associated
        // borrowed heap live for this synchronous arena search.
        let Some(heap_ptr) = (unsafe { self.ptr().heap() }) else {
            alloc_debug_assert!(false);
            return None;
        };
        // SAFETY: the caller keeps the thread heap's initialized TLD association
        // live and stable while its thread sequence is read.
        let tseq = unsafe { self.ptr().tld_local().thread_seq() };
        let slice_count_usize = slice_count.get() as usize;

        let bin = bin_from_block_size(block_size);
        alloc_debug_assert!(bin.as_usize() < BIN_COUNT);
        // SAFETY: the live heap prefix contains this bin's initialized atomic
        // abandoned count; concurrent updates use the same atomic protocol.
        if unsafe {
            heap_ptr
                .abandoned_count_cell(bin)
                .load(core::sync::atomic::Ordering::Relaxed)
        } == 0
        {
            return None;
        }

        let any_numa = crate::allocator::scalar::NumaNode::Any;
        for arena in unsafe { suitable_arenas(heap_ptr, tseq, true, any_numa, true) } {
            // SAFETY: the iterator keeps the registered arena and heap stable while
            // loading this arena's published page table.
            let Some(arena_pages) = (unsafe { heap_ptr.arena_pages(arena) }) else {
                continue;
            };
            // SAFETY: the non-null published table contains the initialized
            // abandoned bitmap for the checked block-size bin.
            let bitmap = unsafe {
                Bitmap::from_raw((*arena_pages.as_ptr()).pages_abandoned[bin.as_usize()])
            };
            let Some(slice_index) = bitmap.try_find_and_claim(tseq, |idx| unsafe {
                ArenaPtr::try_claim_abandoned_at(idx, arena)
            }) else {
                continue;
            };
            // SAFETY: the live bitmap's atomic claim transfers ownership of
            // one matching abandoned page; this epoch projects and records it.
            let owned_page = unsafe {
                let page = arena.page_at_slice(slice_index);
                alloc_debug_assert!(page.is_owned());
                alloc_debug_assert!(page.is_abandoned());
                alloc_debug_assert!(heap_ptr.has_page(arena, page));
                heap_ptr
                    .abandoned_count_cell(bin)
                    .fetch_sub(1, core::sync::atomic::Ordering::Relaxed);
                let stats = &mut *self.ptr().stats();
                stats.pages_reclaim_on_alloc.increase(1);
                stats.pages_abandoned.decrease(1);
                crate::allocator::page::OwnedAbandonedPage::new_unchecked(page)
            };
            let page_ptr = owned_page.page();
            // SAFETY: the owned claim keeps this abandoned page's local and
            // remote free-list metadata live through collection.
            unsafe { owned_page.collect_free_lists(false) };
            // SAFETY: the claimed page and arena membership keep this exact
            // range's free bitmap live for the assertion-only check.
            alloc_debug_assert!(unsafe {
                arena
                    .slices_free()
                    .all_clear(slice_index, slice_count_usize)
            });
            // SAFETY: claimed ownership stabilizes the initialized page
            // commitment field for this assertion-only snapshot.
            let committed = unsafe { page_ptr.slice_committed() };
            alloc_debug_assert!(
                committed.is_some()
                    // SAFETY: the live arena membership covers this exact
                    // committed-bitmap range during the claim.
                    || unsafe { arena.slices_committed().all_set(slice_index, slice_count_usize) }
            );
            // SAFETY: the live arena membership covers this exact dirty
            // bitmap range during the claim.
            alloc_debug_assert!(unsafe {
                arena.slices_dirty().all_set(slice_index, slice_count_usize)
            });
            // SAFETY: the owned abandoned page preserves geometry and
            // backing through these assertion-only metadata reads.
            unsafe {
                alloc_debug_assert!(crate::allocator::ptr::ptr_is_aligned(
                    page_ptr.slice_start(),
                    PAGE_ALIGN
                ));
                alloc_debug_assert!(
                    crate::allocator::page_map::lookup_page(page_ptr.start().as_ptr())
                        == Some(page_ptr)
                );
                alloc_debug_assert!(page_ptr.block_size().get() == block_size.get());
                alloc_debug_assert!(!page_ptr.is_full());
            }
            return Some(owned_page);
        }
        None
    }

    /// # Safety
    /// `self` must identify the current thread's live initialized thread heap, with exclusive local
    /// access to its heap/TLD association and arena-page table. Its heap, TLD, subprocess arena registry,
    /// page map, and any allocated arena or OS backing must remain live and stable through construction;
    /// teardown or non-protocol relinking must not race. Stored arena commit and primitive OS callbacks,
    /// including their opaque arguments, must remain valid for synchronous invocation and must not unwind.
    /// `slice_count` must describe a nonzero page allocation, and `block_alignment` must be zero or a
    /// valid allocator alignment; its value alone determines arena versus OS-aligned policy.
    unsafe fn alloc_fresh_page_backing(
        self,
        slice_count: crate::allocator::scalar::SliceCount,
        block_alignment: Option<crate::allocator::scalar::Alignment>,
        commit: bool,
    ) -> Option<PendingFreshPage> {
        let block_alignment = block_alignment.map_or(0, crate::allocator::scalar::Alignment::get);
        let os_align = block_alignment > PAGE_MAX_OVERALLOC_ALIGN;
        let allow_large = true;
        let page_alignment = ARENA_SLICE_ALIGN;
        // SAFETY: the caller keeps the current thread heap's initialized TLD
        // association live and stable throughout the allocation attempt.
        let tld = unsafe { self.ptr().tld_local() };
        // SAFETY: the live TLD keeps its initialized NUMA policy readable.
        let numa_node = unsafe { tld.numa_node() };

        let slice_count_usize = slice_count.get() as usize;
        let alloc_size = size_of_slices(slice_count_usize);
        let arena_pending = if !OptionId::DisallowArenaAlloc.is_enabled()
            && !os_align
            && slice_count_usize <= arena_max_object_size() / ARENA_SLICE_SIZE
        {
            // SAFETY: the fresh-area contract keeps the current thread heap and its
            // borrowed heap association live for this synchronous allocation attempt.
            let Some(heap_ptr) = (unsafe { self.ptr().heap() }) else {
                alloc_debug_assert!(false);
                return None;
            };
            // SAFETY: the fixed arena page alignment is nonzero and power-of-two.
            let page_alignment =
                unsafe { crate::allocator::scalar::Alignment::new_unchecked(page_alignment) };
            // SAFETY: the live initialized TLD remains stable under current-thread ownership.
            let thread_seq = unsafe { tld.thread_seq() };
            // SAFETY: the fresh-page contract keeps the heap/TLD association, arena registry, and
            // backing live while the owned allocation result is produced.
            let arena_allocation = unsafe {
                heap_ptr.try_alloc_arena(
                    slice_count,
                    page_alignment,
                    commit,
                    allow_large,
                    thread_seq,
                    numa_node,
                )
            };
            if let Some((arena_start, allocation)) = arena_allocation {
                let arena = allocation.arena();
                let range = allocation.range();
                let memid = allocation.memid();
                // SAFETY: successful arena allocation returned live backing and a
                // matching memid owned by this pending transaction.
                let mut pending =
                    unsafe { PendingFreshPage::new(arena_start.as_ptr(), alloc_size, memid) };
                // SAFETY: the owned arena allocation preserves its registered arena
                // identity and exact range; the live heap table is ensured before
                // the page start bit becomes visible.
                if let Some(arena_pages) = unsafe { heap_ptr.ensure_arena_pages(arena) }
                    && unsafe { pending.install_heap_page_bit(arena_pages, range.start_usize()) }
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
        } else {
            let request = if os_align {
                ArenaOsAllocRequest {
                    size: alloc_size,
                    alignment: block_alignment,
                    align_offset: page_alignment,
                }
            } else {
                ArenaOsAllocRequest {
                    size: alloc_size,
                    alignment: page_alignment,
                    align_offset: 0,
                }
            };
            // OS-backed fallback pages do not support arena slice-level
            // commit-on-demand, so always request committed backing here.
            // SAFETY: the fresh-area contract keeps OS state and callbacks live for the synchronous allocation result.
            let alloc = unsafe { arena_os_alloc_aligned(request, true, allow_large) }?;
            // SAFETY: the OS allocator returned this live allocation and matching
            // memid; both are now exclusively owned by the pending transaction.
            unsafe { PendingFreshPage::new(alloc.as_ptr(), alloc_size, alloc.memid) }
        };
        let start = pending.start();
        alloc_debug_assert!(crate::allocator::ptr::ptr_is_aligned(start, PAGE_ALIGN));
        alloc_debug_assert!(
            !os_align
                || crate::allocator::ptr::ptr_is_aligned(
                    unsafe { start.add(page_alignment) },
                    block_alignment
                )
        );
        Some(pending)
    }
}

const fn page_info_size() -> usize {
    align_up(size_of::<Page>(), 16)
}

fn page_block_start_offset(
    block_size: crate::allocator::scalar::BlockSize,
    os_align: bool,
) -> usize {
    let block_size = block_size.get();
    if os_align {
        return PAGE_ALIGN;
    }
    let os_page_size = crate::allocator::os::os_page_size_typed().get();
    if block_size.is_multiple_of(os_page_size)
        && (os_page_size <= PAGE_ALIGN / 4
            || (cfg!(feature = "guarded")
                && os_page_size <= PAGE_ALIGN
                && block_size > os_page_size))
    {
        align_up(page_info_size(), os_page_size)
    } else if block_size.is_power_of_two() && block_size <= PAGE_MAX_START_BLOCK_ALIGN2 {
        align_up(page_info_size(), block_size)
    } else if block_size.is_multiple_of(PAGE_OSPAGE_BLOCK_ALIGN2) {
        align_up(page_info_size(), PAGE_OSPAGE_BLOCK_ALIGN2)
    } else {
        page_info_size()
    }
}

impl crate::allocator::thread_heap::ThreadHeapLocal {
    /// Allocate, initialize, register, and publish one fresh uninitialized page.
    ///
    /// # Safety
    /// `self` must identify the current thread's live initialized thread heap, with
    /// exclusive local access to page metadata initialization and stats publication.
    /// `slice_count` must describe a nonzero allocation large enough for the requested
    /// nonzero `block_size`; `block_alignment` must be zero or a valid allocator
    /// alignment. The heap/TLD association, arena registry and page tables, page map,
    /// allocator OS state, backing memory, and stored callbacks/arguments must remain
    /// live and stable through rollback or publication. Synchronous callbacks must
    /// not unwind; teardown and non-protocol metadata mutation must not race.
    unsafe fn alloc_fresh_page(
        self,
        slice_count: crate::allocator::scalar::SliceCount,
        block_size: crate::allocator::scalar::BlockSize,
        block_alignment: Option<crate::allocator::scalar::Alignment>,
        commit: bool,
    ) -> Option<crate::allocator::page::PageHandle<crate::allocator::page::Uninit>> {
        let block_size_raw = block_size.get();
        let block_alignment_raw =
            block_alignment.map_or(0, crate::allocator::scalar::Alignment::get);
        let os_align = block_alignment_raw > PAGE_MAX_OVERALLOC_ALIGN;
        let slice_count_usize = slice_count.get() as usize;
        let alloc_size = size_of_slices(slice_count_usize);
        // SAFETY: the fresh-page contract is forwarded unchanged to the backing
        // transaction, which returns sole rollback ownership on success.
        let mut pending =
            (unsafe { self.alloc_fresh_page_backing(slice_count, block_alignment, commit) })?;
        let slice_start = pending.start();
        let mut memid = pending.memid();

        let (page, block_start) = if let Some(a) = memid.as_arena() {
            // SAFETY: every initialized arena owns a non-null `pages_meta` array
            // indexed by slice index, and `a.range().start_usize()` is in bounds.
            let page_meta = unsafe { a.arena().pages_meta().add(a.range().start_usize()) };
            let page_meta_ptr = unsafe { PagePtr::new_unchecked(page_meta) };
            // SAFETY: this transaction exclusively owns the selected fresh metadata
            // slot, whose `block_size` field is initialized and zeroed.
            alloc_debug_assert!(unsafe { page_meta_ptr.block_size_raw() == 0 });
            let block_start = if block_size_raw >= size_of::<usize>()
                && block_size_raw <= PAGE_BLOCK_START_MAX_OFFSET
                && block_size_raw.is_power_of_two()
            {
                block_size_raw
            } else {
                0
            };
            // SAFETY: this transaction exclusively owns the aligned live separate
            // metadata slot and may initialize its full extent, and can zero it
            // again during rollback.
            unsafe {
                crate::pal::memset_fast(page_meta.cast::<u8>(), 0, size_of::<Page>());
                pending.set_separate_page_meta(page_meta_ptr);
            }
            (page_meta, block_start)
        } else {
            (
                slice_start.cast::<Page>(),
                page_block_start_offset(block_size, os_align),
            )
        };

        let mut commit_size = crate::allocator::memid::CommittedBytes::new(0);
        if !memid.initially_committed() {
            let mut commit_size_raw = align_up(block_start + block_size_raw, PAGE_MIN_COMMIT_SIZE);
            if commit_size_raw > alloc_size {
                commit_size_raw = alloc_size;
            }
            commit_size = crate::allocator::memid::CommittedBytes::new(commit_size_raw);
            // SAFETY: an uncommitted pending backing necessarily carries its exact
            // arena/range MemId; the backing and callback remain live for this synchronous commit.
            let Some(a) = memid.as_arena() else {
                alloc_debug_assert!(false);
                return None;
            };
            unsafe { a.arena().commit_range(a.range(), commit_size) }?;
            pending.set_partial_commit(commit_size.get());
        }
        if !memid.initially_zero() && !memid.is_arena() {
            // SAFETY: colocated page metadata lies within this transaction's live
            // writable backing and must be initialized before field publication.
            unsafe { crate::pal::memset_fast(page.cast::<u8>(), 0, size_of::<Page>()) };
        }

        if memid.initially_committed() {
            if memid.initially_zero() {
                // SAFETY: the committed initially-zero backing belongs exclusively
                // to this transaction and tracking covers its exact slice extent.
                unsafe { track_mem_defined(slice_start, slice_count_usize * ARENA_SLICE_SIZE) };
            } else {
                // SAFETY: the committed nonzero backing belongs exclusively to this
                // transaction and tracking covers its exact slice extent.
                unsafe { track_mem_undefined(slice_start, slice_count_usize * ARENA_SLICE_SIZE) };
            }
        }
        if DEBUG_MODE
            && memid.initially_zero()
            && memid.initially_committed()
            // SAFETY: the committed live backing covers the complete pending page
            // extent and remains readable during this diagnostic scan.
            && !unsafe { mem_is_zero(slice_start, alloc_size) }
        {
            crate::allocator::options::error_message(
                DiagnosticError::Corruption,
                format_args!("internal error: page memory was not zero initialized.\n"),
            );
            memid.set_initially_zero(false);
            if block_start > 0 {
                // SAFETY: this transaction exclusively owns the live page metadata
                // extent and may restore it after the zero-state diagnostic fails.
                unsafe { crate::pal::memset_fast(page.cast::<u8>(), 0, size_of::<Page>()) };
            }
        }
        let reserved = if os_align {
            1
        } else {
            (alloc_size - block_start) / block_size_raw
        };
        alloc_debug_assert!(reserved > 0 && u16::try_from(reserved).is_ok());

        // SAFETY: the selected metadata address is non-null and aligned within the
        // transaction's live allocation.
        let page_ptr = unsafe { PagePtr::new_unchecked(page) };
        // SAFETY: the pending transaction exclusively owns this live page metadata
        // location. The checked layout values initialize its coupled reserved,
        // start, block-size, commit, MemId, and zero-state fields before registration.
        unsafe {
            page_ptr.set_reserved(crate::allocator::scalar::ReservedBlockCount::new(
                reserved as u16,
            ));
            page_ptr.set_start_raw(slice_start.add(block_start));
            page_ptr.set_block_size_raw(block_size_raw);
            page_ptr.set_slice_committed(core::num::NonZeroUsize::new(commit_size.get()));
            page_ptr.set_memid(memid);
            page_ptr.set_free_is_zero(memid.initially_zero());
        };
        // SAFETY: the freshly initialized page's available-list head is readable
        // and remains transaction-exclusive before registration.
        alloc_debug_assert!(unsafe { page_ptr.free().is_empty() });
        // SAFETY: the freshly initialized page geometry remains stable and its
        // recorded slice start must match the transaction backing.
        alloc_debug_assert!(unsafe { page_ptr.slice_start() } == slice_start);

        // SAFETY: the fresh page is transaction-exclusive and not yet registered
        // in `page_map` or `pages_abandoned`; initialize `xthread_free` directly to
        // `(None, Owned)` before `pending.register` publishes the page (`Release`).
        unsafe {
            page_ptr
                .thread_free_cell()
                .store_relaxed(crate::allocator::block::ThreadFreeWord::owned_empty());
        }
        // Keep memid diagnostics and page metadata synchronized before the pending
        // transaction enters registered state.
        pending.set_initially_zero(memid.initially_zero());
        // SAFETY: all page metadata and the owner word are initialized above; the
        // pending backing and page-map lifecycle remain live through registration.
        let registered = (unsafe { pending.register(page_ptr) })?;

        // SAFETY: the caller keeps the current thread heap's exclusive stats live;
        // registration now stabilizes the initialized page metadata used to select
        // and increment its exact page-bin counters.
        unsafe {
            let stats = &mut *self.ptr().stats();
            stats.pages.increase(1);
            let stats_bin = page_ptr.stats_bin();
            stats.page_bins[stats_bin].increase(1);
        };

        alloc_debug_assert!(crate::allocator::ptr::ptr_is_aligned(
            // SAFETY: registration keeps the initialized page geometry live and
            // stable through this alignment validation.
            unsafe { page_ptr.slice_start() },
            PAGE_ALIGN
        ));
        // SAFETY: registration keeps the initialized page start and page-map entry
        // live and stable through this identity validation.
        #[cfg(debug_assertions)]
        // SAFETY: registration published this live initialized page in the page map with claimed
        // abandoned ownership and stable block size.
        unsafe {
            alloc_debug_assert!(
                crate::allocator::page_map::lookup_page(page_ptr.start().as_ptr())
                    == Some(page_ptr)
            );
            alloc_debug_assert!(page_ptr.block_size().get() == block_size_raw);
            alloc_debug_assert!(page_ptr.is_abandoned());
            alloc_debug_assert!(page_ptr.is_owned());
        }

        if crate::pal::HAS_TRANSPARENT_HUGE_PAGES && memid.is_arena() {
            // SAFETY: the live TLD names the subprocess whose arena served this
            // published page, and rollback is no longer possible past registration.
            unsafe {
                self.ptr()
                    .tld_local()
                    .subproc()
                    .unwrap_unchecked()
                    .thp_pages_added(page_ptr.full_size().get());
            }
        }

        Some(registered.publish())
    }
}

#[must_use = "the page-state capability must be consumed by the page allocator"]
pub(crate) enum ArenaPageAllocation {
    Claimed(crate::allocator::page::OwnedAbandonedPage),
    Active(crate::allocator::page::ActivePage),
}

impl ArenaPageAllocation {
    #[inline(always)]
    fn page(&self) -> PagePtr {
        match self {
            Self::Claimed(page) => page.page(),
            Self::Active(page) => page.page(),
        }
    }
}

impl crate::allocator::thread_heap::ThreadHeapLocal {
    /// Complete fresh-page initialization or release the still-uninitialized page
    /// through its matching allocation identity.
    ///
    /// # Safety
    /// `self` must be the live current-thread owner of the registered `page`, with
    /// local ownership of its metadata and stats. The page must be detached, have
    /// no used blocks, and retain its claimed thread-free owner bit. Its backing,
    /// initialized MemId and geometry, page map, heap/TLD association, and allocator
    /// teardown state must remain stable through initialization or cleanup.
    unsafe fn finish_fresh_page(
        self,
        page: crate::allocator::page::PageHandle<crate::allocator::page::Uninit>,
    ) -> Option<crate::allocator::page::ActivePage> {
        // SAFETY: the caller proves `self` is the live current-thread owner and
        // `page` is its registered uninitialized-page capability.
        match unsafe { self.init_page(page) } {
            Ok(active) => Some(active),
            Err(page) => {
                let page_ptr = page.ptr();
                // SAFETY: failed initialization returns the same live, registered,
                // detached page with no used blocks; returning its owner to the
                // abandoned state preserves the claimed thread-free owner bit.
                unsafe { page_ptr.set_theap(None) };
                // SAFETY: the failed-init page remains registered with stable MemId
                // and geometry, has no used blocks or queue links, and the owner
                // transition above established abandoned claimed ownership.
                let all_free = unsafe { page.into_all_free_after_failed_init() };
                // SAFETY: `self` is the matching live stats owner; the all-free
                // witness carries the exact detached registered allocation through
                // page-map, heap-bit, accounting, and backing release.
                let destroyed = unsafe { all_free.release_to_arena(Some(self)) };
                let _ = destroyed.page();
                None
            }
        }
    }

    /// # Safety
    /// `self` must identify the current thread's live initialized thread heap with
    /// local access to its heap/TLD association and page initialization.
    /// Its heap, TLD, subprocess arena registry, page map, arena metadata/backing,
    /// and allocation callbacks must remain live and stable; callbacks invoked
    /// synchronously must not unwind. Teardown and non-protocol relinking must not
    /// race, while abandoned claims and remote frees may use their atomic protocols.
    unsafe fn alloc_regular_page(
        self,
        slice_count: crate::allocator::scalar::SliceCount,
        block_size: crate::allocator::scalar::BlockSize,
    ) -> Option<ArenaPageAllocation> {
        // SAFETY: the regular-allocation contract supplies the live thread heap,
        // registry, arena backing, and atomic abandoned-page claim epoch.
        if let Some(page) = unsafe { self.try_find_abandoned_page(slice_count, block_size) } {
            return Some(ArenaPageAllocation::Claimed(page));
        }

        let commit_on_demand = OptionId::PageCommitOnDemand.get();
        let slice_count_usize = slice_count.get() as usize;
        let commit = slice_count_usize <= slices_for_size(PAGE_MIN_COMMIT_SIZE)
            // SAFETY: allocator OS configuration remains initialized and stable for
            // this policy read during fresh-page selection.
            || (commit_on_demand == 2 && os_has_overcommit())
            || commit_on_demand == 0;
        // SAFETY: the regular-allocation contract keeps the current thread heap,
        // backing transaction, page map, and callbacks live; zero alignment selects
        // ordinary page geometry for this checked size-class slice count.
        let page_uninit =
            (unsafe { self.alloc_fresh_page(slice_count, block_size, None, commit) })?;
        // SAFETY: the registered uninitialized page keeps its initialized memid
        // readable until the consuming initialization or cleanup below.
        alloc_debug_assert!(
            unsafe { page_uninit.ptr().memid().as_arena() }
                .is_none_or(|a| a.range().count() == slice_count)
        );
        // SAFETY: the regular-allocation contract keeps the current thread heap
        // and returned registered page stable through consuming init-or-cleanup.
        unsafe { self.finish_fresh_page(page_uninit) }.map(ArenaPageAllocation::Active)
    }

    /// # Safety
    /// `self` must identify the current thread's live initialized thread heap with
    /// local access to fresh-page initialization. Its heap/TLD, arena
    /// registry and backing, page map, allocator OS state, and stored callbacks must
    /// remain live and stable; synchronously invoked callbacks must not unwind and
    /// teardown must not race.
    #[inline(never)]
    unsafe fn alloc_singleton_page(
        self,
        block_size: crate::allocator::scalar::BlockSize,
        block_alignment: Option<crate::allocator::scalar::Alignment>,
    ) -> Option<ArenaPageAllocation> {
        let block_size_raw = block_size.get();
        let block_alignment_raw =
            block_alignment.map_or(0, crate::allocator::scalar::Alignment::get);
        let os_align = block_alignment_raw > PAGE_MAX_OVERALLOC_ALIGN;
        let info_size = page_block_start_offset(block_size, os_align);
        let full_size = info_size.checked_add(block_size_raw)?;
        let slice_count = slices_for_size(full_size);
        let slice_count = crate::allocator::scalar::SliceCount::from_usize(slice_count)?;
        // SAFETY: the singleton-allocation contract keeps the current thread heap,
        // backing transaction, page map, and callbacks live for this derived slice
        // count and caller-validated optional alignment.
        let page_uninit =
            (unsafe { self.alloc_fresh_page(slice_count, block_size, block_alignment, true) })?;
        let page_ptr = page_uninit.ptr();
        // SAFETY: the registered uninitialized singleton keeps its reserved-count
        // metadata live and readable until consuming initialization or cleanup.
        alloc_debug_assert!(unsafe { page_ptr.reserved().get() == 1 });
        // SAFETY: the singleton-allocation contract keeps the current thread heap
        // and returned registered page stable through consuming init-or-cleanup.
        unsafe { self.finish_fresh_page(page_uninit) }.map(ArenaPageAllocation::Active)
    }

    /// # Safety
    /// `self` must identify the current thread's live initialized thread heap with
    /// local access to page allocation and initialization. Its heap/TLD, arena
    /// registry and backing, page map, allocator OS state, and stored callbacks must
    /// remain live and stable; synchronously invoked callbacks must not unwind and
    /// teardown or non-protocol relinking must not race.
    #[inline(never)]
    pub(crate) unsafe fn alloc_page_from_arenas(
        self,
        block_size: crate::allocator::scalar::BlockSize,
        block_alignment: Option<crate::allocator::scalar::Alignment>,
    ) -> Option<ArenaPageAllocation> {
        let block_size_raw = block_size.get();
        let block_alignment_raw =
            block_alignment.map_or(0, crate::allocator::scalar::Alignment::get);
        let allocation = if block_alignment_raw > PAGE_MAX_OVERALLOC_ALIGN {
            // SAFETY: the outer contract keeps the thread heap, registry/backing,
            // page map, OS state, and callbacks live for singleton initialization.
            unsafe { self.alloc_singleton_page(block_size, block_alignment) }
        } else if block_size_raw <= SMALL_MAX_OBJ_SIZE {
            unsafe { self.alloc_regular_page(SMALL_PAGE_SLICE_COUNT, block_size) }
        } else if block_size_raw <= MEDIUM_MAX_OBJ_SIZE {
            unsafe { self.alloc_regular_page(MEDIUM_PAGE_SLICE_COUNT, block_size) }
        } else if block_size_raw <= LARGE_MAX_OBJ_SIZE {
            // Fall back to a singleton page when an arena cannot fit a full 4 MiB
            // large page (for example 2-4 MiB fixed-region kernel heaps).
            unsafe { self.alloc_regular_page(LARGE_PAGE_SLICE_COUNT, block_size) }
                .or_else(|| unsafe { self.alloc_singleton_page(block_size, block_alignment) })
        } else {
            // SAFETY: the outer contract keeps the thread heap, registry/backing,
            // page map, OS state, and callbacks live for singleton initialization.
            unsafe { self.alloc_singleton_page(block_size, block_alignment) }
        };
        let allocation = allocation?;
        let page_ptr = allocation.page();
        alloc_debug_assert!(crate::allocator::ptr::ptr_is_aligned(
            // SAFETY: either returned capability keeps this live page's initialized
            // arena geometry readable through validation.
            unsafe { page_ptr.slice_start() },
            PAGE_ALIGN
        ));
        // SAFETY: either returned capability keeps its initialized page start and
        // page-map association live for validation.
        alloc_debug_assert!(unsafe {
            crate::allocator::page_map::lookup_page(page_ptr.start().as_ptr()) == Some(page_ptr)
        });
        alloc_debug_assert!(
            block_alignment_raw <= PAGE_MAX_OVERALLOC_ALIGN
                || crate::allocator::ptr::ptr_is_aligned(
                    // SAFETY: either returned capability keeps this initialized
                    // page start readable for the requested alignment check.
                    unsafe { page_ptr.start().as_ptr() },
                    block_alignment_raw
                )
        );
        Some(allocation)
    }
}

impl<S> crate::allocator::page::AllFreePage<S> {
    /// Consume one all-free page through page-map removal, accounting, arena-bit
    /// release, and backing release.
    ///
    /// # Safety
    /// `self` must retain the claimed thread-free owner bit and represent a
    /// live registered detached abandoned page with stable MemId, geometry, page-map
    /// registration, heap arena bit, and backing. `current_theap`, when present,
    /// must be the matching live current-thread stats owner; otherwise the owning
    /// heap's atomic stats must remain live. For arena pages, the decoded range must
    /// remain allocated and clear in `slices_free`, and its `(slice start, full
    /// size, MemId)` must identify the same live, not-yet-freed backing allocation.
    /// The arena table, free/committed/page bitmaps, subprocess statistics, tracking
    /// state, and stored arena, purge, release, OS, diagnostic callbacks and opaque
    /// arguments must remain live and valid for synchronous use, must not
    /// incompatibly reenter this page, heap, or arena, and must not unwind. Relink,
    /// competing claim, non-protocol metadata mutation, and teardown are excluded
    /// through the terminal release; protocol remote-head publication remains
    /// permitted. This call consumes the page and backing exactly once. The returned
    /// `DestroyedPage` retains only terminal identity and must not be used to access
    /// the released page.
    pub(crate) unsafe fn release_to_arena(
        self,
        current_theap: Option<crate::allocator::thread_heap::ThreadHeapLocal>,
    ) -> crate::allocator::page::DestroyedPage {
        let page_ptr = self.page();

        // SAFETY: the claimed page keeps its initialized slice geometry live for
        // this assertion-only alignment check.
        #[cfg(debug_assertions)]
        // SAFETY: the all-free capability keeps this detached, abandoned, owned page's geometry,
        // registration, counts, and links stable before publication removal.
        unsafe {
            alloc_debug_assert!(crate::allocator::ptr::ptr_is_aligned(
                page_ptr.slice_start(),
                PAGE_ALIGN
            ));
            alloc_debug_assert!(
                crate::allocator::page_map::lookup_page(page_ptr.start().as_ptr())
                    == Some(page_ptr)
            );
            alloc_debug_assert!(page_ptr.is_owned());
            alloc_debug_assert!(page_ptr.all_free());
            alloc_debug_assert!(page_ptr.is_abandoned());
            alloc_debug_assert!(page_ptr.queue_next().is_none() && page_ptr.queue_prev().is_none());
        }
        // SAFETY: the page's initialized MemId remains stable through this arena
        // classification before any publication is removed.
        let arena_membership = if unsafe { page_ptr.memid().is_arena() } {
            // SAFETY: the caller-proven arena page retains its live heap, MemId,
            // arena table, and published start bit through the operation snapshot.
            let membership = unsafe { PageArenaMembership::from_page(page_ptr).unwrap_unchecked() };
            Some(membership)
        } else {
            None
        };

        // SAFETY: the claimed initialized page keeps its block-size classification
        // stable while selecting the accounting bin before publication removal.
        let stats_bin = unsafe { page_ptr.stats_bin() };
        if let Some(current_theap) = current_theap {
            // SAFETY: the supplied current-thread stats owner remains live and
            // exclusively mutable; preserve bin-before-pages decrement order.
            unsafe {
                let stats = &mut *current_theap.ptr().stats();
                stats.page_bins[stats_bin].decrease(1);
                stats.pages.decrease(1);
            }
        } else {
            // SAFETY: the page's initialized heap association remains live and
            // stable while selecting the atomic statistics owner.
            let heap = unsafe { page_ptr.heap() };
            // SAFETY: the owning heap's atomic statistics remain live; preserve
            // bin-before-pages decrement order under the MT protocol.
            unsafe {
                let stats = &*heap.stats();
                stats.page_bins[stats_bin].decrease(1);
                stats.pages.decrease(1);
            }
        }

        // SAFETY: the page's initialized full flag remains stable; short circuiting
        // preserves the original debug-gate-before-full-read order.
        if DEBUG_MODE
            && !unsafe { page_ptr.is_full() }
            && let Some(membership) = arena_membership.as_ref()
        {
            // SAFETY: the live page's initialized block size remains stable while
            // selecting the debug abandoned-bitmap bin.
            let bin = bin_from_block_size(unsafe { page_ptr.block_size() });
            let arena = membership.arena();
            let range = membership.range();
            let slice_index = range.start_usize();
            let slice_count = range.count_usize();
            let arena_pages = membership.arena_pages().as_ptr();
            // SAFETY: this operation-scoped membership snapshot keeps the arena,
            // page table, and checked bitmap range live for the ordered debug-only
            // verification; no publication has been removed yet.
            unsafe {
                alloc_debug_assert!(arena.slices_free().all_clear(slice_index, slice_count));
                let committed = page_ptr.slice_committed();
                alloc_debug_assert!(
                    committed.is_some()
                        || arena.slices_committed().all_set(slice_index, slice_count)
                );
                alloc_debug_assert!(
                    !Bitmap::from_raw((*arena_pages).pages_abandoned[bin.as_usize()])
                        .is_set(slice_index)
                );
                alloc_debug_assert!(Bitmap::from_raw((*arena_pages).pages).is_set(slice_index));
            }
        }

        // SAFETY: the page is still registered and the caller owns this terminal
        // transition; unregister it before clearing arena publication or backing.
        unsafe { page_ptr.unregister_from_page_map() };
        if crate::pal::HAS_TRANSPARENT_HUGE_PAGES && arena_membership.is_some() {
            thp_pages_removed(unsafe { page_ptr.full_size() }.get());
        }
        if let Some(membership) = arena_membership {
            let arena = membership.arena();
            let range = membership.range();
            let slice_index = range.start_usize();
            let slice_count = range.count_usize();
            let arena_pages = membership.arena_pages().as_ptr();
            // SAFETY: the validated membership identifies this live heap table and
            // published start bit; this is its single terminal clear.
            unsafe { Bitmap::from_raw((*arena_pages).pages) }.clear_bit(slice_index);
            // SAFETY: the page metadata remains live after unregister and before
            // backing release; preserve the committed-size read after page-bit clear.
            if let Some(committed) = unsafe { page_ptr.slice_committed() } {
                let total_slices = committed.get() / ARENA_SLICE_SIZE;
                alloc_debug_assert!(slice_count >= total_slices);
                if total_slices > 0 {
                    // SAFETY: the decoded arena range bounds `total_slices`; publish
                    // committed coverage only after clearing the heap page bit.
                    let _ =
                        unsafe { arena.slices_committed() }.set_range(slice_index, total_slices);
                }
                let extra = committed.get() % ARENA_SLICE_SIZE;
                if extra > 0 {
                    // SAFETY: the live arena names its live subprocess statistics;
                    // atomically remove the partial committed tail after bitmap publication.
                    unsafe { (*arena.subproc().stats()).committed.decrease(extra) };
                }
            } else {
                // SAFETY: the stable membership range covers initialized committed
                // bitmap storage for this assertion-only zero-commit check.
                alloc_debug_assert!(unsafe {
                    arena.slices_committed().all_set(slice_index, slice_count)
                });
            }
            // SAFETY: every arena page stores separated metadata in `pages_meta`;
            // clear its block size immediately before releasing the backing.
            unsafe { page_ptr.set_block_size_raw(0) };
        }
        // SAFETY: all registration and arena publication has been removed in the
        // required order. Materialize slice start, full size, then MemId in the
        // original call expression, consume the backing once, and terminalize the
        // all-free capability without any subsequent page access.
        unsafe {
            arenas_free_slices(
                page_ptr.slice_start(),
                page_ptr.full_size().get(),
                page_ptr.memid(),
            );
            self.into_destroyed_after_arena_free()
        }
    }
}

impl crate::allocator::page::OwnedAbandonedPage {
    /// Re-publish a claimed abandoned arena page through mapped-abandoned state.
    ///
    /// # Safety
    /// `self` must be a live initialized claimed abandoned page that is neither full,
    /// all-free, singleton, nor already mapped-abandoned. `arena_memid` must be the
    /// arena MemId decoded from that same page. Its associated thread heap, stats,
    /// arena membership, backing, and page metadata must remain live and stable for
    /// the transition. Concurrent claim, relink, reassignment, or teardown is
    /// excluded; protocol remote-free publication remains allowed.
    #[inline(never)]
    pub(crate) unsafe fn try_reabandon_to_arena(
        self,
        arena_memid: crate::allocator::memid::ArenaMemId,
    ) -> Result<crate::allocator::page::AbandonedDisposition, Self> {
        // SAFETY: the contract keeps the claimed page, decoded arena identity,
        // associated heap, stats, page map, metadata, and backing stable for this
        // synchronous transaction. The block consumes the ownership witness once
        // and returns the exact resulting disposition.
        unsafe {
            // Validate eligibility and the caller's decoded arena identity.
            let page_ptr = self.page();
            alloc_debug_assert!(crate::allocator::ptr::ptr_is_aligned(
                page_ptr.slice_start(),
                PAGE_ALIGN
            ));
            alloc_debug_assert!(
                crate::allocator::page_map::lookup_page(page_ptr.start().as_ptr())
                    == Some(page_ptr)
            );
            alloc_debug_assert!(page_ptr.is_owned());
            alloc_debug_assert!(page_ptr.is_abandoned());
            alloc_debug_assert!(!page_ptr.is_abandoned_mapped());
            alloc_debug_assert!(!page_ptr.is_full());
            alloc_debug_assert!(!page_ptr.all_free());
            alloc_debug_assert!(!page_ptr.is_singleton());

            alloc_debug_assert!(page_ptr.memid().as_arena() == Some(arena_memid));
            if page_ptr.is_full() || page_ptr.is_abandoned_mapped() {
                return Err(self);
            }

            // Reconcile source-heap stats before republishing the page.
            let Some(theap_ptr) = page_ptr.associated_theap_peek() else {
                return Err(self);
            };

            let stats = &mut *theap_ptr.stats();
            stats.pages_reabandon_full.increase(1);
            stats.pages_abandoned.adjust_decrease(1);
            // Consume claimed ownership through publication or terminal release.
            let outcome = self.abandon_to_arena(
                crate::allocator::thread_heap::ThreadHeapLocal::new_unchecked(theap_ptr),
            );
            match outcome {
                crate::allocator::page::PageAbandonOutcome::Abandoned => {
                    Ok(crate::allocator::page::AbandonedDisposition::Mapped)
                }
                crate::allocator::page::PageAbandonOutcome::Destroyed => {
                    Ok(crate::allocator::page::AbandonedDisposition::Destroyed(
                        crate::allocator::page::DestroyedPage::new_unchecked(page_ptr),
                    ))
                }
            }
        }
    }
}

// Lazy transparent huge pages (Rust-only; `UPSTREAM_DIFF.md`).
/// Arena page bytes in use above which huge pages are requested.
const THP_ARENA_THRESHOLD: usize = 32 * MIB;

static ARENA_PAGE_BYTES: AtomicUsize = AtomicUsize::new(0);
static THP_ARMED: AtomicBool = AtomicBool::new(false);

impl SubprocPtr {
    /// Count `bytes` of arena pages handed out, and arm huge pages on first crossing the threshold.
    ///
    /// # Safety
    /// `self` must be the live subprocess whose arenas served the pages.
    unsafe fn thp_pages_added(self, bytes: usize) {
        // Once armed the count is no longer needed.
        if THP_ARMED.load(Ordering::Relaxed) {
            return;
        }
        let total = ARENA_PAGE_BYTES.fetch_add(bytes, Ordering::Relaxed) + bytes;
        if total < THP_ARENA_THRESHOLD || THP_ARMED.swap(true, Ordering::AcqRel) {
            return;
        }
        let allow_thp = crate::allocator::options::OptionId::AllowThp.is_enabled();
        // SAFETY: registered arenas stay live, and each arena's header starts its mapping.
        unsafe {
            let count = self.arena_count(Ordering::Relaxed);
            for arena in ArenaRingIter::for_subproc(self, count, 0) {
                let slices = arena.slice_count().get() as usize;
                crate::pal::thp_enable(
                    core::ptr::NonNull::new_unchecked(arena.as_ptr().cast::<u8>()),
                    size_of_slices(slices),
                    allow_thp,
                );
            }
        }
    }
}

/// Count `bytes` of arena pages returned.
fn thp_pages_removed(bytes: usize) {
    if !THP_ARMED.load(Ordering::Relaxed) {
        ARENA_PAGE_BYTES.fetch_sub(bytes, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod claim_tests {
    use super::*;
    use crate::allocator::arena::Arena;
    use crate::internal::bitmap::{BinnedBitmap, TestBinnedBitmap, TestBitmap};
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

    fn with_claim_fixture(test: impl FnOnce(ArenaPtr, *mut BinnedBitmap)) {
        let mut bitmap_storage = TestBinnedBitmap::<1>::zeroed();
        let bitmap = bitmap_storage.as_mut_ptr();
        // SAFETY: the stack bitmap and arena remain live throughout `test`.
        unsafe {
            BinnedBitmap::init_in_place(bitmap, 16);
            assert!(BinnedBitmap::from_raw(bitmap).set_range(5, 3));

            let mut arena = MaybeUninit::<Arena>::zeroed();
            let arena_raw = arena.as_mut_ptr();
            ptr::addr_of_mut!((*arena_raw).slice_count).write(16);
            ptr::addr_of_mut!((*arena_raw).slices_free).write(bitmap);
            let arena = ArenaPtr::new_unchecked(arena_raw);

            test(arena, bitmap);
        }
    }

    #[test]
    fn claimed_arena_slices_drop_restores_exact_free_range() {
        with_claim_fixture(|arena, bitmap| {
            // SAFETY: the fixture owns initialized arena and bitmap storage for
            // the complete claim lifetime and excludes concurrent teardown.
            let claim = unsafe {
                ClaimedArenaSlices::try_claim(arena, SliceCount::from_usize(3).unwrap(), 0).unwrap()
            };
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
            // SAFETY: the fixture owns initialized arena and bitmap storage for
            // the complete claim lifetime and excludes concurrent teardown.
            let claim = unsafe {
                ClaimedArenaSlices::try_claim(arena, SliceCount::from_usize(3).unwrap(), 0).unwrap()
            };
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
            ptr::addr_of_mut!((*arena_pages.as_mut_ptr()).pages).write(bitmap);
            let mut backing = MaybeUninit::<u8>::uninit();
            let mut page_meta = MaybeUninit::<Page>::zeroed();
            ptr::addr_of_mut!((*page_meta.as_mut_ptr()).block_size).write(128);

            let arena_pages_nn = NonNull::new_unchecked(arena_pages.as_mut_ptr());
            let mut pending = PendingFreshPage::new(backing.as_mut_ptr(), 1, MemId::none());
            assert!(pending.install_heap_page_bit(arena_pages_nn, 5));
            pending.set_separate_page_meta(PagePtr::new_unchecked(page_meta.as_mut_ptr()));
            assert!(Bitmap::from_raw(bitmap).is_set(5));

            drop(pending);
            assert!(Bitmap::from_raw(bitmap).all_clear(5, 1));
            assert_eq!((*page_meta.as_ptr()).block_size, 0);

            ptr::addr_of_mut!((*page_meta.as_mut_ptr()).block_size).write(256);
            let mut reused = PendingFreshPage::new(backing.as_mut_ptr(), 1, MemId::none());
            assert!(reused.install_heap_page_bit(arena_pages_nn, 5));
            reused.set_separate_page_meta(PagePtr::new_unchecked(page_meta.as_mut_ptr()));
            drop(reused);
            assert!(Bitmap::from_raw(bitmap).all_clear(5, 1));
            assert_eq!((*page_meta.as_ptr()).block_size, 0);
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
            ptr::addr_of_mut!((*arena_pages.as_mut_ptr()).pages).write(bitmap);
            let arena_pages_nn = NonNull::new_unchecked(arena_pages.as_mut_ptr());
            let mut backing = MaybeUninit::<u8>::uninit();

            for _ in 0..2 {
                let mut pending = PendingFreshPage::new(backing.as_mut_ptr(), 1, MemId::none());
                assert!(pending.install_heap_page_bit(arena_pages_nn, 5));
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
            ptr::addr_of_mut!((*arena_raw).subproc).write(subproc_raw);
            ptr::addr_of_mut!((*arena_raw).slice_count).write(16);
            ptr::addr_of_mut!((*arena_raw).info_slices).write(1);
            ptr::addr_of_mut!((*arena_raw).slices_free).write(free_bm);
            ptr::addr_of_mut!((*arena_raw).slices_committed).write(committed_bm);
            // Pinned arena skips OS purge scheduling while still releasing free bits.
            ptr::addr_of_mut!((*arena_raw).memid).write(MemId::os(
                None,
                crate::allocator::memid::ReservedBytes::new(16 * ARENA_SLICE_SIZE),
                crate::allocator::memid::InitiallyCommitted(false),
                crate::allocator::memid::InitiallyZero(true),
                crate::allocator::memid::Pinned(true),
            ));

            let arena_ptr = ArenaPtr::new_unchecked(arena_raw);
            let range = crate::allocator::arena::SliceRange::new(5, 4, arena_ptr.slice_count())
                .expect("valid range");
            let memid = MemId::arena(
                arena_ptr,
                range,
                crate::allocator::memid::InitiallyCommitted(false),
                crate::allocator::memid::InitiallyZero(true),
                crate::allocator::memid::Pinned(true),
            );

            // Simulate a 2.5-slice partial commit (`2 * 64 KiB + 4096`) already charged to stats.
            let partial = 2 * ARENA_SLICE_SIZE + 4096;
            (*subproc_raw).stats.committed.increase(partial);

            let mut pending =
                PendingFreshPage::new(backing.as_mut_ptr(), 4 * ARENA_SLICE_SIZE, memid);
            pending.set_partial_commit(partial);
            drop(pending);

            // Slices 5 and 6 must now be marked committed; slices 7 and 8 stay uncommitted.
            let committed_ref = Bitmap::from_raw(committed_bm);
            assert!(committed_ref.all_set(5, 2));
            assert!(committed_ref.all_clear(7, 2));
            // Slices 5..9 must be returned to `slices_free`.
            assert!(BinnedBitmap::from_raw(free_bm).all_set(5, 4));
            // The sub-slice 4096-byte remainder must be deducted, leaving 2 full slices charged.
            assert_eq!(
                (*subproc_raw).stats.committed.current(),
                (2 * ARENA_SLICE_SIZE) as i64
            );
        }
    }

    /// Handing out arena pages past the threshold arms huge pages (arming is one-way, so this
    /// holds whatever other tests in the process have allocated).
    #[test]
    fn arena_pages_past_the_threshold_arm_huge_pages() {
        if !crate::pal::HAS_TRANSPARENT_HUGE_PAGES {
            return;
        }
        // SAFETY: each block is allocated and freed once on this thread.
        unsafe {
            let blocks: [_; 16] =
                core::array::from_fn(|_| crate::allocator::alloc::malloc(THP_ARENA_THRESHOLD / 8));
            assert!(blocks.iter().all(|p| !p.is_null()));
            assert!(THP_ARMED.load(Ordering::Relaxed));
            for p in blocks {
                crate::allocator::free::free(p);
            }
        }
    }
}
