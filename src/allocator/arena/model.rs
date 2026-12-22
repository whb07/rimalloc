//! Arena header layout (`Arena`, `ArenaPages`), published-arena reference (`ArenaRef`), slice ranges, and geometry.

use core::marker::PhantomData;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicUsize, Ordering};

use super::{ARENA_SLICE_SIZE, size_of_slices};
use crate::allocator::config::{ARENA_BIN_COUNT, MAX_ARENAS};
use crate::allocator::heap::{HeapMeta, HeapRef, Subproc};
#[cfg(rimalloc_inspect)]
use crate::allocator::inspect;
use crate::allocator::memid::{InitiallyCommitted, InitiallyZero, MemId, Pinned, ReservedBytes};
use crate::allocator::page::{HeldPage, Page, PagePtr, PageRef};
use crate::allocator::ptr::{OsMemPtr, SliceStart};
use crate::allocator::scalar::{ArenaIndex, AtomicPurgeExpire, Bin, NumaNode, SliceCount};
use crate::internal::alloc_debug_assert;
use crate::internal::bitmap::{BinnedBitmap, BinnedBitmapRef, Bitmap, BitmapRef};

pub struct ArenaPages {
    pub(in crate::allocator::arena) pages: Option<NonNull<Bitmap>>,
    pub(in crate::allocator::arena) pages_abandoned: [Option<NonNull<Bitmap>>; ARENA_BIN_COUNT],
}

/// One heap's page table for one arena: which of the arena's slices start a
/// page of the heap, and, for each size bin, which of those pages are
/// abandoned (and mapped for reclaim). A table is published once, with both
/// of its bitmaps set up, and lives as long as its heap; the main heap's lives
/// in the arena itself.
#[derive(Clone, Copy)]
pub(crate) struct ArenaPagesRef<'a> {
    table: NonNull<ArenaPages>,
    arena: ArenaRef,
    _heap: PhantomData<&'a HeapMeta>,
}

impl<'a> ArenaPagesRef<'a> {
    /// The arena this table describes.
    #[inline(always)]
    pub(crate) fn arena(self) -> ArenaRef {
        self.arena
    }

    /// Which of the arena's slices start a page of the heap.
    #[inline(always)]
    pub(crate) fn pages(self) -> BitmapRef<'a> {
        // SAFETY: a published table and its bitmaps are set up and live for `'a`.
        unsafe {
            let bitmap = ptr::read(ptr::addr_of!((*self.table.as_ptr()).pages));
            Bitmap::from_raw(bitmap.map_or(ptr::null(), |b| b.as_ptr().cast_const()))
        }
    }

    /// Which of the heap's pages of size bin `bin` in the arena are abandoned
    /// and mapped for reclaim.
    #[inline(always)]
    pub(crate) fn abandoned(self, bin: Bin) -> BitmapRef<'a> {
        // SAFETY: as for `pages`.
        unsafe {
            let bitmap = ptr::read(ptr::addr_of!(
                (*self.table.as_ptr()).pages_abandoned[bin.as_usize()]
            ));
            Bitmap::from_raw(bitmap.map_or(ptr::null(), |b| b.as_ptr().cast_const()))
        }
    }

    /// Whether `page` is one of the heap's pages in this arena.
    pub(crate) fn has_page(self, page: PageRef<'_>) -> bool {
        match page.memid().as_arena() {
            Some(a) => a.arena() == self.arena && self.pages().is_set(a.range().start_usize()),
            None => false,
        }
    }

    /// The table's address, for tests.
    #[cfg(test)]
    pub(crate) fn as_ptr(self) -> *mut ArenaPages {
        self.table.as_ptr()
    }

    /// A table fixture with no arena behind it, for tests that only touch
    /// its bitmaps.
    ///
    /// # Safety
    /// `table`'s bitmaps must be set up and outlive `'a`.
    #[cfg(test)]
    pub(crate) unsafe fn for_test(table: NonNull<ArenaPages>) -> Self {
        Self {
            table,
            arena: ArenaRef(NonNull::dangling()),
            _heap: PhantomData,
        }
    }
}

