//! Page map management.

use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

use crate::allocator::arena::ARENA_SLICE_SIZE;
use crate::allocator::arena::{ARENA_SLICE_SHIFT, slices_for_size};
use crate::allocator::config::PAGE_ALIGN;
use crate::allocator::config::{KIB, MAX_VA_BITS};
#[cfg(rimalloc_os_process)]
use crate::allocator::heap::SubprocPtr;
use crate::allocator::memid::MemId;
use crate::allocator::options::{OptionId, error_message, warning_message};
use crate::allocator::os::os_has_overcommit;
use crate::allocator::os::{os_alloc_aligned, os_free_with_commit, os_zalloc};
use crate::allocator::os::{os_commit, os_virtual_address_bits};
use crate::allocator::page::LARGE_PAGE_SIZE;
use crate::allocator::page::Page;
use crate::allocator::page::PagePtr;
use crate::allocator::ptr::ptr_is_aligned;
use crate::allocator::scalar::PageMapSubIndex;
use crate::allocator::scalar::{DiagnosticError, PageMapIndex, SliceCount};
use crate::internal::atomic::AllocMutex;
use crate::internal::bitmap::BFIELD_BITS;
use crate::internal::{align_up, alloc_debug_assert};

/// # Safety
///
/// `p` may be null or arbitrary. The page map must be initialized and not
/// concurrently destroyed while this lookup runs.
#[inline(always)]
pub(crate) unsafe fn lookup_registered_page<T>(p: *const T) -> Option<PagePtr> {
    if p.is_null() {
        return None;
    }
    let location = PageMapLocation::from_ptr(p)?;
    let idx = location.index();
    let sub_idx = location.sub_index();
    // Acquire on `PAGE_MAP_COMMIT` synchronizes with `page_map_init`'s
    // Release store after `PAGE_MAP`, `PAGE_MAP_COUNT`, and `sub0` have
    // all been initialized and frozen for the lifetime of the page map.
    if !page_map_commit_status(idx).is_committed() {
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
    PagePtr::new(unsafe { page_map_load_slot(sub, sub_idx) })
}

/// # Safety
///
/// `p` may be null or arbitrary. The page map must be initialized and not
/// concurrently destroyed while this lookup runs.
pub(crate) unsafe fn is_in_heap_region<T>(p: *const T) -> bool {
    unsafe { lookup_registered_page(p) }.is_some()
}

pub(crate) use crate::allocator::config::{
    PAGE_MAP_MAX_COUNT, PAGE_MAP_SUB_COUNT, PAGE_MAP_SUB_SHIFT,
};

pub(crate) type SubmapSlot = AtomicPtr<Page>;
pub(crate) type Submap = *mut SubmapSlot;
pub(crate) type TopSlot = AtomicPtr<SubmapSlot>;

/// Typed page-map coordinates derived from an arbitrary address without
/// dereferencing it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct PageMapLocation {
    index: PageMapIndex,
    sub_index: PageMapSubIndex,
}

impl PageMapLocation {
    #[inline(always)]
    pub(crate) fn from_ptr<T>(ptr: *const T) -> Option<Self> {
        let addr = ptr.addr();
        if crate::pal::HAS_ADDRESS_BASE {
            Self::from_based_addr(addr, crate::pal::address_base(), crate::pal::address_span())
        } else {
            Self::from_offset(addr)
        }
    }

    /// The location of `addr` in a map that covers `span` bytes from `base`.
    /// Anything outside, the null pointer included, has none.
    #[inline(always)]
    fn from_based_addr(addr: usize, base: usize, span: usize) -> Option<Self> {
        let offset = addr.wrapping_sub(base);
        if offset >= span {
            return None;
        }
        Self::from_offset(offset)
    }

    /// The location `offset` bytes above the start of the map.
    #[inline(always)]
    fn from_offset(offset: usize) -> Option<Self> {
        let slice = offset >> ARENA_SLICE_SHIFT;
        let index = super::scalar::PageMapIndex::new(slice / PAGE_MAP_SUB_COUNT)?;
        let sub_index = PageMapSubIndex::new(slice % PAGE_MAP_SUB_COUNT)?;
        Some(Self { index, sub_index })
    }

    #[inline(always)]
    pub(crate) const fn index(self) -> PageMapIndex {
        self.index
    }

    #[inline(always)]
    pub(crate) const fn sub_index(self) -> PageMapSubIndex {
        self.sub_index
    }
}

