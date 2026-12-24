//! Page map management.

use core::ops::{ControlFlow, RangeInclusive};
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

use crate::allocator::arena::{ARENA_SLICE_SHIFT, ARENA_SLICE_SIZE, slices_for_size};
use crate::allocator::config::{KIB, MAX_VA_BITS, PAGE_ALIGN};
use crate::allocator::heap::Subproc;
use crate::allocator::init::subproc_stats;
use crate::allocator::memid::MemId;
use crate::allocator::memid::{InitiallyCommitted, InitiallyZero, Pinned, ReservedBytes};
use crate::allocator::options::{self, error_message, warning_message};
use crate::allocator::os;
use crate::allocator::page::{LARGE_PAGE_SIZE, Page, PagePtr, PageRef};
use crate::allocator::ptr::OsMemPtr;
use crate::allocator::ptr::ptr_is_aligned;
use crate::allocator::scalar::{DiagnosticError, PageMapIndex, PageMapSubIndex, SliceCount};
use crate::internal::atomic::AllocMutex;
use crate::internal::bitmap::BFIELD_BITS;
use crate::internal::{DEBUG_MODE, SECURE_MODE, align_down, align_up, alloc_debug_assert};
use crate::pal::{self, Memory as _, Pal};

/// # Safety
///
/// `p` may be null or arbitrary. The page map must not be concurrently
/// destroyed while this lookup runs. It need not be initialized yet: until
/// then no chunk is committed and the lookup finds nothing.
#[inline(always)]
pub unsafe fn lookup_registered<P: Pal, T>(p: *const T) -> Option<PagePtr> {
    if p.is_null() {
        return None;
    }
    let location = PageMapLocation::from_ptr::<P, _>(p)?;
    let idx = location.index();
    let sub_idx = location.sub_index();
    // Acquire on `PAGE_MAP_COMMIT` synchronizes with `page_map::init`'s
    // Release store after `PAGE_MAP`, `PAGE_MAP_COUNT`, and `sub0` have
    // all been initialized and frozen for the lifetime of the page map.
    if !commit_status(idx).is_committed() {
        return None;
    }
    if idx.get() >= PAGE_MAP_COUNT.load(Ordering::Relaxed) {
        return None;
    }
    let base = PAGE_MAP.load(Ordering::Relaxed);
    let sub = unsafe { (*base.add(idx.get())).load(Ordering::Acquire) };
    if sub.is_null() {
        return None;
    }
    PagePtr::new(unsafe { (*sub.add(sub_idx.get())).load(Ordering::Acquire) })
}

/// # Safety
///
/// `p` may be null or arbitrary. The page map must be initialized and not
/// concurrently destroyed while this lookup runs.
pub unsafe fn is_in_heap_region<P: Pal, T>(p: *const T) -> bool {
    unsafe { lookup_registered::<P, _>(p) }.is_some()
}

pub use crate::allocator::config::{PAGE_MAP_MAX_COUNT, PAGE_MAP_SUB_COUNT, PAGE_MAP_SUB_SHIFT};

pub type SubmapSlot = AtomicPtr<Page>;
type Submap = *mut SubmapSlot;
pub type TopSlot = AtomicPtr<SubmapSlot>;

/// Typed page-map coordinates derived from an arbitrary address without
/// dereferencing it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct PageMapLocation {
    index: PageMapIndex,
    sub_index: PageMapSubIndex,
}

impl PageMapLocation {
    #[inline(always)]
    fn from_ptr<P: Pal, T>(ptr: *const T) -> Option<Self> {
        let addr = ptr.addr();
        if P::Memory::ADDRESS_BASE {
            let (base, span) = os::address_range::<P>();
            Self::from_based_addr(addr, base, span)
        } else {
            Self::from_offset(addr)
        }
    }

    /// The location of `addr` in a map that covers `span` bytes from `base`.
    /// Anything outside, the null pointer included, has none.
    #[inline(always)]
    fn from_based_addr(addr: usize, base: usize, span: usize) -> Option<Self> {
        let offset = addr.checked_sub(base)?;
        if offset >= span {
            return None;
        }
        Self::from_offset(offset)
    }

    /// The location `offset` bytes above the start of the map.
    #[inline(always)]
    fn from_offset(offset: usize) -> Option<Self> {
        let slice = offset >> ARENA_SLICE_SHIFT;
        let index = PageMapIndex::new(slice / PAGE_MAP_SUB_COUNT)?;
        let sub_index = PageMapSubIndex::new(slice % PAGE_MAP_SUB_COUNT)?;
        Some(Self { index, sub_index })
    }

    #[inline(always)]
    const fn index(self) -> PageMapIndex {
        self.index
    }

    #[inline(always)]
    const fn sub_index(self) -> PageMapSubIndex {
        self.sub_index
    }
}

/// # Safety
/// The page map must be initialized and remain live for the returned load.
#[inline]
unsafe fn submap_at(idx: PageMapIndex) -> Submap {
    unsafe { (*PAGE_MAP.load(Ordering::Acquire).add(idx.get())).load(Ordering::Acquire) }
}

/// # Safety
/// `p` must be null (the map finds no page for it, initialized or not; see
/// [`EMPTY_TOP`]) or a live pointer allocated by this allocator whose page-map entries
/// (`PAGE_MAP`, top-level submap slot, and submap entry) already happen-before
/// this lookup via allocation and program hand-off.
#[inline(always)]
unsafe fn lookup_unchecked<P: Pal, T>(p: *const T) -> Option<PagePtr> {
    unsafe {
        let location = PageMapLocation::from_ptr::<P, _>(p).unwrap_unchecked();
        // SAFETY: valid-pointer lookups are already ordered after
        // `page_map::init`, `ensure_submap_at`, and
        // `PageRef::register_in_page_map` via allocation + hand-off
        // (`free_resolves` / `userView` in the Lean model), and none of the
        // three slots is mutated again until after `p` is freed.
        // Arbitrary-pointer callers without hand-off must use
        // `lookup_registered` (`Acquire`).
        let base = PAGE_MAP.load(Ordering::Relaxed);
        let sub = (*base.add(location.index().get())).load(Ordering::Relaxed);
        PagePtr::new((*sub.add(location.sub_index().get())).load(Ordering::Relaxed))
    }
}

/// # Safety
/// `p` must be null or a pointer allocated by this allocator.
#[inline]
pub unsafe fn lookup<P: Pal, T>(p: *const T) -> Option<PagePtr> {
    unsafe {
        alloc_debug_assert!(p.is_null() || is_in_heap_region::<P, _>(p));
        if DEBUG_MODE || SECURE_MODE || P::Memory::FOREIGN_POINTERS {
            lookup_registered::<P, _>(p)
        } else {
            lookup_unchecked::<P, _>(p)
        }
    }
}