/// Arena metadata header at the 64 KiB-aligned start of an arena. `#[repr(C)]`
/// keeps cache line 0 (`0..64`, including `numa_node`) 100% immutable after
/// initialization and isolates the mutable `purge_expire` and `grown_slices` on
/// cache line 1 (`offset 64`).
#[repr(C)]
pub struct Arena {
    pub(in crate::allocator::arena) memid: MemId,
    pub(in crate::allocator::arena) subproc: Option<NonNull<Subproc>>,
    pub(in crate::allocator::arena) index: usize,
    pub(in crate::allocator::arena) slice_count: usize,
    pub(in crate::allocator::arena) info_slices: usize,
    pub(in crate::allocator::arena) numa_node: NumaNode,
    pub(in crate::allocator::arena) purge_expire: AtomicPurgeExpire,
    /// Slices handed out that held no memory yet (see `ArenaRef::note_growth`).
    pub(in crate::allocator::arena) grown_slices: AtomicUsize,
    _purge_pad: [u8; 48],
    pub(in crate::allocator::arena) slices_free: Option<NonNull<BinnedBitmap>>,
    pub(in crate::allocator::arena) slices_committed: Option<NonNull<Bitmap>>,
    pub(in crate::allocator::arena) slices_dirty: Option<NonNull<Bitmap>>,
    pub(in crate::allocator::arena) slices_purge: Option<NonNull<Bitmap>>,
    pub(in crate::allocator::arena) pages_meta: Option<NonNull<Page>>,
    pub(in crate::allocator::arena) pages_main: ArenaPages,
}

#[cfg(rimalloc_inspect)]
impl ArenaPages {
    pub(crate) const FIELDS: inspect::Fields = inspect::fields!(ArenaPages { pages });
}

#[cfg(rimalloc_inspect)]
impl Arena {
    pub(crate) const FIELDS: inspect::Fields = inspect::fields!(Arena {
        slice_count,
        info_slices,
        slices_free,
        slices_committed,
        slices_dirty,
        slices_purge,
        pages_meta,
        pages_main,
    });
}

/// A published arena: initialized and registered in its subprocess (or set up
/// by the code about to register it, which writes nothing more). Arenas are
/// freed only by exit teardown (`Subproc::destroy_all_arenas`), and once set up
/// only their atomics change, so a published arena's header is a
/// `&'static Arena` and its accessors are safe. Compared by address.
///
/// It holds the pointer the arena was set up through, not that reference: the
/// header sits at the start of the arena's memory, and a reference to the
/// header may only reach the header's own bytes, not the slices after it.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(transparent)]
pub(crate) struct ArenaRef(NonNull<Arena>);

// SAFETY: once an arena is set up only its atomics change: `purge_expire`,
// `grown_slices` and the words of the bitmaps its pointer fields lead to. Every other field is
// written during setup, before the release store that publishes the arena, and
// only read afterwards. The page metadata behind `pages_meta` is reached as raw
// `PagePtr`s and follows the page protocol.
unsafe impl Sync for Arena {}

impl ArenaRef {
    /// # Safety
    /// `arena` must point to a fully set-up arena that is published in its
    /// subprocess's registry, or that the caller publishes without writing any
    /// non-atomic field again. It must not be freed before exit teardown.
    #[inline(always)]
    pub(crate) const unsafe fn from_published(arena: NonNull<Arena>) -> Self {
        Self(arena)
    }

    /// The arena's address. The header is never written through it.
    #[inline(always)]
    pub(crate) fn as_ptr(self) -> *mut Arena {
        self.0.as_ptr()
    }

    /// The arena's header.
    #[inline(always)]
    fn header(self) -> &'static Arena {
        // SAFETY: a published arena's header is initialized, lives until exit
        // teardown, and has only its atomics written (`from_published`).
        unsafe { self.0.as_ref() }
    }
}

impl core::fmt::Debug for ArenaRef {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("ArenaRef").field(&self.as_ptr()).finish()
    }
}

impl Subproc {
    /// The arena published at `idx`, if any.
    #[inline(always)]
    pub(crate) fn arena_at(&self, idx: ArenaIndex) -> Option<ArenaRef> {
        let arena = NonNull::new(self.arena_slot(idx).load(Ordering::Acquire))?;
        // SAFETY: registry entries are published arenas (the acquire load pairs
        // with the release store that published this one).
        Some(unsafe { ArenaRef::from_published(arena) })
    }
}

