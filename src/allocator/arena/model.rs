//! Arena header layout (`Arena`, `ArenaPages`), pointer wrapper (`ArenaPtr`), slice ranges, and geometry.

use core::ptr::{self, NonNull};
use core::sync::atomic::Ordering;

use super::{ARENA_SLICE_SIZE, size_of_slices};
use crate::allocator::config::{ARENA_BIN_COUNT, MAX_ARENAS};
use crate::allocator::heap::{HeapPtr, Subproc};
use crate::allocator::memid::{InitiallyCommitted, InitiallyZero, MemId, Pinned, ReservedBytes};
use crate::allocator::page::{Page, PagePtr};
use crate::allocator::ptr::{OsMemPtr, SliceStart, define_ptr_wrapper};
use crate::allocator::scalar::{ArenaIndex, AtomicPurgeExpire, Bin, NumaNode, SliceCount};
use crate::internal::alloc_debug_assert;
use crate::internal::bitmap::{BinnedBitmap, BinnedBitmapRef, Bitmap, BitmapRef};

pub struct ArenaPages {
    pub(in crate::allocator::arena) pages: Option<NonNull<Bitmap>>,
    pub(in crate::allocator::arena) pages_abandoned: [Option<NonNull<Bitmap>>; ARENA_BIN_COUNT],
}

impl ArenaPages {
    /// # Safety
    /// `this` must refer to live initialized `ArenaPages` metadata whose `pages`
    /// bitmap remains live for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn pages_bitmap<'a>(this: NonNull<Self>) -> BitmapRef<'a> {
        let bitmap = unsafe { ptr::read(ptr::addr_of!((*this.as_ptr()).pages)) };
        unsafe { Bitmap::from_raw(bitmap.map_or(ptr::null(), |b| b.as_ptr().cast_const())) }
    }

    /// # Safety
    /// `this` must refer to live initialized `ArenaPages` metadata whose
    /// per-bin abandoned bitmap remains live for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn abandoned_bitmap<'a>(this: NonNull<Self>, bin: Bin) -> BitmapRef<'a> {
        let bitmap = unsafe {
            ptr::read(ptr::addr_of!(
                (*this.as_ptr()).pages_abandoned[bin.as_usize()]
            ))
        };
        unsafe { Bitmap::from_raw(bitmap.map_or(ptr::null(), |b| b.as_ptr().cast_const())) }
    }
}

/// Arena metadata header at the 64 KiB-aligned start of an arena. `#[repr(C)]`
/// keeps cache line 0 (`0..64`, including `numa_node`) 100% immutable after
/// initialization and isolates mutable `purge_expire` on cache line 1 (`offset 64`).
#[repr(C)]
pub struct Arena {
    pub(in crate::allocator::arena) memid: MemId,
    pub(in crate::allocator::arena) subproc: Option<NonNull<Subproc>>,
    pub(in crate::allocator::arena) index: usize,
    pub(in crate::allocator::arena) slice_count: usize,
    pub(in crate::allocator::arena) info_slices: usize,
    pub(in crate::allocator::arena) numa_node: NumaNode,
    pub(in crate::allocator::arena) purge_expire: AtomicPurgeExpire,
    pub(in crate::allocator::arena) slices_free: Option<NonNull<BinnedBitmap>>,
    pub(in crate::allocator::arena) slices_committed: Option<NonNull<Bitmap>>,
    pub(in crate::allocator::arena) slices_dirty: Option<NonNull<Bitmap>>,
    pub(in crate::allocator::arena) slices_purge: Option<NonNull<Bitmap>>,
    pub(in crate::allocator::arena) pages_meta: Option<NonNull<Page>>,
    pub(in crate::allocator::arena) pages_main: ArenaPages,
}

define_ptr_wrapper!(
    ArenaPtr,
    Arena,
    "Non-null raw arena metadata",
    new,
    new_unchecked
);