const PAGE_MAP_SUB_SIZE: usize = PAGE_MAP_SUB_COUNT * core::mem::size_of::<*mut Page>();
const PAGE_MAP_ENTRIES_PER_CBIT: usize = if PAGE_MAP_MAX_COUNT < BFIELD_BITS {
    1
} else {
    PAGE_MAP_MAX_COUNT / BFIELD_BITS
};
const PAGE_MAP_COMMIT_CHUNK_BYTES: usize =
    PAGE_MAP_ENTRIES_PER_CBIT * core::mem::size_of::<Submap>();

/// Non-owning witness for a published submap allocation. This type does not
/// extend the allocation lifetime or protect against allocator teardown.
#[repr(transparent)]
struct PublishedSubmap(NonNull<SubmapSlot>);

impl PublishedSubmap {
    /// # Safety
    ///
    /// If `submap` is non-null, it must address all `PAGE_MAP_SUB_COUNT`
    /// slots and remain allocated while the returned value is used. Concurrent
    /// page-map teardown must be excluded. A null pointer is accepted and
    /// returns `None` without being dereferenced.
    #[inline(always)]
    unsafe fn from_raw(submap: Submap) -> Option<Self> {
        NonNull::new(submap).map(Self)
    }

    #[inline(always)]
    fn slot_ptr(&self, index: PageMapSubIndex) -> NonNull<SubmapSlot> {
        // SAFETY: construction proves the full submap allocation is live and
        // the typed index is strictly below `PAGE_MAP_SUB_COUNT`.
        unsafe { NonNull::new_unchecked(self.0.as_ptr().add(index.get())) }
    }

    /// Points the entries `slots` at `page`, with release ordering: a reader
    /// that loads one of them with `Acquire` sees what was written before.
    ///
    /// Where release stores cost more than plain ones (aarch64's `stlr`), one
    /// release fence covers a run of relaxed stores, so a large page's run of
    /// up to hundreds of entries pays one barrier; a single entry keeps its
    /// release store, which costs less than a fence. Under total store order
    /// (`rimalloc_tso`) every store is a release store already.
    ///
    /// # Safety
    /// `slots` must lie below `PAGE_MAP_SUB_COUNT`.
    #[inline(always)]
    unsafe fn store_range_release(&self, slots: core::ops::Range<usize>, page: Option<PagePtr>) {
        let raw = page.map_or(ptr::null_mut(), PagePtr::as_ptr);
        // SAFETY (both loops): the caller keeps every slot below
        // `PAGE_MAP_SUB_COUNT`; submap slots are read concurrently without a
        // lock by `lookup_registered`.
        let slot =
            |s: usize| unsafe { &*self.slot_ptr(PageMapSubIndex::new_unchecked(s)).as_ptr() };
        if cfg!(rimalloc_tso) {
            for s in slots {
                slot(s).store(raw, Ordering::Release);
            }
        } else if slots.len() == 1 {
            slot(slots.start).store(raw, Ordering::Release);
        } else {
            core::sync::atomic::fence(Ordering::Release);
            for s in slots {
                slot(s).store(raw, Ordering::Relaxed);
            }
        }
    }
}

/// Snapshot of the commit bit covering one typed top-level page-map index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PageMapCommitStatus {
    bit_index: usize,
    committed: bool,
}

impl PageMapCommitStatus {
    #[inline(always)]
    fn from_index_and_word(idx: PageMapIndex, commit: usize) -> Self {
        let bit_index = idx.get() / PAGE_MAP_ENTRIES_PER_CBIT;
        alloc_debug_assert!(bit_index < BFIELD_BITS);
        Self {
            bit_index,
            committed: (commit & (1usize << bit_index)) != 0,
        }
    }

    #[inline(always)]
    fn is_committed(self) -> bool {
        self.committed
    }

    #[inline(always)]
    fn mask(self) -> usize {
        1usize << self.bit_index
    }

    #[inline(always)]
    fn byte_offset(self) -> usize {
        self.bit_index * PAGE_MAP_COMMIT_CHUNK_BYTES
    }
}

/// The page map before [`init`] and after [`destroy`]: one top-level entry,
/// whose submap is empty. Every pointer that entry covers, null among them,
/// finds no page, so `free(NULL)` needs no check of its own at any time.
static EMPTY_SUBMAP: [SubmapSlot; PAGE_MAP_SUB_COUNT] =
    [const { AtomicPtr::new(ptr::null_mut()) }; PAGE_MAP_SUB_COUNT];
static EMPTY_TOP: [TopSlot; 1] = [AtomicPtr::new(
    ptr::addr_of!(EMPTY_SUBMAP).cast::<SubmapSlot>().cast_mut(),
)];

#[inline(always)]
fn empty_top() -> *mut TopSlot {
    ptr::addr_of!(EMPTY_TOP).cast::<TopSlot>().cast_mut()
}

/// The top-level table: [`EMPTY_TOP`] until [`init`] maps the real one.
pub static PAGE_MAP: AtomicPtr<TopSlot> =
    AtomicPtr::new(ptr::addr_of!(EMPTY_TOP).cast::<TopSlot>().cast_mut());

struct PageMapMeta {
    memid: MemId,
}

// SAFETY: `PageMapMeta` stores the process-global page-map backing descriptor
// and is only accessed while holding `PAGE_MAP_META`.
unsafe impl Send for PageMapMeta {}

static PAGE_MAP_COUNT: AtomicUsize = AtomicUsize::new(0);
static PAGE_MAP_META: AllocMutex<PageMapMeta> = AllocMutex::new(PageMapMeta {
    memid: MemId::none(),
});
static PAGE_MAP_COMMIT: AtomicUsize = AtomicUsize::new(0);