impl ArenaRef {
    #[inline(always)]
    pub(crate) fn index(self) -> ArenaIndex {
        alloc_debug_assert!(self.header().index < MAX_ARENAS);
        // SAFETY: registration stores an index below `MAX_ARENAS`.
        unsafe { ArenaIndex::new_unchecked(self.header().index as u16) }
    }

    #[inline(always)]
    pub(crate) fn slice_count(self) -> SliceCount {
        let count = self.header().slice_count;
        alloc_debug_assert!(count != 0);
        SliceCount::from_usize(count).unwrap_or_else(|| {
            alloc_debug_assert!(false);
            // SAFETY: setup stores a representable non-zero slice count; one
            // only preserves release behavior after an impossible failure.
            unsafe { SliceCount::new_unchecked(1) }
        })
    }

    #[inline(always)]
    pub(crate) fn info_slices(self) -> usize {
        self.header().info_slices
    }

    #[inline(always)]
    pub(crate) fn memid(self) -> MemId {
        self.header().memid
    }

    #[inline(always)]
    pub(crate) fn numa_node(self) -> NumaNode {
        self.header().numa_node
    }

    #[inline(always)]
    pub(crate) fn subproc(self) -> &'static Subproc {
        alloc_debug_assert!(self.header().subproc.is_some());
        // SAFETY: setup stores the never-freed `SUBPROC_MAIN` in every arena.
        unsafe { self.header().subproc.unwrap_unchecked().as_ref() }
    }

    #[inline(always)]
    pub(crate) fn purge_expire_cell(self) -> &'static AtomicPurgeExpire {
        &self.header().purge_expire
    }

    #[inline(always)]
    pub(in crate::allocator::arena) fn grown_slices(self) -> &'static AtomicUsize {
        &self.header().grown_slices
    }

    // The bitmaps live in the arena's metadata slices, which live as long as
    // the arena; setup points these fields at them.

    #[inline(always)]
    pub(crate) fn slices_free(self) -> BinnedBitmapRef<'static> {
        let bitmap = self
            .header()
            .slices_free
            .map_or(ptr::null(), |b| b.as_ptr().cast_const());
        // SAFETY: an initialized bitmap that lives as long as `self` (above).
        unsafe { BinnedBitmap::from_raw(bitmap) }
    }

    #[inline(always)]
    pub(crate) fn slices_committed(self) -> BitmapRef<'static> {
        let bitmap = self
            .header()
            .slices_committed
            .map_or(ptr::null(), |b| b.as_ptr().cast_const());
        // SAFETY: an initialized bitmap that lives as long as `self` (above).
        unsafe { Bitmap::from_raw(bitmap) }
    }

    #[inline(always)]
    pub(crate) fn slices_dirty(self) -> BitmapRef<'static> {
        let bitmap = self
            .header()
            .slices_dirty
            .map_or(ptr::null(), |b| b.as_ptr().cast_const());
        // SAFETY: an initialized bitmap that lives as long as `self` (above).
        unsafe { Bitmap::from_raw(bitmap) }
    }

    #[inline(always)]
    pub(crate) fn slices_purge(self) -> BitmapRef<'static> {
        let bitmap = self
            .header()
            .slices_purge
            .map_or(ptr::null(), |b| b.as_ptr().cast_const());
        // SAFETY: an initialized bitmap that lives as long as `self` (above).
        unsafe { Bitmap::from_raw(bitmap) }
    }

    /// The arena's page metadata array, one `Page` per slice.
    #[inline(always)]
    pub(crate) fn pages_meta(self) -> *mut Page {
        self.header()
            .pages_meta
            .map_or(ptr::null_mut(), NonNull::as_ptr)
    }

    /// The arena's main-heap page bitmaps, read-only after setup.
    #[inline(always)]
    pub(crate) fn pages_main_ptr(self) -> NonNull<ArenaPages> {
        NonNull::from(&self.header().pages_main)
    }
}

/// Test fixtures: set an arena's slice count before it is used.
///
/// # Safety
/// `arena` must point to writable arena storage with no live `ArenaRef`.
#[cfg(test)]
pub(crate) unsafe fn set_slice_count_for_test(arena: *mut Arena, slice_count: usize) {
    unsafe { ptr::write(ptr::addr_of_mut!((*arena).slice_count), slice_count) };
}

