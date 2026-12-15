//! Arena management

use core::ffi::c_void;
use core::mem::size_of;
use core::ptr::{self, NonNull};
use core::sync::atomic::Ordering;

use crate::allocator::aligned::mi_heap_zalloc_aligned;
use crate::allocator::arena_meta::_mi_meta_free;
use crate::allocator::init::_mi_page_associated_theap_peek;
use crate::allocator::init::mi_heap_main;
use crate::allocator::init::{_mi_is_heap_main, _mi_preloading, _mi_subproc, _mi_thread_id};
use crate::allocator::options::{OptionId, option_get, option_get_size, option_is_enabled};
use crate::allocator::os::{
    _mi_os_alloc_aligned, _mi_os_alloc_aligned_at_offset, _mi_os_minimal_purge_size, OsAllocation,
};
use crate::allocator::os::{
    _mi_os_commit, _mi_os_free, _mi_os_free_ex, _mi_os_has_overcommit, _mi_os_has_virtual_reserve,
    _mi_os_reuse,
};
use crate::allocator::page::{
    _mi_page_stats_bin, MI_LARGE_MAX_OBJ_SIZE, MI_LARGE_PAGE_SIZE, MI_MEDIUM_MAX_OBJ_SIZE,
    MI_MEDIUM_PAGE_SIZE, MI_PAGE_OSPAGE_BLOCK_ALIGN2, MI_SMALL_MAX_OBJ_SIZE, MI_SMALL_PAGE_SIZE,
    mi_bin_from_block_size, mi_page_set_theap,
};
use crate::allocator::page::{
    mi_page_all_free, mi_page_block_size, mi_page_block_size_typed, mi_page_clear_abandoned_mapped,
    mi_page_heap, mi_page_is_abandoned, mi_page_is_abandoned_mapped, mi_page_is_owned,
    mi_page_is_singleton, mi_page_meta_is_separated, mi_page_slice_start, mi_page_start,
};
use crate::allocator::page_map::{_mi_page_map_register, _mi_page_map_unregister};
use crate::allocator::thread_heap::_mi_theap_heap;
use crate::allocator::tracking::{mi_track_mem_defined, mi_track_mem_undefined};
use crate::internal::bitmap::{
    BCHUNK_BITS, BCHUNK_SIZE, BITMAP_MAX_BIT_COUNT, BinnedBitmap, Bitmap, ClaimDecision,
};
use crate::internal::{_mi_align_up, MI_DEBUG, mi_mem_is_zero};
use crate::types::{
    Arena, ArenaPages, HeapMeta, MI_ARENA_MAX_SIZE, MI_ARENA_MIN_OBJ_SIZE, MI_BIN_COUNT,
    MI_MAX_ARENAS, MI_PAGE_ALIGN, MI_PAGE_MAX_OVERALLOC_ALIGN, MI_PAGE_MAX_START_BLOCK_ALIGN2,
    MI_PAGE_MIN_COMMIT_SIZE, Page, ThreadHeap, Tld,
};
use crate::types::{
    ArenaIndex, ArenaPtr, DiagnosticError, HeapPtr, MemId, OsMemPtr, OwnedHeap, PagePtr,
    SliceCount, SubprocPtr,
};
use crate::types::{MI_INTPTR_BITS, MI_MIB};

pub(crate) const MI_ARENA_SLICE_SHIFT: usize = 13 + crate::types::MI_SIZE_SHIFT;
pub const MI_ARENA_SLICE_SIZE: usize = 8192 * size_of::<usize>();
pub const MI_ARENA_SLICE_ALIGN: usize = MI_ARENA_SLICE_SIZE;

#[inline]
pub(crate) const fn mi_slice_count_of_size(size: usize) -> usize {
    size.div_ceil(MI_ARENA_SLICE_SIZE)
}

#[inline]
pub(crate) const fn mi_size_of_slices(bcount: usize) -> usize {
    bcount * MI_ARENA_SLICE_SIZE
}

pub const MI_ARENA_BCHUNK_BITS: usize = 64 * size_of::<usize>();
pub const MI_ARENA_MIN_SIZE: usize = MI_ARENA_BCHUNK_BITS * MI_ARENA_SLICE_SIZE;
const MI_ARENA_MAX_CHUNK_OBJ_SIZE: usize = MI_ARENA_MIN_SIZE;
pub const MI_META_PAGE_SIZE: usize = MI_ARENA_SLICE_SIZE;
pub const MI_PAGE_BLOCK_START_MAX_OFFSET: usize = 8 * MI_INTPTR_BITS;

const fn page_slice_count(page_size: usize) -> crate::types::SliceCount {
    let slices = mi_slice_count_of_size(page_size);
    assert!(slices > 0 && slices <= u32::MAX as usize);
    match crate::types::SliceCount::from_usize(slices) {
        Some(count) => count,
        None => unreachable!(),
    }
}

const MI_ARENA_BIN_COUNT: usize = MI_BIN_COUNT;
const MI_SMALL_PAGE_SLICE_COUNT: crate::types::SliceCount = page_slice_count(MI_SMALL_PAGE_SIZE);
const MI_MEDIUM_PAGE_SLICE_COUNT: crate::types::SliceCount = page_slice_count(MI_MEDIUM_PAGE_SIZE);
const MI_LARGE_PAGE_SLICE_COUNT: crate::types::SliceCount = page_slice_count(MI_LARGE_PAGE_SIZE);

mod abandoned;
pub(crate) mod geometry;
pub(crate) mod heap_pages;
mod metadata;
mod os_abandoned;
pub(crate) mod os_memory;
mod purge;
mod thp;

pub(crate) use abandoned::{_mi_arenas_page_abandon_internal, _mi_arenas_page_unabandon_internal};
use abandoned::{
    mi_arena_try_claim_abandoned_at, mi_heap_ensure_arena_pages, mi_page_is_full_local,
};
#[cfg(mi_os_process)]
use geometry::mi_arena_size;
use geometry::{
    PageArenaMembership, mi_arena_page_at_slice, mi_arena_range_is_after_info_slices,
    mi_arena_slice_start, mi_arena_start, mi_heap_arena_pages, mi_heap_has_page,
    mi_memid_create_arena, mi_page_full_size,
};
pub(crate) use heap_pages::{_mi_heap_contains_page_local, _mi_heap_destroy_pages};
pub(crate) use metadata::mi_arena_max_slice_count;
#[cfg(mi_os_process)]
pub(crate) use metadata::mi_arenas_unsafe_destroy;
pub(crate) use os_abandoned::push_front as _mi_arenas_os_abandoned_push;
#[cfg(mi_pal = "hooks")]
pub(crate) use os_memory::mi_manage_os_memory;
use os_memory::{
    ArenaOsAllocRequest, mi_arena_commit, mi_arena_os_alloc_aligned, mi_arena_reserve,
};
pub(crate) use os_memory::{mi_arena_eager_commit, mi_reserve_os_memory};
pub(crate) use purge::{_mi_arenas_collect, _mi_arenas_free, PurgeMode, VisitScope};