#[inline]
fn report_commit_failure<P: Pal>() {
    warning_message::<P>(format_args!(
        "unable to commit the allocation page-map on-demand\n"
    ));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PageMapSliceSpan {
    index: PageMapIndex,
    sub_index: PageMapSubIndex,
    slices: SliceCount,
}

/// The slices the map registers for a page `byte_len` bytes long that starts
/// `first_slice_offset` bytes into its first slice: all of it, except that a
/// page bigger than a large page registers `LARGE_PAGE_SIZE - ARENA_SLICE_SIZE`
/// bytes (`registeredEnd` in `formal/Rimalloc/Spec/Arith.lean`, whose
/// `huge_prefix_covers` shows every pointer an allocation returns is covered).
pub(super) fn registered_slices(first_slice_offset: usize, byte_len: usize) -> Option<usize> {
    let page_size = if byte_len > LARGE_PAGE_SIZE {
        LARGE_PAGE_SIZE - ARENA_SLICE_SIZE
    } else {
        byte_len
    };
    Some(slices_for_size(first_slice_offset.checked_add(page_size)?))
}

/// The page-map entries that register `page`: from the slice its block area
/// starts in, the [`registered_slices`] that cover it. `None` when the page has
/// no block area or the span has no page-map coordinates.
fn slice_range<P: Pal>(page: PageRef<'_>) -> Option<PageMapSliceSpan> {
    let area = page.area()?;
    let page_start = area.start();
    let first_slice_offset = page_start.as_ptr().addr() % ARENA_SLICE_SIZE;
    let slices = SliceCount::from_usize(registered_slices(first_slice_offset, area.byte_len())?)?;
    let location = PageMapLocation::from_ptr::<P, _>(page_start.as_ptr())?;
    Some(PageMapSliceSpan {
        index: location.index(),
        sub_index: location.sub_index(),
        slices,
    })
}

#[inline]
fn commit_status(idx: PageMapIndex) -> PageMapCommitStatus {
    let commit = PAGE_MAP_COMMIT.load(Ordering::Acquire);
    PageMapCommitStatus::from_index_and_word(idx, commit)
}

/// # Safety
/// The process-global page map must be initialized and remain live. `idx` must
/// be below the active runtime page-map count. Concurrent unsafe destruction
/// must be excluded.
unsafe fn ensure_committed<P: Pal>(idx: PageMapIndex) -> bool {
    let commit = commit_status(idx);
    if !commit.is_committed() {
        let meta = PAGE_MAP_META.lock::<P>();
        let commit = commit_status(idx);
        if !commit.is_committed() {
            let base = PAGE_MAP.load(Ordering::Acquire);
            // SAFETY: the map is live and the chunk, below its count, is not
            // committed; the lock keeps other committers out.
            let reads_zero = meta.memid.initially_zero();
            let Some(mask) = (unsafe { commit_chunk::<P>(base, commit, reads_zero) }) else {
                drop(meta);
                report_commit_failure::<P>();
                return false;
            };
            PAGE_MAP_COMMIT.fetch_or(mask, Ordering::AcqRel);
        }
    }
    true
}

/// Commits the chunk of the top level that `chunk` names, together with the
/// chunks that share its OS page, and makes it read as null entries. Returns
/// the commit bits to publish, or `None` when the platform refused.
///
/// # Safety
/// `base` must be the reserved top level, the chunk must be uncommitted and
/// lie in it, and nothing may read the chunk before its bits are published.
/// `reads_zero` must be what the platform said of the reserved range
/// ([`pal::OsAlloc::is_zero`]).
unsafe fn commit_chunk<P: Pal>(
    base: *mut TopSlot,
    chunk: PageMapCommitStatus,
    reads_zero: bool,
) -> Option<usize> {
    // Both are powers of two. An OS page larger than a chunk is committed once:
    // `Memory::commit` need not preserve what a page already holds.
    let chunks = (os::page_size() / PAGE_MAP_COMMIT_CHUNK_BYTES).max(1);
    let first = PageMapCommitStatus {
        bit_index: align_down(chunk.bit_index, chunks),
        ..chunk
    };
    let size = chunks * PAGE_MAP_COMMIT_CHUNK_BYTES;
    // SAFETY: the top level is a whole number of OS pages, so the range is in it.
    unsafe {
        let start = base.cast::<u8>().add(first.byte_offset());
        let zeroed = os::commit::<P>(start, size).ok()?;
        if !(reads_zero || zeroed.0) {
            pal::memset_fast::<P>(start, 0, size);
        }
    }
    Some((usize::MAX >> (BFIELD_BITS - chunks)) * first.mask())
}

/// The number of address bits the page map covers.
fn address_bits<P: Pal>() -> usize {
    let vbits = if P::Memory::ADDRESS_BASE {
        // A platform with an address base fixes the mapped span itself.
        let (_, span) = os::address_range::<P>();
        (usize::BITS - span.saturating_sub(1).leading_zeros()) as usize
    } else {
        options::max_va_bits(MAX_VA_BITS).unwrap_or_else(os::virtual_address_bits)
    };
    vbits.clamp(PAGE_MAP_SUB_SHIFT + ARENA_SLICE_SHIFT, MAX_VA_BITS)
}

/// The number of top-level entries for `vbits` address bits.
const fn top_level_count(vbits: usize) -> usize {
    1usize << (vbits - PAGE_MAP_SUB_SHIFT - ARENA_SLICE_SHIFT)
}

/// The size of the page map's top level for `vbits` address bits.
fn top_level_size(vbits: usize) -> usize {
    align_up(
        top_level_count(vbits) * core::mem::size_of::<Submap>(),
        os::page_size(),
    )
}

/// An upper bound on the memory the page map requests from the platform to
/// cover a range of `len` bytes: the map itself while it does not exist, and
/// a submap for each top-level entry the range can touch.
pub fn reserve_bound<P: Pal>(len: usize) -> usize {
    let os_page_size = os::page_size();
    // Each request is rounded as the platform layer rounds it, and may start
    // on the next page boundary.
    let request = |size: usize| align_up(os::round_up_alloc_size(size), os_page_size);
    let top = if PAGE_MAP.load(Ordering::Acquire) == empty_top() {
        request(top_level_size(address_bits::<P>()) + PAGE_MAP_SUB_SIZE)
    } else {
        0
    };
    // A range that is not aligned to an entry's span touches one entry more.
    let entries = (len.saturating_sub(1) >> (PAGE_MAP_SUB_SHIFT + ARENA_SLICE_SHIFT)) + 2;
    os_page_size
        .saturating_add(top)
        .saturating_add(entries.saturating_mul(request(PAGE_MAP_SUB_SIZE)))
}

/// # Safety
///
/// Must be called during allocator initialization before concurrent page-map
/// use starts.
#[inline(never)]
pub unsafe fn init<P: Pal>() -> bool {
    // Serialize one-time initialization (including lazy retries after a
    // transient init failure) so writers never race on `PAGE_MAP_COUNT`,
    // `PAGE_MAP`, or `PAGE_MAP_COMMIT`.
    let mut meta = PAGE_MAP_META.lock::<P>();
    if PAGE_MAP_COMMIT.load(Ordering::Acquire) != 0 {
        return true;
    }

    let vbits = address_bits::<P>();
    let count = top_level_count(vbits);
    alloc_debug_assert!(count <= PAGE_MAP_MAX_COUNT);

    let page_map_size = top_level_size(vbits);
    let submap_size = PAGE_MAP_SUB_SIZE;
    let reserve_size = page_map_size + submap_size;
    let commit = page_map_size <= 64 * KIB || options::page_map_commit() || os::has_overcommit();

    let Some(alloc) = (unsafe {
        os::alloc_aligned::<P>(
            reserve_size,
            1,
            commit,
            true,
            crate::allocator::scalar::NumaNode::Any,
        )
    }) else {
        drop(meta);
        error_message::<P>(
            DiagnosticError::OutOfMemory,
            format_args!(
                "unable to reserve virtual memory for the page map ({} KiB)\n",
                page_map_size / KIB
            ),
        );
        return false;
    };
    let base = alloc.ptr.as_ptr().cast::<TopSlot>();
    let memid = alloc.memid;

    // Prepare the entire top-level entry 0 and `sub0` before publishing
    // `PAGE_MAP` and `PAGE_MAP_COMMIT`, so concurrent lock-free
    // lookups cannot observe unzeroed memory or race with initialization.
    if memid.initially_committed() && !memid.initially_zero() {
        unsafe {
            pal::memset_fast::<P>(base.cast::<u8>(), 0, page_map_size);
        }
    }

    let sub0 = unsafe { base.cast::<u8>().add(page_map_size) }.cast::<SubmapSlot>();
    if !memid.initially_committed()
        && unsafe { os::commit::<P>(sub0.cast::<u8>(), submap_size) }.is_err()
    {
        unsafe { os::free_with_commit::<P>(base.cast::<u8>(), reserve_size, false, memid, None) };
        drop(meta);
        report_commit_failure::<P>();
        return false;
    }
    if !memid.initially_zero() {
        unsafe { pal::memset_fast::<P>(sub0.cast::<u8>(), 0, submap_size) };
    }

    let initial_commit_mask = if memid.initially_committed() {
        usize::MAX
    } else {
        let first = PageMapCommitStatus {
            bit_index: 0,
            committed: false,
        };
        // SAFETY: the reserved map is not published yet.
        let Some(mask) = (unsafe { commit_chunk::<P>(base, first, memid.initially_zero()) }) else {
            subproc_stats().committed.decrease(submap_size);
            unsafe {
                os::free_with_commit::<P>(base.cast::<u8>(), reserve_size, false, memid, None);
            }
            drop(meta);
            report_commit_failure::<P>();
            return false;
        };
        mask
    };

    unsafe {
        (*base).store(sub0, Ordering::Relaxed);
    }
    meta.memid = memid;
    PAGE_MAP_COUNT.store(count, Ordering::Release);
    PAGE_MAP.store(base, Ordering::Release);
    PAGE_MAP_COMMIT.store(initial_commit_mask, Ordering::Release);
    drop(meta);

    alloc_debug_assert!(unsafe { lookup::<P, _>(ptr::null::<u8>()) }.is_none());
    true
}

/// The top-level entries that cover the nonempty `start..start + len`, or
/// `None` if the page map, created yet or not, does not reach all of it.
fn covering_entries<P: Pal>(start: *const u8, len: usize) -> Option<RangeInclusive<usize>> {
    let first = PageMapLocation::from_ptr::<P, _>(start)?.index().get();
    let last = PageMapLocation::from_ptr::<P, _>(start.wrapping_byte_add(len - 1))?
        .index()
        .get();
    let count = if PAGE_MAP_COMMIT.load(Ordering::Acquire) != 0 {
        PAGE_MAP_COUNT.load(Ordering::Acquire)
    } else {
        top_level_count(address_bits::<P>())
    };
    (first <= last && last < count).then_some(first..=last)
}

/// Whether `start..start + len` fits within the page map's addressable slots
/// (without allocating or initializing the page map).
pub(crate) fn can_cover_range<P: Pal>(start: *const u8, len: usize) -> bool {
    len == 0 || covering_entries::<P>(start, len).is_some()
}

/// Publishes every submap covering `start..start + len`, so that registering a
/// page in that range never has to allocate one, creating the page map first
/// if it does not exist. Returns false if the range is outside the page map
/// or the memory cannot be allocated.
///
/// # Safety
///
/// The process must be initialized, the page map not concurrently destroyed,
/// and no other thread creating it.
pub unsafe fn ensure_range<P: Pal>(start: *const u8, len: usize) -> bool {
    if len == 0 {
        return true;
    }
    let Some(entries) = covering_entries::<P>(start, len) else {
        return false;
    };
    if PAGE_MAP_COMMIT.load(Ordering::Acquire) == 0 && !unsafe { init::<P>() } {
        return false;
    }
    // The map is sized by an option, which may have changed since `entries`.
    if *entries.end() >= PAGE_MAP_COUNT.load(Ordering::Acquire) {
        return false;
    }
    for idx in entries {
        let Some(idx) = PageMapIndex::new(idx) else {
            return false;
        };
        if unsafe { ensure_submap_at::<P>(idx) }.is_none() {
            return false;
        }
    }
    true
}

/// # Safety
///
/// `subproc` must point to the live sub-process owning the page-map memory.
/// No concurrent page-map users may remain.
#[inline(never)]
pub unsafe fn destroy<P: Pal>(subproc: &Subproc) {
    let base = PAGE_MAP.load(Ordering::Acquire);
    if base == empty_top() {
        return;
    }

    let mut meta = PAGE_MAP_META.lock::<P>();
    let count = PAGE_MAP_COUNT.load(Ordering::Acquire);
    for idx in 1..count {
        let Some(map_idx) = PageMapIndex::new(idx) else {
            alloc_debug_assert!(false);
            continue;
        };
        if commit_status(map_idx).is_committed() {
            let sub = unsafe { submap_at(map_idx) };
            if !sub.is_null() {
                let memid = MemId::os(
                    OsMemPtr::new(sub.cast::<u8>()),
                    ReservedBytes::new(PAGE_MAP_SUB_SIZE),
                    InitiallyCommitted(true),
                    InitiallyZero(false),
                    Pinned(false),
                );
                unsafe {
                    os::free_with_commit::<P>(
                        sub.cast::<u8>(),
                        PAGE_MAP_SUB_SIZE,
                        true,
                        memid,
                        Some(subproc),
                    );
                    (*base.add(idx)).store(ptr::null_mut(), Ordering::Relaxed);
                }
            }
        }
    }
    let memid = meta.memid;
    let size = match memid {
        MemId::Os { size, .. } => size.get(),
        MemId::External { size, .. } => size.get(),
        _ => {
            alloc_debug_assert!(false);
            0
        }
    };
    let commit_mask = PAGE_MAP_COMMIT.swap(0, Ordering::AcqRel);
    PAGE_MAP.store(empty_top(), Ordering::Release);
    PAGE_MAP_COUNT.store(0, Ordering::Release);
    meta.memid = MemId::none();
    drop(meta);
    if memid.initially_committed() {
        unsafe {
            os::free_with_commit::<P>(base.cast::<u8>(), size, true, memid, Some(subproc));
        }
    } else {
        let top_committed = (commit_mask.count_ones() as usize)
            .saturating_mul(PAGE_MAP_COMMIT_CHUNK_BYTES)
            .min(size.saturating_sub(PAGE_MAP_SUB_SIZE));
        unsafe {
            subproc
                .stats()
                .committed
                .decrease(PAGE_MAP_SUB_SIZE + top_committed);
            os::free_with_commit::<P>(base.cast::<u8>(), size, false, memid, Some(subproc));
        }
    }
}

/// # Safety
///
/// The process-global page map and growth lock must be initialized and remain
/// live. Concurrent unsafe page-map destruction must be excluded, and the
/// returned witness must not outlive its backing page-map allocation.
unsafe fn ensure_submap_at<P: Pal>(idx: PageMapIndex) -> Option<PublishedSubmap> {
    if !unsafe { ensure_committed::<P>(idx) } {
        return None;
    }
    if let Some(submap) = unsafe { PublishedSubmap::from_raw(submap_at(idx)) } {
        return Some(submap);
    }
    let guard = PAGE_MAP_META.lock::<P>();
    let base = PAGE_MAP.load(Ordering::Acquire);
    let slot = unsafe { &*base.add(idx.get()) };
    if let Some(existing) = unsafe { PublishedSubmap::from_raw(slot.load(Ordering::Acquire)) } {
        return Some(existing);
    }
    let Some(alloc) =
        (unsafe { os::zalloc::<P>(PAGE_MAP_SUB_SIZE, crate::allocator::scalar::NumaNode::Any) })
    else {
        drop(guard);
        warning_message::<P>(format_args!(
            "internal error: unable to extend the page map\n"
        ));
        return None;
    };
    let new_sub = alloc.ptr.cast::<SubmapSlot>();
    // SAFETY: `PAGE_MAP_META` serializes every write to top-level slots, and
    // the checked load above observed null; Release publishes the zeroed submap
    // to lock-free readers.
    slot.store(new_sub.as_ptr(), Ordering::Release);
    Some(PublishedSubmap(new_sub))
}

impl PageMapSliceSpan {
    /// Calls `visit` with each top-level index of the span and the run of
    /// submap slots it covers there, stopping early when `visit` breaks or when
    /// the span runs past the active page map.
    fn for_each_segment(
        self,
        mut visit: impl FnMut(PageMapIndex, core::ops::Range<usize>) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let mut idx = self.index;
        let mut start = self.sub_index.get();
        let mut slice_count = self.slices.get() as usize;
        let count = PAGE_MAP_COUNT.load(Ordering::Acquire);
        while slice_count > 0 {
            if idx.get() >= count {
                return ControlFlow::Break(());
            }
            let len = slice_count.min(PAGE_MAP_SUB_COUNT - start);
            visit(idx, start..start + len)?;
            slice_count -= len;
            if slice_count > 0 {
                let Some(next_idx) = PageMapIndex::new(idx.get() + 1) else {
                    return ControlFlow::Break(());
                };
                idx = next_idx;
                start = 0;
            }
        }
        ControlFlow::Continue(())
    }
}

/// Points every entry of `span` at `page`, committing and allocating page-map
/// memory as needed. Returns `false` if that memory could not be obtained,
/// possibly after publishing a prefix of the span.
///
/// # Safety
/// The page map must be initialized, and teardown must be excluded.
unsafe fn publish_range<P: Pal>(page: PagePtr, span: PageMapSliceSpan) -> bool {
    span.for_each_segment(|idx, slots| {
        // SAFETY: typed top-level index bounds submap commit/allocation before
        // publishing entries, with lifecycle teardown excluded by the caller.
        let Some(sub) = (unsafe { ensure_submap_at::<P>(idx) }) else {
            return ControlFlow::Break(());
        };
        // SAFETY: a segment never extends past `PAGE_MAP_SUB_COUNT`.
        unsafe { sub.store_range_release(slots, Some(page)) };
        ControlFlow::Continue(())
    })
    .is_continue()
}

/// Clears every entry of `span`. Entries under a top-level chunk that was
/// never committed, or a submap that was never allocated, were never
/// published, so they are skipped: clearing never allocates and cannot fail.
///
/// # Safety
/// The page map must be initialized, and teardown must be excluded.
unsafe fn clear_range(span: PageMapSliceSpan) {
    let _ = span.for_each_segment(|idx, slots| {
        if commit_status(idx).is_committed()
            // SAFETY: the committed top-level slot holds null or a live submap.
            && let Some(sub) = unsafe { PublishedSubmap::from_raw(submap_at(idx)) }
        {
            // SAFETY: a segment never extends past `PAGE_MAP_SUB_COUNT`.
            unsafe { sub.store_range_release(slots, None) };
        }
        ControlFlow::Continue(())
    });
}

impl PageRef<'_> {
    /// # Safety
    ///
    /// The page-map lifecycle must remain valid through registration, and the
    /// page must not already be registered. Once this returns `true` other
    /// threads reach the page through the map, so it must be fully initialized
    /// and stay live until it is unregistered.
    #[inline(never)]
    pub(crate) unsafe fn register_in_page_map<P: Pal>(self) -> bool {
        alloc_debug_assert!(ptr_is_aligned(self.slice_start(), PAGE_ALIGN));
        if PAGE_MAP_COMMIT.load(Ordering::Acquire) == 0 && !unsafe { init::<P>() } {
            return false;
        }
        alloc_debug_assert!(PAGE_MAP.load(Ordering::Acquire) != empty_top());
        let Some(span) = slice_range::<P>(self).filter(|span| {
            let last_slice = span.sub_index.get() + (span.slices.get() as usize - 1);
            let last_idx = span.index.get() + (last_slice / PAGE_MAP_SUB_COUNT);
            last_idx < PAGE_MAP_COUNT.load(Ordering::Acquire)
        }) else {
            warning_message::<P>(format_args!(
                "OS returned mapping ({:p}) outside configured page-map virtual address range\n",
                self.slice_start(),
            ));
            return false;
        };
        if !unsafe { publish_range::<P>(self.ptr(), span) } {
            unsafe { clear_range(span) };
            return false;
        }
        true
    }

    /// # Safety
    ///
    /// `self` must be a previously registered live page that is not
    /// unregistered again.
    #[inline(never)]
    pub(crate) unsafe fn unregister_from_page_map<P: Pal>(self) {
        let base = PAGE_MAP.load(Ordering::Acquire);
        alloc_debug_assert!(base != empty_top());
        alloc_debug_assert!(ptr_is_aligned(self.slice_start(), PAGE_ALIGN));
        if base == empty_top() {
            return;
        }
        let Some(span) = slice_range::<P>(self) else {
            alloc_debug_assert!(false);
            return;
        };
        unsafe { clear_range(span) };
    }
}