#[derive(Clone, Copy)]
pub(crate) struct ArenaAllocation {
    arena: ArenaRef,
    range: SliceRange,
    memid: MemId,
}

impl ArenaAllocation {
    #[inline(always)]
    pub(crate) const fn new(arena: ArenaRef, range: SliceRange, memid: MemId) -> Self {
        Self {
            arena,
            range,
            memid,
        }
    }

    #[inline(always)]
    pub(crate) fn arena(self) -> ArenaRef {
        self.arena
    }

    #[inline(always)]
    pub(crate) fn range(self) -> SliceRange {
        self.range
    }

    #[inline(always)]
    pub(crate) fn memid_mut(&mut self) -> &mut MemId {
        &mut self.memid
    }

    #[inline(always)]
    pub(crate) fn memid(self) -> MemId {
        self.memid
    }
}

/// Error when creating an arena slice range.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SliceError {
    Overflow,
    OutOfBounds,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SliceRange {
    start: u32,
    count: SliceCount,
}

impl SliceRange {
    pub(crate) fn new(
        start: usize,
        count: usize,
        arena_slices: SliceCount,
    ) -> Result<Self, SliceError> {
        let start_u32: u32 = start.try_into().map_err(|_| SliceError::Overflow)?;
        let count = SliceCount::from_usize(count).ok_or(SliceError::Overflow)?;
        let end = start_u32
            .checked_add(count.get())
            .ok_or(SliceError::Overflow)?;
        if end > arena_slices.get() {
            return Err(SliceError::OutOfBounds);
        }

        Ok(Self {
            start: start_u32,
            count,
        })
    }

    pub(crate) fn single_at_offset(self, offset: usize) -> Result<Self, SliceError> {
        if offset >= self.count_usize() {
            return Err(SliceError::OutOfBounds);
        }

        Ok(Self {
            // `SliceRange` invariants guarantee `start + count <= u32::MAX`,
            // and `offset < count`.
            start: self.start + offset as u32,
            count: unsafe { SliceCount::new_unchecked(1) },
        })
    }

    #[inline(always)]
    pub(crate) const fn start_usize(self) -> usize {
        self.start as usize
    }

    pub(crate) fn count(self) -> SliceCount {
        self.count
    }

    #[inline(always)]
    pub(crate) const fn count_usize(self) -> usize {
        self.count.get() as usize
    }

    #[inline(always)]
    pub(crate) const fn end_usize(self) -> usize {
        self.start_usize() + self.count_usize()
    }

    #[cfg(test)]
    pub(crate) fn checked_add_offset(self, offset: usize) -> Result<usize, SliceError> {
        let index = self
            .start_usize()
            .checked_add(offset)
            .ok_or(SliceError::Overflow)?;
        let index_u32: u32 = index.try_into().map_err(|_| SliceError::Overflow)?;
        Ok(index_u32 as usize)
    }
}

#[repr(transparent)]
#[derive(Clone, Copy)]
pub(crate) struct MatchNuma(bool);

impl MatchNuma {
    #[inline(always)]
    pub(crate) const fn new(match_numa: bool) -> Self {
        Self(match_numa)
    }

    #[inline(always)]
    pub(crate) const fn get(self) -> bool {
        self.0
    }
}

#[repr(transparent)]
#[derive(Clone, Copy)]
pub(crate) struct AllowPinned(bool);

impl AllowPinned {
    #[inline(always)]
    pub(crate) const fn new(allow_pinned: bool) -> Self {
        Self(allow_pinned)
    }

    #[inline(always)]
    pub(crate) const fn get(self) -> bool {
        self.0
    }
}

/// Whether an arena that is on `arena_numa`, pinned or not, may serve a
/// request for `numa_node`: `match_numa` selects the arenas suitable for that
/// node or the rest, and `allow_pinned` admits the pinned ones.
#[inline(always)]
pub(crate) const fn arena_matches_request(
    arena_numa: NumaNode,
    is_pinned: bool,
    match_numa: MatchNuma,
    numa_node: NumaNode,
    allow_pinned: AllowPinned,
) -> bool {
    (allow_pinned.get() || !is_pinned) && arena_numa.is_suitable_for(numa_node) == match_numa.get()
}