fn mi_arena_max_object_size() -> usize {
    let max_size = _mi_align_up(
        option_get_size(OptionId::ArenaMaxObjectSize),
        MI_ARENA_SLICE_SIZE,
    );
    if max_size <= MI_ARENA_MIN_OBJ_SIZE {
        MI_ARENA_MIN_OBJ_SIZE
    } else if max_size >= MI_ARENA_MAX_SIZE - BCHUNK_SIZE {
        MI_ARENA_MAX_SIZE - BCHUNK_SIZE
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
    allocation: crate::types::ArenaAllocation,
}

impl ClaimedArenaSlices {
    /// # Safety
    ///
    /// `arena` and its free bitmap must remain initialized and live until this
    /// claim is published or dropped, with concurrent arena teardown excluded.
    unsafe fn try_claim(arena: ArenaPtr, slice_count: SliceCount, tseq: usize) -> Option<Self> {
        let arena_raw = arena.as_ptr();
        let count = slice_count.get() as usize;
        // SAFETY: the caller guarantees live arena metadata and free bitmap;
        // the bitmap operation atomically transfers one matching range.
        let slices_free = unsafe { BinnedBitmap::from_raw((*arena_raw).slices_free) };
        let start = slices_free.try_find_and_clear(tseq, count)?;

        let arena_slices = unsafe { arena.slice_count() };
        let Ok(range) = crate::types::SliceRange::new(start, count, arena_slices) else {
            crate::internal::mi_assert_internal!(false);
            // SAFETY: the successful bitmap claim above owns this exact range,
            // so failure to represent it must return those bits before exit.
            slices_free.set_range(start, count);
            return None;
        };
        // SAFETY: `range` is a checked range in this initialized arena.
        let memid = unsafe { mi_memid_create_arena(arena_raw, range) };
        Some(Self {
            allocation: crate::types::ArenaAllocation::new(arena, range, memid),
        })
    }

    #[inline(always)]
    fn arena(&self) -> ArenaPtr {
        self.allocation.arena()
    }

    #[inline(always)]
    fn range(&self) -> crate::types::SliceRange {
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
    fn publish(self) -> crate::types::ArenaAllocation {
        let claim = core::mem::ManuallyDrop::new(self);
        claim.allocation
    }
}

impl Drop for ClaimedArenaSlices {
    fn drop(&mut self) {
        let arena = self.arena().as_ptr();
        let range = self.range();
        // SAFETY: an unpublished value exclusively owns this exact cleared
        // free-bitmap range, and its construction contract keeps the bitmap
        // live through this drop.
        unsafe { BinnedBitmap::from_raw((*arena).slices_free) }
            .set_range(range.start_usize(), range.count_usize());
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
    unsafe fn install_heap_page_bit(&mut self, arena_pages: *mut ArenaPages, index: usize) -> bool {
        let Some(arena_pages) = core::ptr::NonNull::new(arena_pages) else {
            return false;
        };
        // SAFETY: the caller provides a live heap arena-pages bitmap and the
        // allocation's checked arena slice index. A true result proves this
        // transaction changed the bit from clear to set.
        if !unsafe { Bitmap::from_raw((*arena_pages.as_ptr()).pages) }.set_bit(index) {
            crate::internal::mi_assert_internal!(false);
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
        if unsafe { _mi_page_map_register(page.as_ptr()) } {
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
            let arena = arena_memid.arena().as_ptr();
            let slice_index = arena_memid.range().start_usize();
            let full_slices = self.partial_commit / MI_ARENA_SLICE_SIZE;
            if full_slices > 0 {
                // SAFETY: the transaction still exclusively owns this arena slice range.
                let _ = unsafe { Bitmap::from_raw((*arena).slices_committed) }
                    .set_range(slice_index, full_slices);
            }
            let extra = self.partial_commit % MI_ARENA_SLICE_SIZE;
            if extra > 0 {
                // SAFETY: the live arena names its subprocess statistics.
                unsafe { (*(*arena).subproc).stats.committed.decrease(extra) };
            }
        }
        if let Some(page) = self.separate_page_meta {
            // SAFETY: the pending allocation exclusively initialized this
            // arena-owned metadata slot, which outlives the transaction.
            unsafe { crate::pal::memset_fast(page.as_ptr().cast::<u8>(), 0, size_of::<Page>()) };
        }
        // SAFETY: the transaction still owns this allocation and its memid.
        unsafe { _mi_arenas_free(self.start().cast(), self.alloc_size, self.memid()) };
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
    fn publish(self) -> crate::types::PageHandle<crate::types::Uninit> {
        let registered = core::mem::ManuallyDrop::new(self);
        // SAFETY: registration publishes fully prepared page metadata, while
        // this consuming boundary retains exclusive initialization ownership.
        unsafe { crate::types::PageHandle::<crate::types::Uninit>::new_unchecked(registered.page) }
    }
}

impl Drop for RegisteredFreshPage {
    fn drop(&mut self) {
        // SAFETY: construction proves this exact page is registered; the
        // pending allocation remains live until its field drops afterward.
        unsafe { _mi_page_map_unregister(self.page.as_ptr()) };
    }
}

/// # Safety
/// `arena` must identify live initialized registered arena metadata whose free, dirty, committed,
/// and accounting bitmap backing remains live through the claim. Its reserved slice backing and
/// subprocess stats must remain valid, and teardown must not race. Concurrent allocation attempts
/// are permitted through the bitmap claim protocol. When `commit` is true, the claimed OS range must
/// remain suitable for the arena commit/reuse and tracking operations until publication completes;
/// any stored commit callback and its opaque argument must remain valid for synchronous invocation
/// and the callback must not unwind.
unsafe fn mi_arena_try_alloc_at(
    arena: ArenaPtr,
    slice_count: crate::types::SliceCount,
    commit: bool,
    tseq: usize,
) -> Option<(NonNull<c_void>, crate::types::ArenaAllocation)> {
    let arena_ptr = arena;
    let arena = arena.as_ptr();
    // SAFETY: arena allocation excludes concurrent teardown and keeps the
    // arena bitmap live until the claim is published or rolled back.
    let mut claim = unsafe { ClaimedArenaSlices::try_claim(arena_ptr, slice_count, tseq)? };
    let slice_count = slice_count.get() as usize;
    let range = claim.range();
    let slice_index = range.start_usize();

    let p = unsafe {
        mi_arena_slice_start(arena_ptr, slice_index)
            .as_ptr()
            .cast::<c_void>()
    };
    // SAFETY: a typed arena slice start is non-null; changing only its pointee type preserves that
    // invariant without dereferencing it.
    let p = unsafe { NonNull::new_unchecked(p) };
    // Where the OS overcommits, an eagerly committed arena's memory is not counted as committed
    // when it is reserved: a committed slice is counted the first time it is handed out, here.
    // (A slice that is not committed is counted when it is committed, below.) This has to be
    // read before the dirty bits are set. An arena that did not start out zeroed keeps no dirty
    // bits, so every use of its committed slices counts as the first.
    // SAFETY: the claim keeps this range's bits in the live arena's bitmaps stable, and the
    // arena prefix and OS configuration stay initialized for the allocation epoch.
    let slices_committed = unsafe { Bitmap::from_raw((*arena).slices_committed) };
    let slices_dirty = unsafe { Bitmap::from_raw((*arena).slices_dirty) };
    let initially_zero = unsafe { (*arena).memid.initially_zero() };
    let already_committed = slices_committed.popcount_range(slice_index, slice_count);
    let mut first_use_of_committed = 0usize;
    if already_committed > 0 && _mi_os_has_overcommit() && !unsafe { (*arena).memid.is_pinned() } {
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
    let commit_run = |run_start: usize, run_len: usize| -> Option<crate::types::InitiallyZero> {
        let Ok(sub_range) =
            crate::types::SliceRange::new(run_start, run_len, unsafe { arena_ptr.slice_count() })
        else {
            crate::internal::mi_assert_internal!(false);
            return None;
        };
        let is_zero = unsafe {
            mi_arena_commit(
                arena_ptr,
                sub_range,
                crate::types::CommittedBytes::new(mi_size_of_slices(run_len)),
            )
        }?;
        let _ = slices_committed.set_range(run_start, run_len);
        Some(is_zero)
    };
    let charge_first_use = || {
        if first_use_of_committed > 0 {
            // SAFETY: the live arena's subprocess statistics are updated atomically.
            unsafe {
                (*(*arena).subproc)
                    .stats
                    .committed
                    .increase(mi_size_of_slices(first_use_of_committed));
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
            if MI_DEBUG
                && claim.memid().initially_zero()
                && !unsafe { mi_mem_is_zero(p.as_ptr(), mi_size_of_slices(slice_count)) }
            {
                crate::allocator::options::_mi_error_message_fmt(
                    DiagnosticError::Corruption,
                    format_args!("internal error: arena allocation was not zero-initialized!\n"),
                );
                claim.memid_mut().set_initially_zero(false);
            }
        } else {
            unsafe { _mi_os_reuse(p.as_ptr(), mi_size_of_slices(slice_count)) };
            mark_dirty(&mut claim);
        }
        charge_first_use();

        claim.memid_mut().set_initially_committed(true);

        if claim.memid().initially_zero() {
            unsafe { mi_track_mem_defined(p.as_ptr(), slice_count * MI_ARENA_SLICE_SIZE) };
        } else {
            // SAFETY: the published claim owns this live slice range, which tracking transitions to
            // undefined before the allocation becomes visible.
            unsafe { mi_track_mem_undefined(p.as_ptr(), slice_count * MI_ARENA_SLICE_SIZE) };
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
        let _ =
            slices_committed.for_each_run(slice_index, slice_count, true, |run_start, run_len| {
                let run_p = unsafe {
                    mi_arena_slice_start(arena_ptr, run_start)
                        .as_ptr()
                        .cast::<c_void>()
                };
                let run_size = mi_size_of_slices(run_len);
                if unsafe { crate::allocator::os::_mi_os_decommit_effective(run_p, run_size) } {
                    slices_committed.clear_range(run_start, run_len);
                } else {
                    all_decommitted = false;
                }
                core::ops::ControlFlow::Continue(())
            });
        if all_decommitted {
            claim.memid_mut().set_initially_committed(false);
        } else {
            if !commit_uncommitted_runs() {
                return None;
            }
            claim.memid_mut().set_initially_committed(true);
        }
    }

    crate::internal::mi_assert_internal!(unsafe {
        BinnedBitmap::from_raw((*arena).slices_free).all_clear(slice_index, slice_count)
    });
    if commit {
        crate::internal::mi_assert_internal!(slices_committed.all_set(slice_index, slice_count));
        crate::internal::mi_assert_internal!(claim.memid().initially_committed());
    }
    crate::internal::mi_assert_internal!(slices_dirty.all_set(slice_index, slice_count));

    Some((p, claim.publish()))
}

fn mi_arena_start_idx(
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
    crate::internal::mi_assert_internal!(start < arena_cycle);
    // SAFETY: the calculation above proves `start < arena_cycle`; the input
    // ArenaIndex bounds the cycle to the arena table domain.
    unsafe { ArenaIndex::new_unchecked(start as u16) }
}

/// # Safety
/// `arena` must remain live registered arena metadata with stable MemId,
/// pinned, and NUMA fields during the check. Registry/backing teardown or relinking must not race; allocator
/// protocol bitmap updates are permitted.
unsafe fn mi_arena_is_suitable_ex(
    arena: ArenaPtr,
    match_numa: crate::types::MatchNuma,
    numa_node: crate::types::NumaNode,
    allow_pinned: crate::types::AllowPinned,
) -> bool {
    let arena_raw = arena.as_ptr();
    // SAFETY: the function contract keeps the registered arena prefix and its
    // initialized MemId pinned flag readable for this snapshot.
    if !allow_pinned.get() && unsafe { (*arena_raw).memid.is_pinned() } {
        return false;
    }
    // SAFETY: the live stable arena prefix keeps its NUMA node readable.
    let arena_numa = crate::types::NumaNode::new(unsafe { (*arena_raw).numa_node });
    arena_numa.is_suitable_for(numa_node) == match_numa.get()
}

/// Zero-cost ring iterator over a subprocess's published arena registry in
/// allocation or purge preference order.
pub(super) struct ArenaRingIter {
    subproc: SubprocPtr,
    count: usize,
    cycle: usize,
    start: usize,
    offset: usize,
}

impl ArenaRingIter {
    /// Iterate `heap`'s subprocess arenas in allocation preference order
    /// (cycling `0..count-1` from `mi_arena_start_idx`, followed by `count-1`).
    ///
    /// # Safety
    /// `heap` must remain live and initialized with a stable subprocess
    /// association and registry for the lifetime of the iterator.
    pub(super) unsafe fn for_heap(heap: HeapPtr, tseq: usize) -> Self {
        let Some(subproc) = (unsafe { heap.subproc() }) else {
            crate::internal::mi_assert_internal!(false);
            return Self {
                // SAFETY: `count == 0` guarantees `next()` never reads `subproc`.
                subproc: unsafe { SubprocPtr::new_unchecked(core::ptr::dangling_mut()) },
                count: 0,
                cycle: 0,
                start: 0,
                offset: 0,
            };
        };
        let (hseq, hcount) = unsafe {
            let heap_raw = heap.as_ptr();
            let subproc_raw = subproc.as_ptr();
            (
                (*heap_raw).heap_seq,
                (*subproc_raw).heap_count.load(Ordering::Relaxed),
            )
        };
        let count = unsafe { subproc.arena_count(core::sync::atomic::Ordering::Relaxed) };
        let cycle = count.saturating_sub(1);
        let Some(arena_cycle_idx) = ArenaIndex::from_usize(cycle) else {
            crate::internal::mi_assert_internal!(false);
            return Self {
                subproc,
                count: 0,
                cycle: 0,
                start: 0,
                offset: 0,
            };
        };
        let start = mi_arena_start_idx(hseq, hcount, tseq, arena_cycle_idx).get() as usize;
        Self {
            subproc,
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
            subproc,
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
                crate::internal::mi_assert_internal!(false);
                continue;
            };
            if let Some(arena) = ArenaPtr::new(unsafe {
                crate::types::Subproc::arena_at(self.subproc.as_ptr(), arena_idx)
            }) {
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
    numa_node: crate::types::NumaNode,
    allow_large: bool,
) -> impl Iterator<Item = ArenaPtr> {
    let match_numa = crate::types::MatchNuma::new(match_numa);
    let allow_pinned = crate::types::AllowPinned::new(allow_large);
    unsafe { ArenaRingIter::for_heap(heap, tseq) }.filter(move |&arena| unsafe {
        mi_arena_is_suitable_ex(arena, match_numa, numa_node, allow_pinned)
    })
}

/// # Safety
/// `heap` must remain live and initialized with a stable subprocess association. The heap/subprocess,
/// arena registry, every visited arena, and its bitmap/backing storage must remain live; teardown or
/// registry relinking must not race. Concurrent slice claims and registry growth are permitted
/// through their allocator protocols. When `commit` is true, any stored commit callback and opaque
/// argument must remain valid for synchronous invocation and the callback must not unwind.
unsafe fn mi_arenas_try_find_free(
    heap: HeapPtr,
    slice_count: crate::types::SliceCount,
    alignment: crate::types::Alignment,
    commit: bool,
    allow_large: bool,
    tseq: usize,
    numa_node: crate::types::NumaNode,
) -> Option<(NonNull<c_void>, crate::types::ArenaAllocation)> {
    crate::internal::mi_assert!(alignment.get() <= MI_ARENA_SLICE_ALIGN);
    if alignment.get() > MI_ARENA_SLICE_ALIGN {
        return None;
    }

    let found = unsafe { suitable_arenas(heap, tseq, true, numa_node, allow_large) }
        .find_map(|arena| unsafe { mi_arena_try_alloc_at(arena, slice_count, commit, tseq) });
    if found.is_some() || numa_node.is_any() {
        return found;
    }

    unsafe { suitable_arenas(heap, tseq, false, numa_node, allow_large) }
        .find_map(|arena| unsafe { mi_arena_try_alloc_at(arena, slice_count, commit, tseq) })
}

/// # Safety
/// `heap` must remain live and initialized with a stable subprocess association. The heap/subprocess,
/// arena registry, and visited arena metadata/backing must remain live; teardown and registry
/// relinking must not race.
/// Concurrent arena claims and registry growth remain permitted through their allocator protocols.
/// When `commit` is true, any stored commit callback and opaque argument must remain valid for
/// synchronous invocation and the callback must not unwind.
unsafe fn mi_arenas_try_alloc(
    heap: HeapPtr,
    slice_count: crate::types::SliceCount,
    alignment: crate::types::Alignment,
    commit: bool,
    allow_large: bool,
    tseq: usize,
    numa_node: crate::types::NumaNode,
) -> Option<(NonNull<c_void>, crate::types::ArenaAllocation)> {
    crate::internal::mi_assert!(alignment.get() <= MI_ARENA_SLICE_ALIGN);
    if (slice_count.get() as usize).saturating_mul(MI_ARENA_SLICE_SIZE) > MI_ARENA_MAX_SIZE {
        return None;
    }
    // SAFETY: the allocator call contract keeps the borrowed heap, its subprocess registry, and
    // visited arenas live; the returned allocation value is initialized only after a successful
    // bitmap claim.
    if let Some((p, allocation)) = unsafe {
        mi_arenas_try_find_free(
            heap,
            slice_count,
            alignment,
            commit,
            allow_large,
            tseq,
            numa_node,
        )
    } {
        return Some((p, allocation));
    }
    if _mi_preloading() {
        return None;
    }
    if option_is_enabled(OptionId::DisallowOsAlloc) {
        return None;
    }

    let Some(subproc) = (unsafe { heap.subproc() }) else {
        crate::internal::mi_assert_internal!(false);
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
        if arena_count == unsafe { subproc.arena_count(core::sync::atomic::Ordering::Relaxed) } {
            // SAFETY: the reserve lock and function contract keep the subprocess registry/stats live;
            // reserve callbacks remain valid and non-unwinding for the synchronous growth attempt.
            let _ = unsafe {
                mi_arena_reserve(
                    subproc,
                    crate::types::ReservedBytes::new(mi_size_of_slices(slice_count.get() as usize)),
                    crate::types::NumaNode::any(),
                    allow_large,
                )
            };
        }
    }

    // SAFETY: after reserve growth, the allocator contract still keeps the heap registry and arenas
    // live for a second synchronous claim attempt.
    unsafe {
        mi_arenas_try_find_free(
            heap,
            slice_count,
            alignment,
            commit,
            allow_large,
            tseq,
            numa_node,
        )
    }
}

/// # Safety
/// `size` must be nonzero. If non-null, `heap` must be a live initialized
/// borrowed heap with a stable subprocess association. Allocator OS state and
/// every stored arena commit or primitive allocation callback and opaque argument
/// must remain valid for synchronous invocation and must not unwind. Heap,
/// subprocess, arena registry, and backing teardown must not race; concurrent
/// arena claims and growth may proceed through their atomic protocols.
#[inline(never)]
pub(crate) unsafe fn _mi_arenas_alloc_aligned(
    heap: *mut HeapMeta,
    size: usize,
    alignment: usize,
    commit: bool,
    allow_large: bool,
) -> Option<OsAllocation> {
    crate::internal::mi_assert_internal!(size > 0);

    if let Ok(layout) =
        crate::types::LayoutRequest::aligned_at(size, alignment, 0, crate::types::Zeroed::No)
    {
        let req_size = layout.requested();
        let req_align = layout.alignment();
        let req_align_raw = req_align.map_or(0, crate::types::Alignment::get);
        if !option_is_enabled(OptionId::DisallowArenaAlloc)
            && req_size.get() >= MI_ARENA_MIN_OBJ_SIZE
            && req_size.get() <= mi_arena_max_object_size()
            && req_align_raw <= MI_ARENA_SLICE_ALIGN
            && let (Some(slice_count), Some(heap)) = (
                crate::types::SliceCount::from_usize(mi_slice_count_of_size(req_size.get())),
                HeapPtr::new(heap),
            )
        {
            let arena_alignment =
                req_align.unwrap_or_else(|| unsafe { crate::types::Alignment::new_unchecked(1) });
            // SAFETY: the function contract keeps the heap association, registry, and
            // visited arena backing live while the allocation result is produced.
            if let Some((p, allocation)) = unsafe {
                mi_arenas_try_alloc(
                    heap,
                    slice_count,
                    arena_alignment,
                    commit,
                    allow_large,
                    0,
                    crate::types::NumaNode::new(-1),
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
        mi_arena_os_alloc_aligned(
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

/// Search the current heap's suitable arenas for a matching abandoned page and
/// return its claimed ownership capability.
///
/// # Safety
/// `theap` must identify the current thread's live initialized thread heap, with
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
unsafe fn mi_arenas_page_try_find_abandoned(
    theap: *mut ThreadHeap,
    slice_count: crate::types::SliceCount,
    block_size: crate::types::BlockSize,
) -> Option<crate::types::OwnedAbandonedPage> {
    // SAFETY: the raw contract keeps the current thread heap and its associated
    // borrowed heap live for this synchronous arena search.
    let heap = unsafe { _mi_theap_heap(theap) };
    // SAFETY: the caller keeps the thread heap's initialized TLD association
    // live and stable while its thread sequence is read.
    let tseq = unsafe { (*ThreadHeap::tld_local(theap)).thread_seq };
    let slice_count_usize = slice_count.get() as usize;

    let bin = mi_bin_from_block_size(block_size);
    crate::internal::mi_assert_internal!(bin.as_usize() < MI_BIN_COUNT);
    // SAFETY: the live heap prefix contains this bin's initialized atomic
    // abandoned count; concurrent updates use the same atomic protocol.
    if unsafe {
        HeapMeta::abandoned_count_cell(heap, bin).load(core::sync::atomic::Ordering::Relaxed)
    } == 0
    {
        return None;
    }

    let any_numa = crate::types::NumaNode::any();
    let Some(heap_ptr) = HeapPtr::new(heap) else {
        crate::internal::mi_assert_internal!(false);
        return None;
    };
    for arena in unsafe { suitable_arenas(heap_ptr, tseq, true, any_numa, true) } {
        // SAFETY: the iterator keeps the registered arena and heap stable while
        // loading this arena's published page table.
        let arena_pages = unsafe { mi_heap_arena_pages(heap_ptr, arena) };
        if arena_pages.is_null() {
            continue;
        }
        // SAFETY: the non-null published table contains the initialized
        // abandoned bitmap for the checked block-size bin.
        let bitmap = unsafe { Bitmap::from_raw((*arena_pages).pages_abandoned[bin.as_usize()]) };
        let Some(slice_index) = bitmap.try_find_and_claim(tseq, |idx| unsafe {
            mi_arena_try_claim_abandoned_at(idx, arena.as_ptr())
        }) else {
            continue;
        };
        // SAFETY: the live bitmap's atomic claim transfers ownership of
        // one matching abandoned page; this epoch projects and records it.
        let owned_page = unsafe {
            let page = mi_arena_page_at_slice(arena, slice_index);
            let page_raw = page.as_ptr();
            crate::internal::mi_assert_internal!(mi_page_is_owned(page_raw));
            crate::internal::mi_assert_internal!(mi_page_is_abandoned(page_raw));
            crate::internal::mi_assert_internal!(mi_heap_has_page(heap_ptr, arena, page));
            HeapMeta::abandoned_count_cell(heap, bin)
                .fetch_sub(1, core::sync::atomic::Ordering::Relaxed);
            (*theap).stats.pages_reclaim_on_alloc.increase(1);
            (*theap).stats.pages_abandoned.decrease(1);
            crate::types::OwnedAbandonedPage::new_unchecked(page)
        };
        let page_raw = owned_page.page().as_ptr();
        // SAFETY: the owned claim keeps this abandoned page's local and
        // remote free-list metadata live through collection.
        unsafe { crate::allocator::page::collect_page_free_lists_abandoned(&owned_page, false) };
        let arena_raw = arena.as_ptr();
        // SAFETY: the claimed page and arena membership keep this exact
        // range's free bitmap live for the assertion-only check.
        crate::internal::mi_assert_internal!(unsafe {
            BinnedBitmap::from_raw((*arena_raw).slices_free)
                .all_clear(slice_index, slice_count_usize)
        });
        // SAFETY: claimed ownership stabilizes the initialized page
        // commitment field for this assertion-only snapshot.
        let committed = unsafe { crate::allocator::page::mi_page_slice_committed(page_raw) };
        crate::internal::mi_assert_internal!(
            committed.is_some()
                // SAFETY: the live arena membership covers this exact
                // committed-bitmap range during the claim.
                || unsafe {
                    Bitmap::from_raw((*arena_raw).slices_committed)
                        .all_set(slice_index, slice_count_usize)
                }
        );
        // SAFETY: the live arena membership covers this exact dirty
        // bitmap range during the claim.
        crate::internal::mi_assert_internal!(unsafe {
            Bitmap::from_raw((*arena_raw).slices_dirty).all_set(slice_index, slice_count_usize)
        });
        // SAFETY: the owned abandoned page preserves geometry and
        // backing through these assertion-only metadata reads.
        unsafe {
            crate::internal::mi_assert_internal!(crate::types::ptr_is_aligned(
                mi_page_slice_start(page_raw),
                MI_PAGE_ALIGN
            ));
            crate::internal::mi_assert_internal!(
                crate::allocator::page_map::_mi_ptr_page(mi_page_start(page_raw).cast())
                    == page_raw
            );
            crate::internal::mi_assert_internal!(mi_page_block_size(page_raw) == block_size.get());
            crate::internal::mi_assert_internal!(!mi_page_is_full_local(page_raw));
        }
        return Some(owned_page);
    }
    None
}

/// # Safety
/// `theap` must identify the current thread's live initialized thread heap, with exclusive local
/// access to its heap/TLD association and arena-page table. Its heap, TLD, subprocess arena registry,
/// page map, and any allocated arena or OS backing must remain live and stable through construction;
/// teardown or non-protocol relinking must not race. Stored arena commit and primitive OS callbacks,
/// including their opaque arguments, must remain valid for synchronous invocation and must not unwind.
/// `slice_count` must describe a nonzero page allocation, and `block_alignment` must be zero or a
/// valid allocator alignment; its value alone determines arena versus OS-aligned policy.
unsafe fn mi_arenas_page_alloc_fresh_area(
    theap: *mut ThreadHeap,
    slice_count: crate::types::SliceCount,
    block_alignment: Option<crate::types::Alignment>,
    commit: bool,
) -> Option<PendingFreshPage> {
    let block_alignment = block_alignment.map_or(0, crate::types::Alignment::get);
    let os_align = block_alignment > MI_PAGE_MAX_OVERALLOC_ALIGN;
    let allow_large = true;
    let page_alignment = MI_ARENA_SLICE_ALIGN;
    // SAFETY: the fresh-area contract keeps the current thread heap and its
    // borrowed heap association live for this synchronous allocation attempt.
    let heap = unsafe { _mi_theap_heap(theap) };
    // SAFETY: the caller keeps the current thread heap's initialized TLD
    // association live and stable throughout the allocation attempt.
    let tld = unsafe { ThreadHeap::tld_local(theap) };
    // SAFETY: the live TLD keeps its initialized NUMA policy readable.
    let numa_node = crate::types::NumaNode::new(unsafe { (*tld).numa_node });

    let slice_count_usize = slice_count.get() as usize;
    let alloc_size = mi_size_of_slices(slice_count_usize);
    let arena_pending = if !option_is_enabled(OptionId::DisallowArenaAlloc)
        && !os_align
        && slice_count_usize <= mi_arena_max_object_size() / MI_ARENA_SLICE_SIZE
    {
        let Some(heap_ptr) = HeapPtr::new(heap) else {
            crate::internal::mi_assert_internal!(false);
            return None;
        };
        // SAFETY: the fixed arena page alignment is nonzero and power-of-two.
        let page_alignment = unsafe { crate::types::Alignment::new_unchecked(page_alignment) };
        // SAFETY: the live initialized TLD remains stable under current-thread ownership.
        let thread_seq = unsafe { (*tld).thread_seq };
        // SAFETY: the fresh-page contract keeps the heap/TLD association, arena registry, and
        // backing live while the owned allocation result is produced.
        let arena_allocation = unsafe {
            mi_arenas_try_alloc(
                heap_ptr,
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
            let start = arena_start.as_ptr().cast::<u8>();
            // SAFETY: successful arena allocation returned live backing and a
            // matching memid owned by this pending transaction.
            let mut pending = unsafe { PendingFreshPage::new(start, alloc_size, memid) };
            // SAFETY: the owned arena allocation preserves its registered arena
            // identity and exact range; the live heap table is ensured before
            // the page start bit becomes visible.
            let arena_pages = unsafe { mi_heap_ensure_arena_pages(heap_ptr, arena) };
            // SAFETY: the ensured bitmap belongs to this live heap and exact
            // arena; the pending allocation owns its clear range start bit.
            if unsafe { pending.install_heap_page_bit(arena_pages, range.start_usize()) } {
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
        let alloc = unsafe { mi_arena_os_alloc_aligned(request, true, allow_large) }?;
        let start = alloc.ptr.cast::<u8>();
        // SAFETY: the OS allocator returned this live allocation and matching
        // memid; both are now exclusively owned by the pending transaction.
        unsafe { PendingFreshPage::new(start.as_ptr(), alloc_size, alloc.memid) }
    };
    let start = pending.start();
    crate::internal::mi_assert_internal!(crate::types::ptr_is_aligned(start, MI_PAGE_ALIGN));
    crate::internal::mi_assert_internal!(
        !os_align
            || crate::types::ptr_is_aligned(unsafe { start.add(page_alignment) }, block_alignment)
    );
    Some(pending)
}

unsafe fn mi_page_block_start(block_size: crate::types::BlockSize, os_align: bool) -> usize {
    let block_size = block_size.get();
    if os_align {
        return MI_PAGE_ALIGN;
    }
    // SAFETY: allocator OS page configuration is initialized before fresh pages are laid out.
    let os_page_size = crate::allocator::os::_mi_os_page_size_typed().get();
    if block_size != 0
        && block_size.is_multiple_of(os_page_size)
        && (os_page_size <= MI_PAGE_ALIGN / 4
            || (cfg!(feature = "guarded")
                && os_page_size <= MI_PAGE_ALIGN
                && block_size > os_page_size))
    {
        _mi_align_up(crate::allocator::page::mi_page_info_size(), os_page_size)
    } else if block_size.is_power_of_two() && block_size <= MI_PAGE_MAX_START_BLOCK_ALIGN2 {
        _mi_align_up(crate::allocator::page::mi_page_info_size(), block_size)
    } else if block_size != 0 && block_size.is_multiple_of(MI_PAGE_OSPAGE_BLOCK_ALIGN2) {
        _mi_align_up(
            crate::allocator::page::mi_page_info_size(),
            MI_PAGE_OSPAGE_BLOCK_ALIGN2,
        )
    } else {
        crate::allocator::page::mi_page_info_size()
    }
}

/// Allocate, initialize, register, and publish one fresh uninitialized page.
///
/// # Safety
/// `theap` must identify the current thread's live initialized thread heap, with
/// exclusive local access to page metadata initialization and stats publication.
/// `slice_count` must describe a nonzero allocation large enough for the requested
/// nonzero `block_size`; `block_alignment` must be zero or a valid allocator
/// alignment. The heap/TLD association, arena registry and page tables, page map,
/// allocator OS state, backing memory, and stored callbacks/arguments must remain
/// live and stable through rollback or publication. Synchronous callbacks must
/// not unwind; teardown and non-protocol metadata mutation must not race.
unsafe fn mi_arenas_page_alloc_fresh(
    theap: *mut ThreadHeap,
    slice_count: crate::types::SliceCount,
    block_size: crate::types::BlockSize,
    block_alignment: Option<crate::types::Alignment>,
    commit: bool,
) -> Option<crate::types::PageHandle<crate::types::Uninit>> {
    let block_size_raw = block_size.get();
    let block_alignment_raw = block_alignment.map_or(0, crate::types::Alignment::get);
    let os_align = block_alignment_raw > MI_PAGE_MAX_OVERALLOC_ALIGN;
    let slice_count_usize = slice_count.get() as usize;
    let alloc_size = mi_size_of_slices(slice_count_usize);
    // SAFETY: the fresh-page contract is forwarded unchanged to the backing
    // transaction, which returns sole rollback ownership on success.
    let mut pending =
        (unsafe { mi_arenas_page_alloc_fresh_area(theap, slice_count, block_alignment, commit) })?;
    let slice_start = pending.start();
    let mut memid = pending.memid();

    let (page, block_start) = if let Some(a) = memid.as_arena() {
        let arena = a.arena().as_ptr();
        // SAFETY: every initialized arena owns a non-null `pages_meta` array
        // indexed by slice index, and `a.range().start_usize()` is in bounds.
        let page_meta = unsafe { (*arena).pages_meta.add(a.range().start_usize()) };
        // SAFETY: this transaction exclusively owns the selected fresh metadata
        // slot, whose `block_size` field is initialized and zeroed.
        crate::internal::mi_assert_internal!(unsafe { (*page_meta).block_size == 0 });
        let block_start = if block_size_raw >= size_of::<usize>()
            && block_size_raw <= MI_PAGE_BLOCK_START_MAX_OFFSET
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
            pending.set_separate_page_meta(PagePtr::new_unchecked(page_meta));
        }
        (page_meta, block_start)
    } else {
        // SAFETY: allocator OS page configuration is initialized and stable here.
        (slice_start.cast::<Page>(), unsafe {
            mi_page_block_start(block_size, os_align)
        })
    };

    let mut commit_size = crate::types::CommittedBytes::new(0);
    if !memid.initially_committed() {
        let mut commit_size_raw =
            _mi_align_up(block_start + block_size_raw, MI_PAGE_MIN_COMMIT_SIZE);
        if commit_size_raw > alloc_size {
            commit_size_raw = alloc_size;
        }
        commit_size = crate::types::CommittedBytes::new(commit_size_raw);
        // SAFETY: an uncommitted pending backing necessarily carries its exact
        // arena/range MemId; the backing and callback remain live for this synchronous commit.
        let Some(a) = memid.as_arena() else {
            crate::internal::mi_assert_internal!(false);
            return None;
        };
        unsafe { mi_arena_commit(a.arena(), a.range(), commit_size) }?;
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
            unsafe {
                mi_track_mem_defined(slice_start.cast(), slice_count_usize * MI_ARENA_SLICE_SIZE)
            };
        } else {
            // SAFETY: the committed nonzero backing belongs exclusively to this
            // transaction and tracking covers its exact slice extent.
            unsafe {
                mi_track_mem_undefined(slice_start.cast(), slice_count_usize * MI_ARENA_SLICE_SIZE)
            };
        }
    }
    if MI_DEBUG
        && memid.initially_zero()
        && memid.initially_committed()
        // SAFETY: the committed live backing covers the complete pending page
        // extent and remains readable during this diagnostic scan.
        && !unsafe { mi_mem_is_zero(slice_start.cast(), alloc_size) }
    {
        crate::allocator::options::_mi_error_message_fmt(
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
    crate::internal::mi_assert_internal!(reserved > 0 && u16::try_from(reserved).is_ok());

    // SAFETY: the pending transaction exclusively owns this live page metadata
    // location. The checked layout values initialize its coupled reserved,
    // start, block-size, commit, MemId, and zero-state fields before registration.
    unsafe {
        Page::set_reserved_count(page, crate::types::ReservedBlockCount::new(reserved as u16));
        (*page).start = slice_start.add(block_start);
        (*page).block_size = block_size_raw;
        crate::allocator::page::mi_page_set_slice_committed(
            page,
            core::num::NonZeroUsize::new(commit_size.get()),
        );
        (*page).memid = memid;
        (*page).free_is_zero = memid.initially_zero();
    };
    // SAFETY: the selected metadata address is non-null and aligned within the
    // transaction's live allocation.
    let page_ptr = unsafe { PagePtr::new_unchecked(page) };
    // SAFETY: the freshly initialized page's available-list head is readable
    // and remains transaction-exclusive before registration.
    crate::internal::mi_assert_internal!(unsafe { page_ptr.free().is_empty() });
    // SAFETY: the initialized metadata location and MemId remain stable, so its
    // separate/colocated classification is readable.
    crate::internal::mi_assert_internal!(
        memid.is_arena() == unsafe { mi_page_meta_is_separated(page) }
    );
    // SAFETY: the freshly initialized page geometry remains stable and its
    // recorded slice start must match the transaction backing.
    crate::internal::mi_assert_internal!(unsafe { mi_page_slice_start(page) } == slice_start);

    // SAFETY: the fresh page is transaction-exclusive and not yet registered
    // in `page_map` or `pages_abandoned`; initialize `xthread_free` directly to
    // `(None, Owned)` before `pending.register` publishes the page (`Release`).
    unsafe {
        page_ptr
            .thread_free_cell()
            .store_relaxed(crate::types::ThreadFreeWord::from_parts(
                None,
                crate::types::ThreadFreeOwner::Owned,
            ));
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
        (*theap).stats.pages.increase(1);
        let stats_bin = _mi_page_stats_bin(page);
        (*theap).stats.page_bins[stats_bin].increase(1);
    };

    crate::internal::mi_assert_internal!(crate::types::ptr_is_aligned(
        // SAFETY: registration keeps the initialized page geometry live and
        // stable through this alignment validation.
        unsafe { mi_page_slice_start(page) },
        MI_PAGE_ALIGN
    ));
    // SAFETY: registration keeps the initialized page start and page-map entry
    // live and stable through this identity validation.
    crate::internal::mi_assert_internal!(unsafe {
        crate::allocator::page_map::_mi_ptr_page(mi_page_start(page).cast()) == page
    });
    // SAFETY: registration keeps the initialized block-size field readable.
    crate::internal::mi_assert_internal!(unsafe { mi_page_block_size(page) } == block_size_raw);
    // SAFETY: the initialized owner word remains claimed and the page has not
    // yet been attached to a thread heap, so abandoned state is readable.
    crate::internal::mi_assert_internal!(unsafe { mi_page_is_abandoned(page) });
    // SAFETY: the initialized atomic owner word remains live after the
    // successful claim and before the uninitialized-page witness is published.
    crate::internal::mi_assert_internal!(unsafe { mi_page_is_owned(page) });

    if crate::pal::HAS_TRANSPARENT_HUGE_PAGES && memid.is_arena() {
        // SAFETY: the live TLD names the subprocess whose arena served this
        // published page, and rollback is no longer possible past registration.
        unsafe {
            let tld = ThreadHeap::tld_local(theap);
            thp::mi_arena_thp_pages_added(
                SubprocPtr::new_unchecked((*tld).subproc),
                mi_page_full_size(page_ptr).get(),
            );
        }
    }

    Some(registered.publish())
}

#[must_use = "the page-state capability must be consumed by the page allocator"]
pub(crate) enum ArenaPageAllocation {
    Claimed(crate::types::OwnedAbandonedPage),
    Active(crate::types::ActivePage),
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

/// Complete fresh-page initialization or release the still-uninitialized page
/// through its matching allocation identity.
///
/// # Safety
/// `owner` must be the live current-thread owner of the registered `page`, with
/// local ownership of its metadata and stats. The page must be detached, have
/// no used blocks, and retain its claimed thread-free owner bit. Its backing,
/// initialized MemId and geometry, page map, heap/TLD association, and allocator
/// teardown state must remain stable through initialization or cleanup.
unsafe fn mi_arenas_page_finish_fresh(
    owner: crate::types::ThreadHeapLocal,
    page: crate::types::PageHandle<crate::types::Uninit>,
) -> Option<crate::types::ActivePage> {
    // SAFETY: the caller proves `owner` is the live current-thread owner and
    // `page` is its registered uninitialized-page capability.
    match unsafe { crate::allocator::page::mi_page_init_typed(owner, page) } {
        Ok(active) => Some(active),
        Err(page) => {
            let page_ptr = page.ptr();
            // SAFETY: failed initialization returns the same live, registered,
            // detached page with no used blocks; returning its owner to the
            // abandoned state preserves the claimed thread-free owner bit.
            unsafe { mi_page_set_theap(page_ptr.as_ptr(), ptr::null_mut()) };
            // SAFETY: the failed-init page remains registered with stable MemId
            // and geometry, has no used blocks or queue links, and the owner
            // transition above established abandoned claimed ownership.
            let all_free = unsafe { page.into_all_free_after_failed_init() };
            // SAFETY: `owner` is the matching live stats owner; the all-free
            // witness carries the exact detached registered allocation through
            // page-map, heap-bit, accounting, and backing release.
            let destroyed = unsafe { _mi_arenas_page_free_typed(all_free, owner) };
            let _ = destroyed.page();
            None
        }
    }
}

/// # Safety
/// `owner` must identify the current thread's live initialized thread heap with
/// local access to its heap/TLD association and page initialization.
/// Its heap, TLD, subprocess arena registry, page map, arena metadata/backing,
/// and allocation callbacks must remain live and stable; callbacks invoked
/// synchronously must not unwind. Teardown and non-protocol relinking must not
/// race, while abandoned claims and remote frees may use their atomic protocols.
unsafe fn mi_arenas_page_regular_alloc(
    owner: crate::types::ThreadHeapLocal,
    slice_count: crate::types::SliceCount,
    block_size: crate::types::BlockSize,
) -> Option<ArenaPageAllocation> {
    let theap = owner.ptr().as_ptr();
    // SAFETY: the regular-allocation contract supplies the live thread heap,
    // registry, arena backing, and atomic abandoned-page claim epoch.
    if let Some(page) = unsafe { mi_arenas_page_try_find_abandoned(theap, slice_count, block_size) }
    {
        return Some(ArenaPageAllocation::Claimed(page));
    }

    let commit_on_demand = option_get(OptionId::PageCommitOnDemand);
    let slice_count_usize = slice_count.get() as usize;
    let commit = slice_count_usize <= mi_slice_count_of_size(MI_PAGE_MIN_COMMIT_SIZE)
        // SAFETY: allocator OS configuration remains initialized and stable for
        // this policy read during fresh-page selection.
        || (commit_on_demand == 2 && _mi_os_has_overcommit())
        || commit_on_demand == 0;
    // SAFETY: the regular-allocation contract keeps the current thread heap,
    // backing transaction, page map, and callbacks live; zero alignment selects
    // ordinary page geometry for this checked size-class slice count.
    let page_uninit =
        (unsafe { mi_arenas_page_alloc_fresh(theap, slice_count, block_size, None, commit) })?;
    let page = page_uninit.ptr().as_ptr();
    // SAFETY: the registered uninitialized page keeps its initialized memid
    // readable until the consuming initialization or cleanup below.
    crate::internal::mi_assert_internal!(
        unsafe { (*page).memid.as_arena() }.is_none_or(|a| a.range().count() == slice_count)
    );
    // SAFETY: the regular-allocation contract keeps the current thread heap
    // and returned registered page stable through consuming init-or-cleanup.
    unsafe { mi_arenas_page_finish_fresh(owner, page_uninit) }.map(ArenaPageAllocation::Active)
}

/// # Safety
/// `owner` must identify the current thread's live initialized thread heap with
/// local access to fresh-page initialization. Its heap/TLD, arena
/// registry and backing, page map, allocator OS state, and stored callbacks must
/// remain live and stable; synchronously invoked callbacks must not unwind and
/// teardown must not race.
#[inline(never)]
unsafe fn mi_arenas_page_singleton_alloc(
    owner: crate::types::ThreadHeapLocal,
    block_size: crate::types::BlockSize,
    block_alignment: Option<crate::types::Alignment>,
) -> Option<ArenaPageAllocation> {
    let theap = owner.ptr().as_ptr();
    let block_size_raw = block_size.get();
    let block_alignment_raw = block_alignment.map_or(0, crate::types::Alignment::get);
    let os_align = block_alignment_raw > MI_PAGE_MAX_OVERALLOC_ALIGN;
    // SAFETY: allocator OS page configuration is initialized and stable during singleton layout.
    let info_size = unsafe { mi_page_block_start(block_size, os_align) };
    let full_size = info_size.checked_add(block_size_raw)?;
    let slice_count = mi_slice_count_of_size(full_size);
    let slice_count = crate::types::SliceCount::from_usize(slice_count)?;
    // SAFETY: the singleton-allocation contract keeps the current thread heap,
    // backing transaction, page map, and callbacks live for this derived slice
    // count and caller-validated optional alignment.
    let page_uninit = (unsafe {
        mi_arenas_page_alloc_fresh(theap, slice_count, block_size, block_alignment, true)
    })?;
    let page = page_uninit.ptr().as_ptr();
    // SAFETY: the registered uninitialized singleton keeps its reserved-count
    // metadata live and readable until consuming initialization or cleanup.
    crate::internal::mi_assert_internal!(unsafe { Page::reserved_count(page).get() == 1 });
    // SAFETY: the singleton-allocation contract keeps the current thread heap
    // and returned registered page stable through consuming init-or-cleanup.
    unsafe { mi_arenas_page_finish_fresh(owner, page_uninit) }.map(ArenaPageAllocation::Active)
}

/// # Safety
/// `owner` must identify the current thread's live initialized thread heap with
/// local access to page allocation and initialization. Its heap/TLD, arena
/// registry and backing, page map, allocator OS state, and stored callbacks must
/// remain live and stable; synchronously invoked callbacks must not unwind and
/// teardown or non-protocol relinking must not race.
#[inline(never)]
pub(crate) unsafe fn _mi_arenas_page_alloc(
    owner: crate::types::ThreadHeapLocal,
    block_size: crate::types::BlockSize,
    block_alignment: Option<crate::types::Alignment>,
) -> Option<ArenaPageAllocation> {
    let block_size_raw = block_size.get();
    let block_alignment_raw = block_alignment.map_or(0, crate::types::Alignment::get);
    let allocation = if block_alignment_raw > MI_PAGE_MAX_OVERALLOC_ALIGN {
        crate::internal::mi_assert_internal!(block_alignment_raw.is_power_of_two());
        // SAFETY: the outer contract keeps the thread heap, registry/backing,
        // page map, OS state, and callbacks live for singleton initialization.
        unsafe { mi_arenas_page_singleton_alloc(owner, block_size, block_alignment) }
    } else if block_size_raw <= MI_SMALL_MAX_OBJ_SIZE {
        unsafe { mi_arenas_page_regular_alloc(owner, MI_SMALL_PAGE_SLICE_COUNT, block_size) }
    } else if block_size_raw <= MI_MEDIUM_MAX_OBJ_SIZE {
        unsafe { mi_arenas_page_regular_alloc(owner, MI_MEDIUM_PAGE_SLICE_COUNT, block_size) }
    } else if block_size_raw <= MI_LARGE_MAX_OBJ_SIZE {
        // Fall back to a singleton page when an arena cannot fit a full 4 MiB
        // large page (for example 2-4 MiB fixed-region kernel heaps).
        unsafe { mi_arenas_page_regular_alloc(owner, MI_LARGE_PAGE_SLICE_COUNT, block_size) }
            .or_else(|| unsafe {
                mi_arenas_page_singleton_alloc(owner, block_size, block_alignment)
            })
    } else {
        // SAFETY: the outer contract keeps the thread heap, registry/backing,
        // page map, OS state, and callbacks live for singleton initialization.
        unsafe { mi_arenas_page_singleton_alloc(owner, block_size, block_alignment) }
    };
    let allocation = allocation?;
    let page = allocation.page().as_ptr();
    crate::internal::mi_assert_internal!(crate::types::ptr_is_aligned(
        // SAFETY: either returned capability keeps this live page's initialized
        // arena geometry readable through validation.
        unsafe { mi_page_slice_start(page) },
        MI_PAGE_ALIGN
    ));
    // SAFETY: either returned capability keeps its initialized page start and
    // page-map association live for validation.
    crate::internal::mi_assert_internal!(unsafe {
        crate::allocator::page_map::_mi_ptr_page(mi_page_start(page).cast()) == page
    });
    crate::internal::mi_assert_internal!(
        block_alignment_raw <= MI_PAGE_MAX_OVERALLOC_ALIGN
            || crate::types::ptr_is_aligned(
                // SAFETY: either returned capability keeps this initialized
                // page start readable for the requested alignment check.
                unsafe { mi_page_start(page) },
                block_alignment_raw
            )
    );
    Some(allocation)
}

/// Consume one all-free page through page-map removal, accounting, arena-bit
/// release, and backing release.
///
/// # Safety
/// `page_wrapper` must retain the claimed thread-free owner bit and represent a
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
pub(crate) unsafe fn _mi_arenas_page_free_internal<S>(
    page_wrapper: crate::types::AllFreePage<S>,
    current_theap: Option<crate::types::ThreadHeapLocal>,
) -> crate::types::DestroyedPage {
    let page_ptr = page_wrapper.page();
    let page = page_ptr.as_ptr();
    let current_theapx = current_theap
        .map(|theap| theap.ptr().as_ptr())
        .unwrap_or(ptr::null_mut());

    // SAFETY: the claimed page keeps its initialized slice geometry live for
    // this assertion-only alignment check.
    crate::internal::mi_assert_internal!(crate::types::ptr_is_aligned(
        unsafe { mi_page_slice_start(page) },
        MI_PAGE_ALIGN
    ));
    // SAFETY: the same stable geometry permits the original page-start lookup
    // and page-map round trip, evaluated only with internal assertions enabled.
    crate::internal::mi_assert_internal!(unsafe {
        crate::allocator::page_map::_mi_ptr_page(mi_page_start(page).cast()) == page
    });
    // SAFETY: the retained thread-free claim keeps the initialized ownership
    // word stable through this assertion-only predicate.
    crate::internal::mi_assert_internal!(unsafe { mi_page_is_owned(page) });
    // SAFETY: the all-free capability and excluded non-protocol mutation keep
    // the initialized used count stable through this assertion-only predicate.
    crate::internal::mi_assert_internal!(unsafe { mi_page_all_free(page) });
    // SAFETY: the detached all-free page remains in its caller-proven abandoned
    // state through this assertion-only predicate.
    crate::internal::mi_assert_internal!(unsafe { mi_page_is_abandoned(page) });
    // SAFETY: the caller excludes relinking; preserve the original next read
    // followed by the short-circuited previous read inside the assertion.
    crate::internal::mi_assert_internal!(unsafe {
        page_ptr.queue_next().is_none() && page_ptr.queue_prev().is_none()
    });
    // SAFETY: the page's initialized MemId remains stable through this arena
    // classification before any publication is removed.
    let arena_membership = if unsafe { (*page).memid.is_arena() } {
        // SAFETY: the caller-proven arena page retains its live heap, MemId,
        // arena table, and published start bit through the operation snapshot.
        let membership = unsafe { PageArenaMembership::from_page(page_ptr).unwrap_unchecked() };
        Some(membership)
    } else {
        None
    };

    // SAFETY: the claimed initialized page keeps its block-size classification
    // stable while selecting the accounting bin before publication removal.
    let stats_bin = unsafe { _mi_page_stats_bin(page) };
    if !current_theapx.is_null() {
        // SAFETY: the supplied current-thread stats owner remains live and
        // exclusively mutable; preserve bin-before-pages decrement order.
        unsafe {
            (*current_theapx).stats.page_bins[stats_bin].decrease(1);
            (*current_theapx).stats.pages.decrease(1);
        }
    } else {
        // SAFETY: the page's initialized heap association remains live and
        // stable while selecting the atomic statistics owner.
        let heap = unsafe { mi_page_heap(page) };
        // SAFETY: the owning heap's atomic statistics remain live; preserve
        // bin-before-pages decrement order under the MT protocol.
        unsafe {
            (*heap).stats.page_bins[stats_bin].decrease(1);
            (*heap).stats.pages.decrease(1);
        }
    }

    // SAFETY: the page's initialized full flag remains stable; short circuiting
    // preserves the original debug-gate-before-full-read order.
    if MI_DEBUG
        && !unsafe { mi_page_is_full_local(page) }
        && let Some(membership) = arena_membership.as_ref()
    {
        // SAFETY: the live page's initialized block size remains stable while
        // selecting the debug abandoned-bitmap bin.
        let bin = mi_bin_from_block_size(unsafe { mi_page_block_size_typed(page) });
        let arena = membership.arena().as_ptr();
        let range = membership.range();
        let slice_index = range.start_usize();
        let slice_count = range.count_usize();
        let arena_pages = membership.arena_pages().as_ptr();
        // SAFETY: this operation-scoped membership snapshot keeps the arena,
        // page table, and checked bitmap range live for the ordered debug-only
        // verification; no publication has been removed yet.
        unsafe {
            crate::internal::mi_assert_internal!(
                BinnedBitmap::from_raw((*arena).slices_free).all_clear(slice_index, slice_count)
            );
            let committed = crate::allocator::page::mi_page_slice_committed(page);
            crate::internal::mi_assert_internal!(
                committed.is_some()
                    || Bitmap::from_raw((*arena).slices_committed)
                        .all_set(slice_index, slice_count)
            );
            crate::internal::mi_assert_internal!(
                !Bitmap::from_raw((*arena_pages).pages_abandoned[bin.as_usize()])
                    .is_set(slice_index)
            );
            crate::internal::mi_assert_internal!(
                Bitmap::from_raw((*arena_pages).pages).is_set(slice_index)
            );
        }
    }

    // SAFETY: the page is still registered and the caller owns this terminal
    // transition; unregister it before clearing arena publication or backing.
    unsafe { _mi_page_map_unregister(page) };
    if crate::pal::HAS_TRANSPARENT_HUGE_PAGES && arena_membership.is_some() {
        thp::mi_arena_thp_pages_removed(unsafe { mi_page_full_size(page_ptr) }.get());
    }
    if let Some(membership) = arena_membership {
        let arena = membership.arena().as_ptr();
        let range = membership.range();
        let slice_index = range.start_usize();
        let slice_count = range.count_usize();
        let arena_pages = membership.arena_pages().as_ptr();
        // SAFETY: the validated membership identifies this live heap table and
        // published start bit; this is its single terminal clear.
        unsafe { Bitmap::from_raw((*arena_pages).pages) }.clear_bit(slice_index);
        // SAFETY: the page metadata remains live after unregister and before
        // backing release; preserve the committed-size read after page-bit clear.
        if let Some(committed) = unsafe { crate::allocator::page::mi_page_slice_committed(page) } {
            let total_slices = committed.get() / MI_ARENA_SLICE_SIZE;
            crate::internal::mi_assert_internal!(slice_count >= total_slices);
            if total_slices > 0 {
                // SAFETY: the decoded arena range bounds `total_slices`; publish
                // committed coverage only after clearing the heap page bit.
                let _ = unsafe { Bitmap::from_raw((*arena).slices_committed) }
                    .set_range(slice_index, total_slices);
            }
            let extra = committed.get() % MI_ARENA_SLICE_SIZE;
            if extra > 0 {
                // SAFETY: the live arena names its live subprocess statistics;
                // atomically remove the partial committed tail after bitmap publication.
                unsafe {
                    (*(*arena).subproc).stats.committed.decrease(extra);
                }
            }
        } else {
            // SAFETY: the stable membership range covers initialized committed
            // bitmap storage for this assertion-only zero-commit check.
            crate::internal::mi_assert_internal!(unsafe {
                Bitmap::from_raw((*arena).slices_committed).all_set(slice_index, slice_count)
            });
        }
        // SAFETY: every arena page stores separated metadata in `pages_meta`;
        // clear its block size immediately before releasing the backing.
        unsafe { (*page).block_size = 0 };
    }
    // SAFETY: all registration and arena publication has been removed in the
    // required order. Materialize slice start, full size, then MemId in the
    // original call expression, consume the backing once, and terminalize the
    // all-free capability without any subsequent page access.
    unsafe {
        _mi_arenas_free(
            mi_page_slice_start(page).cast(),
            mi_page_full_size(PagePtr::new_unchecked(page)).get(),
            (*page).memid,
        );
        page_wrapper.into_destroyed_after_arena_free()
    }
}

/// # Safety
/// `page` must be an all-free page removed from its page queue, or a registered
/// failed-init page with no used blocks and no queue links after its owner was
/// returned to the abandoned state. It must retain claimed thread-free ownership
/// and stable MemId, geometry, page-map, and heap arena-bit state. `owner` must
/// be the live thread heap responsible for the page's allocation statistics;
/// concurrent relink, claim, mutation, and teardown are excluded through release.
pub(crate) unsafe fn _mi_arenas_page_free_typed<S>(
    page: crate::types::AllFreePage<S>,
    owner: crate::types::ThreadHeapLocal,
) -> crate::types::DestroyedPage {
    // SAFETY: the consumed all-free witness proves the detached page state, and
    // `owner` is the live local heap responsible for its release accounting.
    // Both remain valid while the internal path unregisters and frees backing.
    unsafe { _mi_arenas_page_free_internal(page, Some(owner)) }
}

/// Re-publish a claimed abandoned arena page through mapped-abandoned state.
///
/// # Safety
/// `page` must be a live initialized claimed abandoned page that is neither full,
/// all-free, singleton, nor already mapped-abandoned. `arena_memid` must be the
/// arena MemId decoded from that same page. Its associated thread heap, stats,
/// arena membership, backing, and page metadata must remain live and stable for
/// the transition. Concurrent claim, relink, reassignment, or teardown is
/// excluded; protocol remote-free publication remains allowed.
#[inline(never)]
pub(crate) unsafe fn _mi_arenas_page_try_reabandon_to_mapped_arena(
    page: crate::types::OwnedAbandonedPage,
    arena_memid: crate::types::ArenaMemId,
) -> Result<crate::types::AbandonedDisposition, crate::types::OwnedAbandonedPage> {
    // SAFETY: the contract keeps the claimed page, decoded arena identity,
    // associated heap, stats, page map, metadata, and backing stable for this
    // synchronous transaction. The block consumes the ownership witness once
    // and returns the exact resulting disposition.
    unsafe {
        // Validate eligibility and the caller's decoded arena identity.
        let page_ptr = page.page();
        let page_raw = page_ptr.as_ptr();
        crate::internal::mi_assert_internal!(crate::types::ptr_is_aligned(
            mi_page_slice_start(page_raw),
            MI_PAGE_ALIGN
        ));
        crate::internal::mi_assert_internal!(
            crate::allocator::page_map::_mi_ptr_page(mi_page_start(page_raw).cast()) == page_raw
        );
        crate::internal::mi_assert_internal!(mi_page_is_owned(page_raw));
        crate::internal::mi_assert_internal!(mi_page_is_abandoned(page_raw));
        crate::internal::mi_assert_internal!(!mi_page_is_abandoned_mapped(page_raw));
        crate::internal::mi_assert_internal!(!mi_page_is_full_local(page_raw));
        crate::internal::mi_assert_internal!(!mi_page_all_free(page_raw));
        crate::internal::mi_assert_internal!(!mi_page_is_singleton(page_raw));

        crate::internal::mi_assert_internal!((*page_raw).memid.as_arena() == Some(arena_memid));
        if mi_page_is_full_local(page_raw) || mi_page_is_abandoned_mapped(page_raw) {
            return Err(page);
        }

        // Reconcile source-heap stats before republishing the page.
        let Some(theap) = _mi_page_associated_theap_peek(page_ptr) else {
            return Err(page);
        };
        let theap = theap.as_ptr();

        (*theap).stats.pages_reabandon_full.increase(1);
        (*theap).stats.pages_abandoned.adjust_decrease(1);
        // Consume claimed ownership through publication or terminal release.
        let outcome = _mi_arenas_page_abandon_internal(
            page,
            crate::types::ThreadHeapLocal::new_unchecked(
                crate::types::ThreadHeapPtr::new_unchecked(theap),
            ),
        );
        match outcome {
            crate::types::PageAbandonOutcome::Abandoned => {
                Ok(crate::types::AbandonedDisposition::Mapped)
            }
            crate::types::PageAbandonOutcome::Destroyed => {
                Ok(crate::types::AbandonedDisposition::Destroyed(
                    crate::types::DestroyedPage::new_unchecked(page_ptr),
                ))
            }
        }
    }
}

#[cfg(test)]
mod claim_tests {
    use super::*;
    use crate::internal::bitmap::{TestBinnedBitmap, TestBitmap};
    use core::mem::MaybeUninit;

    #[test]
    fn arena_start_index_stays_inside_the_typed_cycle_domain() {
        let index = |value| ArenaIndex::from_usize(value).expect("test cycle is arena-bounded");
        assert_eq!(mi_arena_start_idx(7, 4, 11, index(0)).get(), 0);
        assert_eq!(mi_arena_start_idx(7, 4, 11, index(1)).get(), 0);
        assert_eq!(mi_arena_start_idx(0, 4, 3, index(2)).get(), 1);
        assert_eq!(mi_arena_start_idx(7, 1, 4, index(3)).get(), 1);
        assert_eq!(mi_arena_start_idx(7, 0, 7, index(5)).get(), 2);
        assert_eq!(
            mi_arena_start_idx(321, 50_000, 9, index(crate::types::MI_MAX_ARENAS - 1)).get()
                as usize,
            321 % (crate::types::MI_MAX_ARENAS - 1)
        );

        for cycle in 2..crate::types::MI_MAX_ARENAS {
            let start = mi_arena_start_idx(cycle * 3, cycle / 2 + 2, cycle * 5, index(cycle));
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

            let mut pending = PendingFreshPage::new(backing.as_mut_ptr(), 1, MemId::none());
            assert!(pending.install_heap_page_bit(arena_pages.as_mut_ptr(), 5));
            pending.set_separate_page_meta(PagePtr::new_unchecked(page_meta.as_mut_ptr()));
            assert!(Bitmap::from_raw(bitmap).is_set(5));

            drop(pending);
            assert!(Bitmap::from_raw(bitmap).all_clear(5, 1));
            assert_eq!((*page_meta.as_ptr()).block_size, 0);

            ptr::addr_of_mut!((*page_meta.as_mut_ptr()).block_size).write(256);
            let mut reused = PendingFreshPage::new(backing.as_mut_ptr(), 1, MemId::none());
            assert!(reused.install_heap_page_bit(arena_pages.as_mut_ptr(), 5));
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
            let mut backing = MaybeUninit::<u8>::uninit();

            for _ in 0..2 {
                let mut pending = PendingFreshPage::new(backing.as_mut_ptr(), 1, MemId::none());
                assert!(pending.install_heap_page_bit(arena_pages.as_mut_ptr(), 5));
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
        let mut backing = std::vec![0u8; 4 * MI_ARENA_SLICE_SIZE];
        let mut subproc = MaybeUninit::<crate::types::Subproc>::zeroed();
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
                crate::types::ReservedBytes::new(16 * MI_ARENA_SLICE_SIZE),
                crate::types::InitiallyCommitted(false),
                crate::types::InitiallyZero(true),
                crate::types::Pinned(true),
            ));

            let arena_ptr = ArenaPtr::new_unchecked(arena_raw);
            let range =
                crate::types::SliceRange::new(5, 4, arena_ptr.slice_count()).expect("valid range");
            let memid = MemId::arena(
                arena_ptr,
                range,
                crate::types::InitiallyCommitted(false),
                crate::types::InitiallyZero(true),
                crate::types::Pinned(true),
            );

            // Simulate a 2.5-slice partial commit (`2 * 64 KiB + 4096`) already charged to stats.
            let partial = 2 * MI_ARENA_SLICE_SIZE + 4096;
            (*subproc_raw).stats.committed.increase(partial);

            let mut pending =
                PendingFreshPage::new(backing.as_mut_ptr(), 4 * MI_ARENA_SLICE_SIZE, memid);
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
                (2 * MI_ARENA_SLICE_SIZE) as i64
            );
        }
    }
}