/// # Safety
/// The page map must be initialized and remain live for the returned load.
#[inline]
pub(crate) unsafe fn page_map_submap_at(idx: crate::allocator::scalar::PageMapIndex) -> Submap {
    unsafe { (*page_map_base().add(idx.get())).load(Ordering::Acquire) }
}

/// # Safety
/// `sub` must be a non-null published submap whose slot at `sub_idx` is live.
#[inline(always)]
pub(crate) unsafe fn page_map_load_slot(
    sub: Submap,
    sub_idx: crate::allocator::scalar::PageMapSubIndex,
) -> *mut Page {
    unsafe { (*sub.add(sub_idx.get())).load(Ordering::Acquire) }
}

/// # Safety
/// `p` must be null (after page-map initialization is visible to this thread)
/// or a live pointer allocated by this allocator whose page-map entries
/// (`PAGE_MAP`, top-level submap slot, and submap entry) already happen-before
/// this lookup via allocation and program hand-off.
#[inline(always)]
pub(crate) unsafe fn lookup_page_unchecked<T>(p: *const T) -> Option<PagePtr> {
    unsafe {
        let location = PageMapLocation::from_ptr(p).unwrap_unchecked();
        // SAFETY: valid-pointer lookups are already ordered after
        // `page_map_init`, `page_map_ensure_submap_at`, and
        // `page_map_register` via allocation + hand-off (`free_resolves` /
        // `userView` in the Lean model), and none of the three slots is
        // mutated again until after `p` is freed. Arbitrary-pointer callers
        // without hand-off must use `lookup_registered_page` (`Acquire`).
        let base = PAGE_MAP.load(Ordering::Relaxed);
        let sub = (*base.add(location.index().get())).load(Ordering::Relaxed);
        PagePtr::new((*sub.add(location.sub_index().get())).load(Ordering::Relaxed))
    }
}

/// # Safety
/// `p` must be null or a pointer allocated by this allocator.
#[inline]
pub(crate) unsafe fn lookup_page<T>(p: *const T) -> Option<PagePtr> {
    unsafe {
        alloc_debug_assert!(p.is_null() || is_in_heap_region(p));
        if crate::internal::DEBUG_MODE
            || crate::internal::SECURE_MODE
            || crate::pal::HAS_FOREIGN_POINTERS
        {
            lookup_registered_page(p)
        } else {
            lookup_page_unchecked(p)
        }
    }
}

pub const PAGE_MAP_SUB_SIZE: usize = PAGE_MAP_SUB_COUNT * core::mem::size_of::<*mut Page>();
const PAGE_MAP_ENTRIES_PER_CBIT: usize = if PAGE_MAP_MAX_COUNT < BFIELD_BITS {
    1
} else {
    PAGE_MAP_MAX_COUNT / BFIELD_BITS
};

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

    #[inline(always)]
    unsafe fn store_release(&self, index: PageMapSubIndex, page: Option<PagePtr>) {
        let raw = page.map_or(ptr::null_mut(), PagePtr::as_ptr);
        // SAFETY: submap slots are read concurrently without a lock by
        // `lookup_registered_page`.
        unsafe { (*self.slot_ptr(index).as_ptr()).store(raw, Ordering::Release) };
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
    fn from_index_and_word(idx: crate::allocator::scalar::PageMapIndex, commit: usize) -> Self {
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
        self.bit_index * PAGE_MAP_ENTRIES_PER_CBIT * core::mem::size_of::<Submap>()
    }
}

pub(crate) static PAGE_MAP: AtomicPtr<TopSlot> = AtomicPtr::new(ptr::null_mut());

/// # Safety
///
/// The page map must be initialized before callers dereference the returned
/// base pointer. Concurrent teardown must be excluded by allocator lifecycle.
#[inline(always)]
pub(crate) unsafe fn page_map_base() -> *mut TopSlot {
    PAGE_MAP.load(Ordering::Acquire)
}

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
fn report_page_map_commit_failure() {
    warning_message(format_args!(
        "unable to commit the allocation page-map on-demand\n"
    ));
}

type PageMapGetIndex = (
    crate::allocator::scalar::PageMapIndex,
    crate::allocator::scalar::PageMapSubIndex,
    SliceCount,
);