impl ArenaRef {
    pub(super) fn range_is_after_info_slices(self, range: SliceRange) -> bool {
        range.start_usize() >= self.info_slices()
    }

    #[cfg(rimalloc_os_process)]
    pub(super) fn size(self) -> ReservedBytes {
        ReservedBytes::new(size_of_slices(self.slice_count().get() as usize))
    }

    /// The start of the arena's backing, where its header lives.
    pub(super) fn start(self) -> SliceStart {
        // SAFETY: an arena header sits at the non-null, slice-aligned start of
        // its backing.
        unsafe { SliceStart::new_unchecked(self.as_ptr().cast::<u8>()) }
    }

    /// Stops the process for a slice index that is not in this arena: every
    /// caller takes its index from the arena's own bitmaps or ranges, so one
    /// out of range is a bug, and an address computed from it would be outside
    /// the arena's backing.
    #[inline(always)]
    fn check_slice_index(self, slice_index: usize) {
        if slice_index >= self.slice_count().get() as usize {
            crate::internal::assert_fail_impl("slice_index < slice_count", file!(), line!());
        }
    }

    /// The start of slice `slice_index` of this arena.
    #[inline(never)]
    pub(super) fn slice_start(self, slice_index: usize) -> SliceStart {
        self.check_slice_index(slice_index);
        // SAFETY: the checked index keeps the whole-slice offset within the
        // arena's backing.
        let start = unsafe { self.start().as_ptr().add(size_of_slices(slice_index)) };
        // SAFETY: a whole-slice offset from the aligned base stays non-null and
        // slice-aligned.
        unsafe { SliceStart::new_unchecked(start) }
    }

    /// The metadata slot of the page that starts at slice `slice_index`. The
    /// slot holds a page only while one is allocated there.
    #[inline(never)]
    pub(crate) fn page_at_slice(self, slice_index: usize) -> PagePtr {
        self.check_slice_index(slice_index);
        let pages_meta = self.pages_meta();
        alloc_debug_assert!(!pages_meta.is_null());
        // SAFETY: an arena's `pages_meta` array has one `Page` per slice, and the
        // index is checked.
        unsafe { PagePtr::new_unchecked(pages_meta.add(slice_index)) }
    }
}

impl ArenaRef {
    pub(super) fn create_memid(self, range: SliceRange) -> MemId {
        alloc_debug_assert!(range.start_usize() < self.slice_count().get() as usize);
        MemId::arena(
            self,
            range,
            InitiallyCommitted(false),
            InitiallyZero(false),
            Pinned(self.memid().is_pinned()),
        )
    }
}

impl HeapMeta {
    /// This heap's page table for `arena`, once it has been created. `None`
    /// also for an arena of another subprocess.
    #[inline]
    pub(crate) fn arena_pages(&self, arena: ArenaRef) -> Option<ArenaPagesRef<'_>> {
        if !ptr::eq(arena.subproc(), self.subproc()) {
            alloc_debug_assert!(false);
            return None;
        }
        let table = NonNull::new(self.arena_pages_slot(arena.index()).load(Ordering::Acquire))?;
        Some(ArenaPagesRef {
            table,
            arena,
            _heap: PhantomData,
        })
    }
}

impl<'a> HeapRef<'a> {
    /// [`HeapMeta::arena_pages`] for as long as the heap is live.
    #[inline]
    pub(crate) fn arena_pages(self, arena: ArenaRef) -> Option<ArenaPagesRef<'a>> {
        // SAFETY: a `HeapRef<'a>` is live for `'a`.
        let heap: &'a HeapMeta = unsafe { self.ptr().as_ref() };
        heap.arena_pages(arena)
    }

    /// The table for `arena` given its published address: the one this heap's
    /// slot holds, or the main heap's own table inside the arena.
    #[inline]
    pub(super) fn published_arena_pages(
        self,
        arena: ArenaRef,
        table: NonNull<ArenaPages>,
    ) -> ArenaPagesRef<'a> {
        alloc_debug_assert!(
            self.arena_pages(arena)
                .is_some_and(|published| published.table == table)
        );
        ArenaPagesRef {
            table,
            arena,
            _heap: PhantomData,
        }
    }
}