/// A count that grows by exactly the bytes the page map commits as it covers
/// new address ranges: chunks of the top-level table and new submaps. That
/// memory is kept for the process lifetime, so a test comparing committed
/// bytes before and after an allocation subtracts this growth.
pub fn committed_bytes() -> usize {
    let mut bytes =
        PAGE_MAP_COMMIT.load(Ordering::Acquire).count_ones() as usize * PAGE_MAP_COMMIT_CHUNK_BYTES;
    for index in 0..PAGE_MAP_COUNT.load(Ordering::Acquire) {
        let Some(idx) = PageMapIndex::new(index) else {
            break;
        };
        // SAFETY: a committed top-level entry below the runtime count is
        // readable; the process-lifetime page map is never torn down here.
        if commit_status(idx).is_committed() && !unsafe { submap_at(idx) }.is_null() {
            bytes += PAGE_MAP_SUB_SIZE;
        }
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::allocator::scalar::PageMapIndex;
    use crate::test_pal::TestPal as P;
    use core::mem::size_of;

    // `free(NULL)` has no null test: the map must find no page for null when it
    // is the empty stub (before `init`, after `destroy`) and when it is real.
    #[test]
    fn null_finds_no_page_in_the_empty_map_or_the_real_one() {
        if <P as Pal>::Memory::ADDRESS_BASE {
            return; // No location for null at all; `free` tests it there.
        }
        let location =
            PageMapLocation::from_ptr::<P, _>(ptr::null::<u8>()).expect("null has a location");
        assert_eq!(location.index().get(), 0);
        // SAFETY: the stub's only entry points at the static empty submap,
        // which has an entry for every sub-index.
        let page = unsafe {
            let sub = (*empty_top()).load(Ordering::Relaxed);
            (*sub.add(location.sub_index().get())).load(Ordering::Relaxed)
        };
        assert!(page.is_null());
        // SAFETY: null may be looked up at any time.
        assert!(unsafe { lookup_unchecked::<P, _>(ptr::null::<u8>()) }.is_none());
    }

    #[test]
    fn commit_status_maps_chunk_edges_and_commit_words() {
        let status = PageMapCommitStatus::from_index_and_word(
            PageMapIndex::new(0).expect("zero is a valid top-level index"),
            0,
        );
        assert!(!status.is_committed());
        assert_eq!(status.mask(), 1);
        assert_eq!(status.byte_offset(), 0);

        let last_in_first_chunk = (PAGE_MAP_ENTRIES_PER_CBIT - 1).min(PAGE_MAP_MAX_COUNT - 1);
        let status = PageMapCommitStatus::from_index_and_word(
            PageMapIndex::new(last_in_first_chunk)
                .expect("last index in the first commit chunk is valid"),
            1,
        );
        assert!(status.is_committed());
        assert_eq!(status.mask(), 1);

        if PAGE_MAP_MAX_COUNT > PAGE_MAP_ENTRIES_PER_CBIT {
            let rollover = PageMapCommitStatus::from_index_and_word(
                PageMapIndex::new(PAGE_MAP_ENTRIES_PER_CBIT)
                    .expect("first index in the second commit chunk is valid"),
                1,
            );
            assert!(!rollover.is_committed());
            assert_eq!(rollover.mask(), 2);
            assert_eq!(
                rollover.byte_offset(),
                PAGE_MAP_ENTRIES_PER_CBIT * size_of::<Submap>()
            );
            let committed = PageMapCommitStatus::from_index_and_word(
                PageMapIndex::new(PAGE_MAP_ENTRIES_PER_CBIT)
                    .expect("first index in the second commit chunk is valid"),
                2,
            );
            assert!(committed.is_committed());
        }

        let last_index = PAGE_MAP_MAX_COUNT - 1;
        let final_clear = PageMapCommitStatus::from_index_and_word(
            PageMapIndex::new(last_index).expect("final top-level index is valid"),
            0,
        );
        assert!(!final_clear.is_committed());
        let final_status = PageMapCommitStatus::from_index_and_word(
            PageMapIndex::new(last_index).expect("final top-level index is valid"),
            usize::MAX,
        );
        assert!(final_status.is_committed());
        assert_eq!(
            final_status.mask(),
            1usize << (last_index / PAGE_MAP_ENTRIES_PER_CBIT)
        );
    }

    #[test]
    fn published_submap_rejects_null() {
        // SAFETY: null is explicitly accepted for rejection without being
        // dereferenced or wrapped as a published submap.
        assert!(unsafe { PublishedSubmap::from_raw(ptr::null_mut()) }.is_none());
    }

    #[test]
    fn published_submap_preserves_pointer_layout_and_option_niche() {
        assert_eq!(size_of::<PublishedSubmap>(), size_of::<Submap>());
        assert_eq!(size_of::<Option<PublishedSubmap>>(), size_of::<Submap>());
    }

    #[test]
    fn published_submap_addresses_first_and_last_typed_slots() {
        let slots: std::boxed::Box<[SubmapSlot]> = (0..PAGE_MAP_SUB_COUNT)
            .map(|_| AtomicPtr::new(ptr::null_mut()))
            .collect();
        let base = slots.as_ptr().cast_mut();
        // SAFETY: the boxed slice provides every submap slot and remains live
        // until after all derived slot pointers are checked.
        let submap = unsafe { PublishedSubmap::from_raw(base) }
            .expect("boxed full-size submap must classify as published");
        let first = PageMapSubIndex::new(0).expect("zero is a valid submap index");
        let last = PageMapSubIndex::new(PAGE_MAP_SUB_COUNT - 1)
            .expect("last in-range submap index must be valid");

        assert_eq!(submap.slot_ptr(first).as_ptr(), base);
        // SAFETY: the boxed slice contains exactly `PAGE_MAP_SUB_COUNT`
        // elements, so its last element is in bounds.
        assert_eq!(submap.slot_ptr(last).as_ptr(), unsafe {
            base.add(PAGE_MAP_SUB_COUNT - 1)
        });
    }

    #[test]
    fn prop_checked_and_safe_ptr_page_handle_uninitialized_null_page_map() {
        use rand::rngs::StdRng;
        use rand::{Rng, SeedableRng};

        // Run only when this test binary has not yet initialized `PAGE_MAP`
        // (such as under Miri, or standalone test runs). Even when initialized,
        // arbitrary non-heap pointers must return null without faulting.
        let mut rng = StdRng::seed_from_u64(0x9A6E_0001);
        let stack_word = 0usize;
        let samples = [
            ptr::null::<u8>(),
            ptr::from_ref(&stack_word).cast::<u8>(),
            ptr::dangling::<u8>(),
            ptr::without_provenance::<u8>(usize::MAX),
            ptr::without_provenance::<u8>(1usize << 47),
            ptr::without_provenance::<u8>(0x0001_6b00_0000),
        ];
        for p in samples {
            // SAFETY: `lookup_registered` must safely reject null,
            // uninitialized, uncommitted, or out-of-range pointers.
            unsafe {
                assert!(lookup_registered::<P, _>(p).is_none());
            }
        }
        for _ in 0..64 {
            let raw = rng.r#gen::<usize>();
            let p = ptr::without_provenance::<u8>(raw);
            // SAFETY: arbitrary address lookup must not dereference null or OOB.
            let _ = unsafe { lookup_registered::<P, _>(p) };
        }
    }

    /// Regression property: `slice_range` must cover `[page_start, page_start + page_size)`
    /// exactly — never registering a slice past an `os_align` page (`block_start == 64 KiB`), and
    /// never missing the trailing slice of a colocated OS singleton page (`0 < block_start < 64 KiB`).
    #[test]
    fn prop_page_map_get_idx_covers_exact_block_area_without_overrun() {
        use core::mem::MaybeUninit;
        use rand::rngs::StdRng;
        use rand::{Rng, SeedableRng};

        let iters = if cfg!(miri) { 32 } else { 512 };
        let mut rng = StdRng::seed_from_u64(0x9A6E_0002);
        // Synthetic slice-aligned base address inside the 48-bit user-space domain.
        let base_slice_idx = 0x10_0000usize;
        let base_addr = base_slice_idx * ARENA_SLICE_SIZE;

        for iter in 0..iters {
            let (block_start, block_size, reserved) = match iter % 4 {
                // Case 0: `os_align` page (`alignment > 64 KiB`) — block starts at slice 1.
                0 => {
                    let slices = rng.gen_range(1..=32usize);
                    (ARENA_SLICE_SIZE, slices * ARENA_SLICE_SIZE, 1u16)
                }
                // Case 1: colocated OS singleton page — block starts mid-slice 0 (4/16/32 KiB).
                1 => {
                    let off = [4096usize, 16384, 32768][rng.gen_range(0..3)];
                    let bsize = rng.gen_range(1..=32usize) * ARENA_SLICE_SIZE;
                    (off, bsize, 1u16)
                }
                // Case 2: normal arena page (`block_start` small or 0, multiple blocks).
                2 => {
                    let bsize = [16usize, 64, 256, 1024, 4096, 16384][rng.gen_range(0..6)];
                    let page_bytes = [ARENA_SLICE_SIZE, 8 * ARENA_SLICE_SIZE, LARGE_PAGE_SIZE]
                        [rng.gen_range(0..3)];
                    let off = if bsize <= 512 { bsize } else { 0 };
                    let reserved = ((page_bytes - off) / bsize).min(u16::MAX as usize) as u16;
                    (off, bsize, reserved.max(1))
                }
                // Case 3: huge page (`page_size > LARGE_PAGE_SIZE`).
                _ => {
                    let off = [0usize, 4096, 16384, ARENA_SLICE_SIZE][rng.gen_range(0..4)];
                    let extra_slices = rng.gen_range(1..=32usize);
                    (off, LARGE_PAGE_SIZE + extra_slices * ARENA_SLICE_SIZE, 1u16)
                }
            };

            let slice_offset = rng.gen_range(0..64usize);
            let slice_start_addr = base_addr + slice_offset * ARENA_SLICE_SIZE;
            let page_start_addr = slice_start_addr + block_start;
            let total_area = block_size * (reserved as usize);

            let mut page = MaybeUninit::<Page>::zeroed();
            let raw = page.as_mut_ptr();
            // SAFETY: synthetic page metadata stays live on the stack; `slice_range`
            // reads only `start`, `block_size`, and `reserved` without dereferencing `start`.
            let span = unsafe {
                let page = PagePtr::new_unchecked(raw);
                page.set_start_raw(ptr::without_provenance_mut::<u8>(page_start_addr));
                page.set_block_size_raw(block_size);
                page.set_reserved(crate::allocator::scalar::ReservedBlockCount::new(reserved));
                slice_range::<P>(page.as_live()).expect("valid page map coords")
            };

            let registered_first_slice =
                (span.index.get() << PAGE_MAP_SUB_SHIFT) + span.sub_index.get();
            let registered_end_slice = registered_first_slice + (span.slices.get() as usize);

            let expected_first_slice = page_start_addr / ARENA_SLICE_SIZE;
            let clamped_len = if total_area > LARGE_PAGE_SIZE {
                LARGE_PAGE_SIZE - ARENA_SLICE_SIZE
            } else {
                total_area
            };
            let expected_last_slice = (page_start_addr + clamped_len - 1) / ARENA_SLICE_SIZE;

            assert_eq!(registered_first_slice, expected_first_slice);
            assert_eq!(
                registered_end_slice,
                expected_last_slice + 1,
                "iter={iter} block_start={block_start} block_size={block_size} reserved={reserved}"
            );
            // Must never overrun past the actual block area's last slice.
            let actual_last_slice = (page_start_addr + total_area - 1) / ARENA_SLICE_SIZE;
            assert!(registered_end_slice <= actual_last_slice + 1);
        }
    }

    #[test]
    fn page_map_location_maps_null_and_slice_edges() {
        let slice_size = 1usize << ARENA_SLICE_SHIFT;
        let zero = PageMapLocation::from_ptr::<P, _>(core::ptr::null::<u8>())
            .expect("null slot is representable");
        assert_eq!(zero.index().get(), 0);
        assert_eq!(zero.sub_index().get(), 0);

        let before_edge =
            PageMapLocation::from_ptr::<P, _>(core::ptr::without_provenance::<u8>(slice_size - 1))
                .expect("last byte of zero slice is representable");
        assert_eq!(before_edge.index().get(), 0);
        assert_eq!(before_edge.sub_index().get(), 0);

        let at_edge =
            PageMapLocation::from_ptr::<P, _>(core::ptr::without_provenance::<u8>(slice_size))
                .expect("first byte of next slice is representable");
        {
            assert_eq!(at_edge.index().get(), 0);
            assert_eq!(at_edge.sub_index().get(), 1);
        }
    }

    #[test]
    fn page_map_location_handles_submap_rollover_and_domain_end() {
        let slice_shift = ARENA_SLICE_SHIFT;
        let last_sub_slice = PAGE_MAP_SUB_COUNT - 1;
        let before_rollover = PageMapLocation::from_ptr::<P, _>(
            core::ptr::without_provenance::<u8>(last_sub_slice << slice_shift),
        )
        .expect("last submap slot is representable");
        assert_eq!(before_rollover.index().get(), 0);
        assert_eq!(before_rollover.sub_index().get(), last_sub_slice);

        let rollover = PageMapLocation::from_ptr::<P, _>(core::ptr::without_provenance::<u8>(
            PAGE_MAP_SUB_COUNT << slice_shift,
        ))
        .expect("first slot in the next submap is representable");
        assert_eq!(rollover.index().get(), 1);
        assert_eq!(rollover.sub_index().get(), 0);

        let total_slices = PAGE_MAP_MAX_COUNT * PAGE_MAP_SUB_COUNT;
        let max_valid = PageMapLocation::from_ptr::<P, _>(core::ptr::without_provenance::<u8>(
            (total_slices - 1) << slice_shift,
        ))
        .expect("final page-map slot is representable");
        assert_eq!(max_valid.index().get(), PAGE_MAP_MAX_COUNT - 1);
        assert_eq!(max_valid.sub_index().get(), PAGE_MAP_SUB_COUNT - 1);
        assert!(
            PageMapLocation::from_ptr::<P, _>(core::ptr::without_provenance::<u8>(
                total_slices << slice_shift
            ))
            .is_none()
        );
        assert!(
            PageMapLocation::from_ptr::<P, _>(core::ptr::without_provenance::<u8>(usize::MAX))
                .is_none()
        );
    }

    /// A map based in the higher half covers exactly its span: canonical kernel
    /// addresses index from zero, and the null pointer, user addresses and
    /// everything past the span have no location.
    #[test]
    fn page_map_location_rebases_higher_half_addresses() {
        const BASE: usize = 0xffff_8000_0000_0000;
        const SPAN: usize = 1 << 30;
        let slice = 1usize << ARENA_SLICE_SHIFT;
        let sub_count = PAGE_MAP_SUB_COUNT;
        let at = |addr: usize| {
            PageMapLocation::from_based_addr(addr, BASE, SPAN)
                .map(|location| (location.index().get(), location.sub_index().get()))
        };

        assert_eq!(at(BASE), Some((0, 0)));
        assert_eq!(at(BASE + slice - 1), Some((0, 0)));
        assert_eq!(at(BASE + slice), Some((0, 1)));
        assert_eq!(at(BASE + sub_count * slice), Some((1, 0)));
        assert_eq!(at(BASE + SPAN - 1), Some((1, sub_count - 1)));

        assert_eq!(at(BASE + SPAN), None);
        assert_eq!(at(usize::MAX), None);
        assert_eq!(at(BASE - 1), None);
        assert_eq!(at(0x7fff_ffff_f000), None);
        assert_eq!(at(0), None);

        // Even when `base + span` would overflow `usize` (e.g. a -2 GiB base
        // with default 47-bit span), addresses below `base` including NULL must
        // never wrap around into valid page-map slots.
        assert_eq!(
            PageMapLocation::from_based_addr(0, 0xffff_ffff_8000_0000, 1 << 47),
            None
        );
        assert_eq!(
            PageMapLocation::from_based_addr(0x1000, 0xffff_ffff_8000_0000, 1 << 47),
            None
        );
    }

    /// A base in the lower half, as for firmware that manages physical memory
    /// above its own image.
    #[test]
    fn page_map_location_rebases_lower_half_addresses() {
        const BASE: usize = 0x4000_0000;
        const SPAN: usize = 1 << 29;
        let at = |addr: usize| {
            PageMapLocation::from_based_addr(addr, BASE, SPAN)
                .map(|location| (location.index().get(), location.sub_index().get()))
        };

        assert_eq!(at(BASE), Some((0, 0)));
        assert_eq!(at(BASE + SPAN - 1), Some((0, PAGE_MAP_SUB_COUNT - 1)));
        assert_eq!(at(BASE + SPAN), None);
        assert_eq!(at(BASE - 1), None);
        assert_eq!(at(0), None);
    }

    /// Regression (2.3): when `Memory::ADDRESS_BASE` is true and `address_span`
    /// is much smaller than `1 << virtual_address_bits` (for example,
    /// `MemConfig::DEFAULT.with_address_range(base, 4 << 20)`), `address_bits`
    /// must size the top-level page map to `address_span` rather than demanding
    /// a multi-MiB 47/48-bit top-level table that exceeds the donated region.
    #[cfg(all(unix, not(miri)))]
    #[test]
    fn address_base_page_map_sizes_to_address_span_not_max_va_bits() {
        use crate::allocator::init::tests::is_child_running;
        use crate::pal::{
            CommitOutcome, DecommitOutcome, MemConfig, Memory, MemorySource, OsAlloc,
            OsAllocRequest, OsError, PageAccess, Pal,
        };
        use crate::test_pal::{StdServices, TestCtx, TestThreads};

        const TEST: &str = "allocator::page_map::tests::address_base_page_map_sizes_to_address_span_not_max_va_bits";
        if !is_child_running("RIMALLOC_TEST_SMALL_SPAN_CHILD", TEST, &[]) {
            return;
        }

        struct SmallSpanMemory;
        unsafe impl Memory for SmallSpanMemory {
            const SOURCE: MemorySource = MemorySource::Donated;
            const FOREIGN_POINTERS: bool = true;
            const ADDRESS_BASE: bool = true;

            fn mem_config() -> MemConfig {
                MemConfig::DEFAULT
                    .with_can_decommit(false)
                    .with_overcommit(false)
                    .with_min_arena_size(2 << 20)
                    .with_address_range(0xffff_8000_0000_0000, 4 << 20)
            }

            unsafe fn alloc(_: OsAllocRequest) -> Result<OsAlloc, OsError> {
                Err(OsError::ENOMEM)
            }
            unsafe fn free(_: NonNull<u8>, _: usize) -> Result<(), OsError> {
                Ok(())
            }
            unsafe fn commit(_: NonNull<u8>, _: usize) -> Result<CommitOutcome, OsError> {
                Ok(CommitOutcome { is_zero: false })
            }
            unsafe fn decommit(_: NonNull<u8>, _: usize) -> Result<DecommitOutcome, OsError> {
                Ok(DecommitOutcome {
                    needs_recommit: false,
                })
            }
            unsafe fn reset(_: NonNull<u8>, _: usize) -> Result<(), OsError> {
                Ok(())
            }
            unsafe fn protect(_: NonNull<u8>, _: usize, _: PageAccess) -> Result<(), OsError> {
                Err(OsError::ENOSYS)
            }
        }

        struct SmallSpanPal;
        unsafe impl Pal for SmallSpanPal {
            type Tls = crate::parts::ContextTls<TestCtx>;
            type Memory = SmallSpanMemory;
            type Lock = crate::parts::SpinLock<TestThreads>;
            type Threads = TestThreads;
            type Services = StdServices;
        }

        assert_eq!(
            super::address_bits::<SmallSpanPal>(),
            PAGE_MAP_SUB_SHIFT + ARENA_SLICE_SHIFT,
            "4 MiB address_span must clamp to a single top-level page-map entry"
        );
        assert_eq!(
            super::top_level_count(super::address_bits::<SmallSpanPal>()),
            1
        );
    }
}