impl ArenaPtr {
    /// # Safety
    /// The arena pointer must refer to live initialized `Arena` storage with a
    /// stable `index` field.
    #[inline(always)]
    pub(crate) unsafe fn index(self) -> ArenaIndex {
        // SAFETY: reads only the immutable `index` field without creating `&Arena`.
        let index = unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).index)) };
        alloc_debug_assert!(index < MAX_ARENAS);
        // SAFETY: `index < MAX_ARENAS` is asserted above and enforced at registration.
        unsafe { ArenaIndex::new_unchecked(index as u16) }
    }

    /// # Safety
    /// The arena pointer must refer to writable arena metadata.
    #[inline(always)]
    pub(crate) unsafe fn set_index(self, index: ArenaIndex) {
        let raw = self.as_ptr();
        // SAFETY: the caller exclusively owns initialization of this live
        // arena's identity and supplies the typed published arena index.
        unsafe { ptr::write(ptr::addr_of_mut!((*raw).index), index.get() as usize) };
    }

    /// # Safety
    /// The arena pointer must refer to initialized arena metadata with non-zero
    /// slice count. The count must remain stable and be representable as the
    /// allocator's `u32`-backed `SliceCount` for the duration of the read.
    #[inline(always)]
    pub(crate) unsafe fn slice_count(self) -> SliceCount {
        let raw = self.as_ptr();
        // SAFETY: the caller keeps the initialized arena live and its non-zero
        // slice count stable and readable for this snapshot.
        let count = unsafe { ptr::read(ptr::addr_of!((*raw).slice_count)) };
        alloc_debug_assert!(count != 0);
        SliceCount::from_usize(count).unwrap_or_else(|| {
            alloc_debug_assert!(false);
            // SAFETY: the caller guarantees a representable non-zero slice
            // count; one only preserves release behavior after impossible failure.
            unsafe { SliceCount::new_unchecked(1) }
        })
    }

    /// # Safety
    /// The arena pointer must refer to initialized arena metadata.
    #[inline(always)]
    pub(crate) unsafe fn info_slices(self) -> usize {
        unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).info_slices)) }
    }

    /// # Safety
    /// The arena pointer must refer to initialized arena metadata.
    #[inline(always)]
    pub(crate) unsafe fn memid(self) -> MemId {
        unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).memid)) }
    }

    /// # Safety
    /// The arena pointer must refer to writable arena storage.
    #[cfg(test)]
    pub(crate) unsafe fn set_slice_count_for_test(self, slice_count: usize) {
        unsafe { ptr::write(ptr::addr_of_mut!((*self.as_ptr()).slice_count), slice_count) };
    }

    /// # Safety
    /// The arena pointer must refer to initialized arena metadata.
    #[inline(always)]
    pub(crate) unsafe fn numa_node(self) -> NumaNode {
        unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).numa_node)) }
    }

    /// # Safety
    /// The arena pointer must refer to initialized arena metadata with a live
    /// non-null `subproc`.
    #[inline(always)]
    pub(crate) unsafe fn subproc(self) -> &'static Subproc {
        let raw = unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).subproc)) };
        alloc_debug_assert!(raw.is_some());
        // SAFETY: an initialized arena's subprocess is the never-freed `SUBPROC_MAIN`.
        unsafe { raw.unwrap_unchecked().as_ref() }
    }

    /// # Safety
    /// The arena pointer must refer to live initialized arena metadata for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn purge_expire_cell<'a>(self) -> &'a AtomicPurgeExpire {
        unsafe { &(*self.as_ptr()).purge_expire }
    }

    /// # Safety
    /// The arena pointer must refer to initialized arena metadata with a live
    /// `slices_free` binned bitmap for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn slices_free<'a>(self) -> BinnedBitmapRef<'a> {
        let bitmap = unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).slices_free)) };
        unsafe { BinnedBitmap::from_raw(bitmap.map_or(ptr::null(), |b| b.as_ptr().cast_const())) }
    }

    /// # Safety
    /// The arena pointer must refer to initialized arena metadata with a live
    /// `slices_committed` bitmap for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn slices_committed<'a>(self) -> BitmapRef<'a> {
        let bitmap = unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).slices_committed)) };
        unsafe { Bitmap::from_raw(bitmap.map_or(ptr::null(), |b| b.as_ptr().cast_const())) }
    }

    /// # Safety
    /// The arena pointer must refer to initialized arena metadata with a live
    /// `slices_dirty` bitmap for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn slices_dirty<'a>(self) -> BitmapRef<'a> {
        let bitmap = unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).slices_dirty)) };
        unsafe { Bitmap::from_raw(bitmap.map_or(ptr::null(), |b| b.as_ptr().cast_const())) }
    }

    /// # Safety
    /// The arena pointer must refer to initialized arena metadata with a live
    /// `slices_purge` bitmap for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn slices_purge<'a>(self) -> BitmapRef<'a> {
        let bitmap = unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).slices_purge)) };
        unsafe { Bitmap::from_raw(bitmap.map_or(ptr::null(), |b| b.as_ptr().cast_const())) }
    }

    /// # Safety
    /// The arena pointer must refer to initialized arena metadata with a live
    /// `pages_meta` array.
    #[inline(always)]
    pub(crate) unsafe fn pages_meta(self) -> *mut Page {
        unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).pages_meta)) }
            .map_or(ptr::null_mut(), NonNull::as_ptr)
    }

    /// # Safety
    /// The arena pointer must refer to live initialized arena metadata.
    #[inline(always)]
    pub(crate) unsafe fn pages_main_ptr(self) -> NonNull<ArenaPages> {
        unsafe { NonNull::new_unchecked(ptr::addr_of_mut!((*self.as_ptr()).pages_main)) }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ArenaAllocation {
    arena: ArenaPtr,
    range: SliceRange,
    memid: MemId,
}

impl ArenaAllocation {
    #[inline(always)]
    pub(crate) const fn new(arena: ArenaPtr, range: SliceRange, memid: MemId) -> Self {
        Self {
            arena,
            range,
            memid,
        }
    }

    #[inline(always)]
    pub(crate) fn arena(self) -> ArenaPtr {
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

impl ArenaPtr {
    /// # Safety
    /// `self` must remain live initialized arena metadata with a stable readable
    /// `info_slices` field.
    pub(super) unsafe fn range_is_after_info_slices(self, range: SliceRange) -> bool {
        // SAFETY: the caller keeps the arena's initialized information-slice count
        // live and stable for this comparison.
        range.start_usize() >= unsafe { self.info_slices() }
    }

    /// # Safety
    /// `self` must remain live initialized metadata with a stable slice count that
    /// is valid for `size_of_slices` and whose byte conversion does not overflow.
    #[cfg(rimalloc_os_process)]
    pub(super) unsafe fn size(self) -> ReservedBytes {
        // SAFETY: the caller keeps the live arena prefix and its initialized valid
        // slice count stable while the count is read and converted to bytes.
        ReservedBytes::new(size_of_slices(unsafe { self.slice_count().get() as usize }))
    }

    /// # Safety
    /// `self` must be the non-null slice-aligned base of a live arena backing
    /// allocation, not merely an arbitrary non-null metadata pointer.
    pub(super) unsafe fn start(self) -> SliceStart {
        // SAFETY: the caller proves the arena base has the non-null alignment and
        // backing identity required by SliceStart; this conversion does not read it.
        unsafe { SliceStart::new_unchecked(self.as_ptr().cast::<u8>()) }
    }

    #[inline(never)]
    /// # Safety
    /// `self` must remain live with stable initialized slice count and backing
    /// geometry. `slice_index` must be in range, and the backing allocation must
    /// cover the computed whole-slice offset without address overflow.
    pub(super) unsafe fn slice_start(self, slice_index: usize) -> SliceStart {
        alloc_debug_assert!(
            // SAFETY: the caller keeps the initialized live arena prefix and its
            // slice count stable for the bounds assertion.
            slice_index < unsafe { self.slice_count().get() as usize }
        );
        // SAFETY: the caller proves the arena is a valid SliceStart and that the
        // checked slice index's byte offset remains within its backing allocation.
        let start = unsafe { self.start().as_ptr().add(size_of_slices(slice_index)) };
        // SAFETY: adding a whole-slice offset to the aligned arena base preserves
        // non-null slice alignment within the caller-proven backing allocation.
        unsafe { SliceStart::new_unchecked(start) }
    }

    #[inline(never)]
    /// # Safety
    /// `self` must remain live with stable initialized slice count and non-null
    /// `pages_meta` array, and `slice_index` must be in range.
    pub(crate) unsafe fn page_at_slice(self, slice_index: usize) -> PagePtr {
        alloc_debug_assert!(
            // SAFETY: the caller keeps the live arena's initialized slice count
            // stable for this bounds assertion.
            slice_index < unsafe { self.slice_count().get() as usize }
        );
        // SAFETY: every initialized arena owns a non-null `pages_meta` array with
        // one aligned `Page` entry per slice index.
        let pages_meta = unsafe { self.pages_meta() };
        alloc_debug_assert!(!pages_meta.is_null());
        unsafe { PagePtr::new_unchecked(pages_meta.add(slice_index)) }
    }

    pub(super) unsafe fn create_memid(self, range: SliceRange) -> MemId {
        let slice_index = range.start_usize();
        alloc_debug_assert!(slice_index < unsafe { self.slice_count().get() as usize });
        MemId::arena(
            self,
            range,
            InitiallyCommitted(false),
            InitiallyZero(false),
            Pinned(unsafe { self.memid().is_pinned() }),
        )
    }
}

impl HeapPtr {
    /// # Safety
    /// `self` and `arena` must remain live and belong to the same subproc. The arena
    /// must have a stable registered index in bounds for the heap's initialized
    /// atomic arena-page table. A non-null loaded result remains only a raw snapshot.
    pub(crate) unsafe fn arena_pages(
        self,
        arena: ArenaPtr,
    ) -> Option<core::ptr::NonNull<ArenaPages>> {
        // SAFETY: the caller keeps the registered arena prefix live with its
        // initialized table index stable and in range.
        let arena_idx = unsafe { arena.index() };
        // SAFETY: the borrowed heap remains live and owns the initialized atomic
        // cell at the checked arena index; acquire pairs with table publication.
        NonNull::new(unsafe { self.arena_pages_slot(arena_idx).load(Ordering::Acquire) })
    }

    /// # Safety
    /// `self`, `arena`, and `page` must remain live within one subproc. The arena's
    /// registered index and the page's initialized MemId must remain stable. Any
    /// published arena-page table and bitmap must remain live and atomically
    /// accessible for the lookup; concurrent destruction is excluded.
    pub(super) unsafe fn has_page(self, arena: ArenaPtr, page: PagePtr) -> bool {
        let Some(arena_pages) = (unsafe { self.arena_pages(arena) }) else {
            return false;
        };
        // SAFETY: the caller keeps this live page's initialized MemId stable for
        // the arena identity and slice-start membership checks.
        match unsafe { page.memid().as_arena() } {
            Some(a) => {
                a.arena() == arena
                    // SAFETY: the acquire-loaded non-null table and its bitmap stay
                    // live, and the typed arena range supplies an in-table start bit.
                    && unsafe { ArenaPages::pages_bitmap(arena_pages) }
                        .is_set(a.range().start_usize())
            }
            None => false,
        }
    }
}

/// An operation-scoped snapshot of a page's validated arena membership.
///
/// This value does not own or freeze the arena bitmap membership. Its copied
/// components become stale after the owning operation mutates that membership.
pub(crate) struct PageArenaMembership {
    arena: ArenaPtr,
    range: SliceRange,
    arena_pages: NonNull<ArenaPages>,
}

impl PageArenaMembership {
    /// # Safety
    /// `page` must identify a live owned page whose heap, arena MemId, and
    /// per-heap arena-page table remain stable while the returned value is used.
    pub(super) unsafe fn from_page(page: PagePtr) -> Option<Self> {
        // SAFETY: the caller keeps the owned page metadata live with an
        // initialized atomic ownership word for this predicate.
        alloc_debug_assert!(unsafe { page.is_owned() });
        // SAFETY: the caller stabilizes this live page's initialized MemId for
        // the complete membership lookup.
        let arena_mem = (unsafe { page.memid().as_arena() })?;
        let arena = arena_mem.arena();
        // SAFETY: the caller stabilizes the page's live initialized heap field;
        // the decoded arena belongs to that heap's subproc and stays registered.
        let arena_pages = unsafe { page.heap().arena_pages(arena) }?;
        let range = arena_mem.range();
        // SAFETY: the non-null table and its published bitmap remain live; the
        // decoded typed range supplies its checked in-table start bit.
        if !unsafe { ArenaPages::pages_bitmap(arena_pages) }.is_set(range.start_usize()) {
            return None;
        }
        Some(Self {
            arena,
            range,
            arena_pages,
        })
    }

    pub(super) fn arena(&self) -> ArenaPtr {
        self.arena
    }

    pub(super) fn range(&self) -> SliceRange {
        self.range
    }

    pub(super) fn arena_pages(&self) -> NonNull<ArenaPages> {
        self.arena_pages
    }
}

fn page_full_size_from_base(
    page_raw: *const Page,
    base: Option<OsMemPtr>,
    os_size: usize,
) -> ReservedBytes {
    let Some(base) = base else {
        return ReservedBytes::new(0);
    };
    let base_addr = base.as_ptr().addr();
    let page_addr = page_raw.addr();
    alloc_debug_assert!(base_addr <= page_addr);
    let Some(presize) = page_addr.checked_sub(base_addr) else {
        return ReservedBytes::new(0);
    };
    alloc_debug_assert!(os_size >= presize);
    ReservedBytes::new(os_size.saturating_sub(presize))
}

impl PagePtr {
    pub(super) unsafe fn full_size(self) -> ReservedBytes {
        let page_raw = self.as_ptr();
        let memid = unsafe { self.memid() };
        match memid {
            MemId::Arena { range, .. } => {
                ReservedBytes::new(range.count_usize() * ARENA_SLICE_SIZE)
            }
            MemId::Os { base, size, .. } => page_full_size_from_base(page_raw, base, size.get()),
            #[cfg(any(test, rimalloc_pal = "hooks"))]
            MemId::External { base, size, .. } => {
                page_full_size_from_base(page_raw, base, size.get())
            }
            _ => ReservedBytes::new(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Cache line 0 of the 64 KiB-aligned arena header stays immutable after
    /// initialization; the mutable `purge_expire` sits alone on cache line 1.
    #[test]
    fn arena_header_isolates_mutable_purge_expire() {
        use core::mem::offset_of;
        assert!(offset_of!(Arena, numa_node) < 64);
        assert_eq!(offset_of!(Arena, purge_expire), 64);
    }
    use crate::allocator::arena::Arena;
    use crate::allocator::heap::HeapMeta;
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
            let arena_ptr = ArenaPtr::new_unchecked(arena_raw);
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
            assert!(PageArenaMembership::from_page(page_ptr).is_none());

            page_ptr.set_memid(arena_memid);
            assert!(PageArenaMembership::from_page(page_ptr).is_none());

            HeapPtr::new_unchecked(heap_raw)
                .arena_pages_slot(crate::allocator::scalar::ArenaIndex::new(0).unwrap())
                .store(arena_pages_raw, Ordering::Release);
            assert!(PageArenaMembership::from_page(page_ptr).is_none());

            assert!(Bitmap::from_raw(bitmap_raw).set_bit(5));
            let membership = PageArenaMembership::from_page(page_ptr)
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