/// A page's arena membership: its arena, its slice range, and its heap's
/// page table for that arena, in which the page's start bit is set.
///
/// A snapshot: the bits can change once the operation holding the page
/// changes them.
pub(crate) struct PageArenaMembership<'a> {
    range: SliceRange,
    table: ArenaPagesRef<'a>,
}

impl<'a> PageArenaMembership<'a> {
    /// The membership of a held arena page, or `None` for a page that is not
    /// in an arena or not in its heap's table.
    pub(super) fn of(page: HeldPage<'a>) -> Option<Self> {
        alloc_debug_assert!(page.is_owned());
        let arena_mem = page.memid().as_arena()?;
        let table = page.heap().arena_pages(arena_mem.arena())?;
        let range = arena_mem.range();
        if !table.pages().is_set(range.start_usize()) {
            return None;
        }
        Some(Self { range, table })
    }

    pub(super) fn arena(&self) -> ArenaRef {
        self.table.arena()
    }

    pub(super) fn range(&self) -> SliceRange {
        self.range
    }

    pub(super) fn arena_pages(&self) -> ArenaPagesRef<'a> {
        self.table
    }
}

fn page_full_size_from_base(
    page_addr: usize,
    base: Option<OsMemPtr>,
    os_size: usize,
) -> ReservedBytes {
    let Some(base) = base else {
        return ReservedBytes::new(0);
    };
    let base_addr = base.as_ptr().addr();
    alloc_debug_assert!(base_addr <= page_addr);
    let Some(presize) = page_addr.checked_sub(base_addr) else {
        return ReservedBytes::new(0);
    };
    alloc_debug_assert!(os_size >= presize);
    ReservedBytes::new(os_size.saturating_sub(presize))
}