/// # Safety
/// `page` must identify live initialized page metadata whose allocation area, slice start, size, and
/// backing remain readable and stable through coordinate derivation. Its area and slice start must
/// belong to the same allocation with the area start no earlier than the slice start. Concurrent
/// page-map teardown, page metadata relink, or backing release must be excluded.
unsafe fn page_map_slice_range(page: PagePtr) -> Option<PageMapGetIndex> {
    // SAFETY: `PagePtr` proves live initialized page metadata for the
    // registered block-area range.
    let area = unsafe { page.area()? };
    let page_start = area.start();
    let mut page_size = area.byte_len();
    if page_size > LARGE_PAGE_SIZE {
        page_size = LARGE_PAGE_SIZE - ARENA_SLICE_SIZE;
    }
    let first_slice_offset = page_start.as_ptr().addr() % ARENA_SLICE_SIZE;
    let covered = first_slice_offset.checked_add(page_size)?;
    let slice_count = SliceCount::from_usize(slices_for_size(covered))?;
    let location = PageMapLocation::from_ptr(page_start.as_ptr())?;
    Some((location.index(), location.sub_index(), slice_count))
}

#[inline]
fn page_map_commit_status(idx: crate::allocator::scalar::PageMapIndex) -> PageMapCommitStatus {
    let commit = PAGE_MAP_COMMIT.load(Ordering::Acquire);
    PageMapCommitStatus::from_index_and_word(idx, commit)
}

/// # Safety
/// The process-global page map must be initialized and remain live. `idx` must
/// be below the active runtime page-map count. Concurrent unsafe destruction
/// must be excluded.
unsafe fn page_map_ensure_committed(idx: crate::allocator::scalar::PageMapIndex) -> bool {
    let commit = page_map_commit_status(idx);
    if !commit.is_committed() {
        let _guard = PAGE_MAP_META.lock();
        let commit = page_map_commit_status(idx);
        if !commit.is_committed() {
            let base = PAGE_MAP.load(Ordering::Acquire);
            let start = unsafe { base.cast::<u8>().add(commit.byte_offset()) };
            if unsafe {
                os_commit(
                    start,
                    PAGE_MAP_ENTRIES_PER_CBIT * core::mem::size_of::<Submap>(),
                )
            }
            .is_err()
            {
                drop(_guard);
                report_page_map_commit_failure();
                return false;
            }
            PAGE_MAP_COMMIT.fetch_or(commit.mask(), Ordering::AcqRel);
        }
    }
    true
}

/// The number of address bits the page map covers.
fn page_map_address_bits() -> usize {
    // A platform with an address base fixes the mapped span itself.
    let mut vbits = if crate::pal::HAS_ADDRESS_BASE {
        0
    } else {
        OptionId::MaxVaBits.get_clamp(0, MAX_VA_BITS as i64) as usize
    };
    if vbits == 0 {
        vbits = os_virtual_address_bits().min(MAX_VA_BITS);
    }
    vbits.max(PAGE_MAP_SUB_SHIFT + ARENA_SLICE_SHIFT)
}

/// The size of the page map's top level for `vbits` address bits.
fn page_map_top_level_size(vbits: usize) -> usize {
    let count = 1usize << (vbits - PAGE_MAP_SUB_SHIFT - ARENA_SLICE_SHIFT);
    align_up(
        count * core::mem::size_of::<Submap>(),
        crate::allocator::os::os_page_size_typed().get(),
    )
}