impl PageRef<'_> {
    #[inline(always)]
    pub(super) fn full_size(self) -> ReservedBytes {
        let page_addr = self.addr();
        match self.memid() {
            MemId::Arena { range, .. } => {
                ReservedBytes::new(range.count_usize() * ARENA_SLICE_SIZE)
            }
            MemId::Os { base, size, .. } => page_full_size_from_base(page_addr, base, size.get()),
            #[cfg(any(test, rimalloc_pal = "hooks"))]
            MemId::External { base, size, .. } => {
                page_full_size_from_base(page_addr, base, size.get())
            }
            _ => ReservedBytes::new(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Cache line 0 of the 64 KiB-aligned arena header stays immutable after
    /// initialization; the mutable fields sit on cache line 1, isolated from the
    /// read-only bitmap pointers on cache line 2+.
    #[test]
    fn arena_header_isolates_mutable_fields() {
        use core::mem::offset_of;
        assert!(offset_of!(Arena, numa_node) < 64);
        assert_eq!(offset_of!(Arena, purge_expire), 64);
        assert!(offset_of!(Arena, grown_slices) < 128);
        assert_eq!(offset_of!(Arena, slices_free), 128);
    }
    use crate::allocator::arena::Arena;
    use crate::allocator::heap::{HeapMeta, HeapPtr};
    use core::{mem::MaybeUninit, ptr, sync::atomic::Ordering};

    #[test]
    fn page_arena_membership_rejects_invalid_states_and_preserves_exact_range() {
        let mut bitmap = crate::internal::bitmap::TestBitmap::<1>::zeroed();
        let mut arena_pages = MaybeUninit::<ArenaPages>::zeroed();
        let mut arena = MaybeUninit::<Arena>::zeroed();
        let mut heap = MaybeUninit::<HeapMeta>::zeroed();
        let mut page = MaybeUninit::<Page>::zeroed();

        // SAFETY: all fixtures are stack-local, initialize every field read by
        // membership construction, and remain live for the test.
        unsafe {
            let bitmap_raw = bitmap.as_mut_ptr();
            let arena_pages_raw = arena_pages.as_mut_ptr();
            let arena_raw = arena.as_mut_ptr();
            let heap_raw = heap.as_mut_ptr();
            let page_raw = page.as_mut_ptr();

            Bitmap::init_in_place(bitmap_raw, 16);
            ptr::addr_of_mut!((*arena_pages_raw).pages).write(NonNull::new(bitmap_raw));
            (*arena_raw).index = 0;
            (*arena_raw).slice_count = 16;
            // The heap and the arena belong to the same subprocess.
            let subproc = crate::allocator::init::heap_main().subproc();
            (*arena_raw).subproc = Some(NonNull::from(subproc));
            HeapPtr::new_unchecked(heap_raw).set_subproc(subproc);
            let arena_ptr = ArenaRef::from_published(NonNull::new_unchecked(arena_raw));
            let range =
                crate::allocator::arena::SliceRange::new(5, 2, arena_ptr.slice_count()).unwrap();
            let arena_memid = crate::allocator::memid::MemId::arena(
                arena_ptr,
                range,
                crate::allocator::memid::InitiallyCommitted(false),
                crate::allocator::memid::InitiallyZero(false),
                crate::allocator::memid::Pinned(false),
            );
            let page_ptr = PagePtr::new_unchecked(page_raw);
            page_ptr.init_thread_free(crate::allocator::block::AtomicThreadFree::new(
                crate::allocator::block::ThreadFreeWord::from_parts(
                    None,
                    crate::allocator::block::ThreadFreeOwner::Owned,
                ),
            ));
            page_ptr.set_heap(HeapPtr::new(heap_raw));

            page_ptr.set_memid(crate::allocator::memid::MemId::none());
            assert!(PageArenaMembership::of(page_ptr.as_held()).is_none());

            page_ptr.set_memid(arena_memid);
            assert!(PageArenaMembership::of(page_ptr.as_held()).is_none());

            HeapPtr::new_unchecked(heap_raw)
                .as_ref()
                .arena_pages_slot(crate::allocator::scalar::ArenaIndex::new(0).unwrap())
                .store(arena_pages_raw, Ordering::Release);
            assert!(PageArenaMembership::of(page_ptr.as_held()).is_none());

            assert!(Bitmap::from_raw(bitmap_raw).set_bit(5));
            let membership = PageArenaMembership::of(page_ptr.as_held())
                .expect("set start bit establishes exact membership");
            assert_eq!(membership.arena().as_ptr(), arena_raw);
            assert_eq!(membership.range().start_usize(), 5);
            assert_eq!(membership.range().count_usize(), 2);
            assert_eq!(membership.arena_pages().as_ptr(), arena_pages_raw);
        }
    }

    fn slice_count(count: u32) -> SliceCount {
        SliceCount::from_usize(count as usize).expect("test slice count must be non-zero")
    }

    #[test]
    fn slice_range_new_accepts_range_ending_at_arena_slice_count() {
        let range = SliceRange::new(12, 4, slice_count(16)).unwrap();

        assert_eq!(range.start_usize(), 12);
        assert_eq!(range.count_usize(), 4);
        assert_eq!(range.count().get(), 4);
        assert_eq!(range.end_usize(), 16);
    }

    #[test]
    fn slice_range_new_rejects_range_past_arena_slice_count() {
        let err = SliceRange::new(13, 4, slice_count(16)).unwrap_err();

        assert_eq!(err, SliceError::OutOfBounds);
    }

    #[test]
    fn slice_range_new_rejects_overflowing_range_end() {
        let err = SliceRange::new(u32::MAX as usize, 1, slice_count(u32::MAX)).unwrap_err();

        assert_eq!(err, SliceError::Overflow);
    }

    #[test]
    fn slice_range_checked_offset_rejects_overflowing_addition() {
        let range = SliceRange::new(u32::MAX as usize - 1, 1, slice_count(u32::MAX)).unwrap();

        let err = range.checked_add_offset(2).unwrap_err();

        assert_eq!(err, SliceError::Overflow);
    }

    #[test]
    fn slice_range_single_at_offset_uses_checked_range_bounds() {
        let range = SliceRange::new(12, 4, slice_count(16)).unwrap();

        let single = range.single_at_offset(3).unwrap();
        let err = range.single_at_offset(4).unwrap_err();

        assert_eq!(single.start_usize(), 15);
        assert_eq!(single.count_usize(), 1);
        assert_eq!(err, SliceError::OutOfBounds);
    }
}