/// An upper bound on the memory the page map requests from the platform to
/// cover a range of `len` bytes: the map itself while it does not exist, and
/// a submap for each top-level entry the range can touch.
///
/// # Safety
///
/// The platform's memory configuration must be initialized.
#[cfg(rimalloc_pal = "hooks")]
pub(crate) fn page_map_reserve_bound(len: usize) -> usize {
    let os_page_size = crate::allocator::os::os_page_size_typed().get();
    // Each request is rounded as the platform layer rounds it, and may start
    // on the next page boundary.
    let request = |size: usize| {
        align_up(
            crate::allocator::os::os_round_up_alloc_size(size),
            os_page_size,
        )
    };
    let top = if PAGE_MAP.load(Ordering::Acquire).is_null() {
        request(page_map_top_level_size(page_map_address_bits()) + PAGE_MAP_SUB_SIZE)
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
pub(crate) unsafe fn page_map_init() -> bool {
    // Serialize one-time initialization (including lazy retries after a
    // transient init failure) so writers never race on `PAGE_MAP_COUNT`,
    // `PAGE_MAP`, or `PAGE_MAP_COMMIT`.
    let mut meta = PAGE_MAP_META.lock();
    if PAGE_MAP_COMMIT.load(Ordering::Acquire) != 0 {
        return true;
    }

    let vbits = page_map_address_bits();
    let count = 1usize << (vbits - PAGE_MAP_SUB_SHIFT - ARENA_SLICE_SHIFT);
    alloc_debug_assert!(count <= PAGE_MAP_MAX_COUNT);

    let page_map_size = page_map_top_level_size(vbits);
    let submap_size = PAGE_MAP_SUB_SIZE;
    let reserve_size = page_map_size + submap_size;
    let commit =
        page_map_size <= 64 * KIB || OptionId::PageMapCommit.is_enabled() || os_has_overcommit();

    let Some(alloc) = (unsafe { os_alloc_aligned(reserve_size, 1, commit, true) }) else {
        drop(meta);
        error_message(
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
            crate::pal::memset_fast(base.cast::<u8>(), 0, page_map_size);
        }
    }

    let sub0 = unsafe { base.cast::<u8>().add(page_map_size) }.cast::<SubmapSlot>();
    if !memid.initially_committed() && unsafe { os_commit(sub0.cast::<u8>(), submap_size) }.is_err()
    {
        unsafe { os_free_with_commit(base.cast::<u8>(), reserve_size, false, memid, None) };
        drop(meta);
        report_page_map_commit_failure();
        return false;
    }
    if !memid.initially_zero() {
        unsafe { crate::pal::memset_fast(sub0.cast::<u8>(), 0, submap_size) };
    }

    let zero_index = unsafe { crate::allocator::scalar::PageMapIndex::new_unchecked(0) };
    let zero_commit = PageMapCommitStatus::from_index_and_word(zero_index, 0);
    let initial_commit_mask = if memid.initially_committed() {
        usize::MAX
    } else {
        if unsafe {
            os_commit(
                base.cast::<u8>(),
                PAGE_MAP_ENTRIES_PER_CBIT * core::mem::size_of::<Submap>(),
            )
        }
        .is_err()
        {
            crate::allocator::init::subproc_stats()
                .committed
                .decrease(submap_size);
            unsafe {
                os_free_with_commit(base.cast::<u8>(), reserve_size, false, memid, None);
            }
            drop(meta);
            report_page_map_commit_failure();
            return false;
        }
        zero_commit.mask()
    };

    unsafe {
        (*base.add(0)).store(sub0, Ordering::Relaxed);
    }
    meta.memid = memid;
    PAGE_MAP_COUNT.store(count, Ordering::Release);
    PAGE_MAP.store(base, Ordering::Release);
    PAGE_MAP_COMMIT.store(initial_commit_mask, Ordering::Release);
    drop(meta);

    alloc_debug_assert!(
        unsafe { crate::allocator::page_map::lookup_page(ptr::null::<u8>()) }.is_none()
    );
    true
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
#[cfg(rimalloc_pal = "hooks")]
pub(crate) unsafe fn page_map_ensure_range(start: *const u8, len: usize) -> bool {
    if len == 0 {
        return true;
    }
    if PAGE_MAP_COMMIT.load(Ordering::Acquire) == 0 && !unsafe { page_map_init() } {
        return false;
    }
    let (Some(first), Some(last)) = (
        PageMapLocation::from_ptr(start),
        PageMapLocation::from_ptr(start.wrapping_byte_add(len - 1)),
    ) else {
        return false;
    };
    for idx in first.index().get()..=last.index().get() {
        if idx >= PAGE_MAP_COUNT.load(Ordering::Acquire) {
            return false;
        }
        let Some(idx) = crate::allocator::scalar::PageMapIndex::new(idx) else {
            return false;
        };
        if unsafe { page_map_ensure_submap_at(idx) }.is_none() {
            return false;
        }
    }
    true
}

/// # Safety
///
/// `subproc` must point to the live sub-process owning the page-map memory.
/// No concurrent page-map users may remain.
#[cfg(rimalloc_os_process)]
#[inline(never)]
pub(crate) unsafe fn page_map_destroy(subproc: SubprocPtr) {
    let base = PAGE_MAP.load(Ordering::Acquire);
    alloc_debug_assert!(!base.is_null());
    if base.is_null() {
        return;
    }

    let mut meta = PAGE_MAP_META.lock();
    let count = PAGE_MAP_COUNT.load(Ordering::Acquire);
    for idx in 1..count {
        let Some(map_idx) = crate::allocator::scalar::PageMapIndex::new(idx) else {
            alloc_debug_assert!(false);
            continue;
        };
        if page_map_commit_status(map_idx).is_committed() {
            let sub = unsafe { page_map_submap_at(map_idx) };
            if !sub.is_null() {
                let memid = MemId::os(
                    crate::allocator::ptr::OsMemPtr::new(sub.cast::<u8>()),
                    crate::allocator::memid::ReservedBytes::new(PAGE_MAP_SUB_SIZE),
                    crate::allocator::memid::InitiallyCommitted(true),
                    crate::allocator::memid::InitiallyZero(false),
                    crate::allocator::memid::Pinned(false),
                );
                unsafe {
                    os_free_with_commit(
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
        #[cfg(any(test, rimalloc_pal = "hooks"))]
        MemId::External { size, .. } => size.get(),
        _ => {
            alloc_debug_assert!(false);
            0
        }
    };
    let commit_mask = PAGE_MAP_COMMIT.swap(0, Ordering::AcqRel);
    PAGE_MAP.store(ptr::null_mut(), Ordering::Release);
    PAGE_MAP_COUNT.store(0, Ordering::Release);
    meta.memid = MemId::none();
    drop(meta);
    if memid.initially_committed() {
        unsafe {
            os_free_with_commit(base.cast::<u8>(), size, true, memid, Some(subproc));
        }
    } else {
        let chunk_bytes = PAGE_MAP_ENTRIES_PER_CBIT * core::mem::size_of::<Submap>();
        let top_committed = (commit_mask.count_ones() as usize)
            .saturating_mul(chunk_bytes)
            .min(size.saturating_sub(PAGE_MAP_SUB_SIZE));
        unsafe {
            (*subproc.as_ptr())
                .stats
                .committed
                .decrease(PAGE_MAP_SUB_SIZE + top_committed);
            os_free_with_commit(base.cast::<u8>(), size, false, memid, Some(subproc));
        }
    }
}

/// # Safety
///
/// The process-global page map and growth lock must be initialized and remain
/// live. Concurrent unsafe page-map destruction must be excluded, and the
/// returned witness must not outlive its backing page-map allocation.
unsafe fn page_map_ensure_submap_at(
    idx: crate::allocator::scalar::PageMapIndex,
) -> Option<PublishedSubmap> {
    if !unsafe { page_map_ensure_committed(idx) } {
        return None;
    }
    if let Some(submap) = unsafe { PublishedSubmap::from_raw(page_map_submap_at(idx)) } {
        return Some(submap);
    }
    let guard = PAGE_MAP_META.lock();
    let base = PAGE_MAP.load(Ordering::Acquire);
    let slot = unsafe { &*base.add(idx.get()) };
    if let Some(existing) = unsafe { PublishedSubmap::from_raw(slot.load(Ordering::Acquire)) } {
        return Some(existing);
    }
    let Some(alloc) = (unsafe { os_zalloc(PAGE_MAP_SUB_SIZE) }) else {
        drop(guard);
        warning_message(format_args!(
            "internal error: unable to extend the page map\n"
        ));
        return None;
    };
    let new_sub = alloc.ptr.as_ptr().cast::<SubmapSlot>();
    // SAFETY: `PAGE_MAP_META` serializes every write to top-level slots, and
    // the checked load above observed null; Release publishes the zeroed submap
    // to lock-free readers.
    slot.store(new_sub, Ordering::Release);
    unsafe { PublishedSubmap::from_raw(new_sub) }
}

unsafe fn page_map_write_range(
    page: Option<PagePtr>,
    mut idx: crate::allocator::scalar::PageMapIndex,
    mut sub_idx: crate::allocator::scalar::PageMapSubIndex,
    slice_count: crate::allocator::scalar::SliceCount,
) -> bool {
    let mut slice_count = slice_count.get() as usize;
    while slice_count > 0 {
        if idx.get() >= PAGE_MAP_COUNT.load(Ordering::Acquire) {
            alloc_debug_assert!(false);
            return false;
        }
        // SAFETY: typed top-level index bounds submap commit/allocation before
        // publishing or clearing entries, with lifecycle teardown excluded by the caller.
        let Some(sub) = (unsafe { page_map_ensure_submap_at(idx) }) else {
            return false;
        };
        let start = sub_idx.get();
        let len = slice_count.min(PAGE_MAP_SUB_COUNT - start);
        for s in start..start + len {
            // SAFETY: `start + len <= PAGE_MAP_SUB_COUNT`, so `s` is in bounds.
            let slot = unsafe { crate::allocator::scalar::PageMapSubIndex::new_unchecked(s) };
            unsafe { sub.store_release(slot, page) };
        }
        slice_count -= len;
        if slice_count > 0 {
            let Some(next_idx) = crate::allocator::scalar::PageMapIndex::new(idx.get() + 1) else {
                alloc_debug_assert!(false);
                return false;
            };
            idx = next_idx;
            sub_idx = unsafe { crate::allocator::scalar::PageMapSubIndex::new_unchecked(0) };
        }
    }
    true
}

impl PagePtr {
    /// # Safety
    ///
    /// `self` must point to a live page whose page area and slice metadata are
    /// initialized and stable for registration.
    #[inline(never)]
    pub(crate) unsafe fn register_in_page_map(self) -> bool {
        alloc_debug_assert!(unsafe { ptr_is_aligned(self.slice_start(), PAGE_ALIGN) });
        if PAGE_MAP_COMMIT.load(Ordering::Acquire) == 0 && !unsafe { page_map_init() } {
            return false;
        }
        alloc_debug_assert!(!PAGE_MAP.load(Ordering::Acquire).is_null());
        let Some((idx, sub_idx, slice_count)) = (unsafe { page_map_slice_range(self) }) else {
            alloc_debug_assert!(false);
            return false;
        };
        if !unsafe { page_map_write_range(Some(self), idx, sub_idx, slice_count) } {
            unsafe { page_map_write_range(None, idx, sub_idx, slice_count) };
            return false;
        }
        true
    }

    /// # Safety
    ///
    /// `self` must point to a previously registered live page whose slice metadata
    /// remains valid for unregistering.
    #[inline(never)]
    pub(crate) unsafe fn unregister_from_page_map(self) {
        let base = PAGE_MAP.load(Ordering::Acquire);
        alloc_debug_assert!(!base.is_null());
        alloc_debug_assert!(unsafe { ptr_is_aligned(self.slice_start(), PAGE_ALIGN) });
        if base.is_null() {
            return;
        }
        let Some((idx, sub_idx, slice_count)) = (unsafe { page_map_slice_range(self) }) else {
            alloc_debug_assert!(false);
            return;
        };
        unsafe { page_map_write_range(None, idx, sub_idx, slice_count) };
    }
}

/// A count that grows by exactly the bytes the page map commits as it covers
/// new address ranges: chunks of the top-level table and new submaps. That
/// memory is kept for the process lifetime, so a test comparing committed
/// bytes before and after an allocation subtracts this growth.
#[cfg(all(test, feature = "std", not(miri)))]
pub(crate) fn page_map_committed_bytes() -> usize {
    let chunk_bytes = PAGE_MAP_ENTRIES_PER_CBIT * core::mem::size_of::<Submap>();
    let mut bytes = PAGE_MAP_COMMIT.load(Ordering::Acquire).count_ones() as usize * chunk_bytes;
    for index in 0..PAGE_MAP_COUNT.load(Ordering::Acquire) {
        let Some(idx) = crate::allocator::scalar::PageMapIndex::new(index) else {
            break;
        };
        // SAFETY: a committed top-level entry below the runtime count is
        // readable; the process-lifetime page map is never torn down here.
        if page_map_commit_status(idx).is_committed()
            && !unsafe { page_map_submap_at(idx) }.is_null()
        {
            bytes += PAGE_MAP_SUB_SIZE;
        }
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::allocator::scalar::PageMapIndex;
    use core::mem::size_of;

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
            // SAFETY: `lookup_registered_page` must safely reject null,
            // uninitialized, uncommitted, or out-of-range pointers.
            unsafe {
                assert!(lookup_registered_page(p).is_none());
            }
        }
        for _ in 0..64 {
            let raw = rng.r#gen::<usize>();
            let p = ptr::without_provenance::<u8>(raw);
            // SAFETY: arbitrary address lookup must not dereference null or OOB.
            let _ = unsafe { lookup_registered_page(p) };
        }
    }

    /// Regression property: `page_map_slice_range` must cover `[page_start, page_start + page_size)`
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
            // SAFETY: synthetic page metadata stays live on the stack; `page_map_slice_range`
            // reads only `start`, `block_size`, and `reserved` without dereferencing `start`.
            let (idx, sub_idx, slice_count) = unsafe {
                ptr::addr_of_mut!((*raw).start)
                    .write(ptr::without_provenance_mut::<u8>(page_start_addr));
                ptr::addr_of_mut!((*raw).block_size).write(block_size);
                ptr::addr_of_mut!((*raw).reserved).write(reserved);
                page_map_slice_range(PagePtr::new_unchecked(raw)).expect("valid page map coords")
            };

            let registered_first_slice = (idx.get() << PAGE_MAP_SUB_SHIFT) + sub_idx.get();
            let registered_end_slice = registered_first_slice + (slice_count.get() as usize);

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
        let slice_size = 1usize << crate::allocator::arena::ARENA_SLICE_SHIFT;
        let zero =
            PageMapLocation::from_ptr(core::ptr::null::<u8>()).expect("null slot is representable");
        assert_eq!(zero.index().get(), 0);
        assert_eq!(zero.sub_index().get(), 0);

        let before_edge =
            PageMapLocation::from_ptr(core::ptr::without_provenance::<u8>(slice_size - 1))
                .expect("last byte of zero slice is representable");
        assert_eq!(before_edge.index().get(), 0);
        assert_eq!(before_edge.sub_index().get(), 0);

        let at_edge = PageMapLocation::from_ptr(core::ptr::without_provenance::<u8>(slice_size))
            .expect("first byte of next slice is representable");
        {
            assert_eq!(at_edge.index().get(), 0);
            assert_eq!(at_edge.sub_index().get(), 1);
        }
    }

    #[test]
    fn page_map_location_handles_submap_rollover_and_domain_end() {
        let slice_shift = crate::allocator::arena::ARENA_SLICE_SHIFT;
        let last_sub_slice = crate::allocator::page_map::PAGE_MAP_SUB_COUNT - 1;
        let before_rollover = PageMapLocation::from_ptr(core::ptr::without_provenance::<u8>(
            last_sub_slice << slice_shift,
        ))
        .expect("last submap slot is representable");
        assert_eq!(before_rollover.index().get(), 0);
        assert_eq!(before_rollover.sub_index().get(), last_sub_slice);

        let rollover = PageMapLocation::from_ptr(core::ptr::without_provenance::<u8>(
            crate::allocator::page_map::PAGE_MAP_SUB_COUNT << slice_shift,
        ))
        .expect("first slot in the next submap is representable");
        assert_eq!(rollover.index().get(), 1);
        assert_eq!(rollover.sub_index().get(), 0);

        let total_slices = crate::allocator::page_map::PAGE_MAP_MAX_COUNT
            * crate::allocator::page_map::PAGE_MAP_SUB_COUNT;
        let max_valid = PageMapLocation::from_ptr(core::ptr::without_provenance::<u8>(
            (total_slices - 1) << slice_shift,
        ))
        .expect("final page-map slot is representable");
        assert_eq!(
            max_valid.index().get(),
            crate::allocator::page_map::PAGE_MAP_MAX_COUNT - 1
        );
        assert_eq!(
            max_valid.sub_index().get(),
            crate::allocator::page_map::PAGE_MAP_SUB_COUNT - 1
        );
        assert!(
            PageMapLocation::from_ptr(core::ptr::without_provenance::<u8>(
                total_slices << slice_shift
            ))
            .is_none()
        );
        assert!(
            PageMapLocation::from_ptr(core::ptr::without_provenance::<u8>(usize::MAX)).is_none()
        );
    }

    /// A map based in the higher half covers exactly its span: canonical kernel
    /// addresses index from zero, and the null pointer, user addresses and
    /// everything past the span have no location.
    #[test]
    fn page_map_location_rebases_higher_half_addresses() {
        const BASE: usize = 0xffff_8000_0000_0000;
        const SPAN: usize = 1 << 30;
        let slice = 1usize << crate::allocator::arena::ARENA_SLICE_SHIFT;
        let sub_count = crate::allocator::page_map::PAGE_MAP_SUB_COUNT;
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
        assert_eq!(
            at(BASE + SPAN - 1),
            Some((0, crate::allocator::page_map::PAGE_MAP_SUB_COUNT - 1))
        );
        assert_eq!(at(BASE + SPAN), None);
        assert_eq!(at(BASE - 1), None);
        assert_eq!(at(0), None);
    }
}
