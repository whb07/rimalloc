//! Page map management.

use core::ffi::c_void;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

use crate::allocator::arena::MI_ARENA_SLICE_SIZE;
use crate::allocator::arena::{MI_ARENA_SLICE_SHIFT, mi_slice_count_of_size};
use crate::allocator::options::{
    _mi_error_message_fmt, _mi_warning_message_fmt, OptionId, option_get_clamp, option_is_enabled,
};
use crate::allocator::os::{_mi_os_alloc_aligned, _mi_os_free_ex, _mi_os_zalloc};
use crate::allocator::os::{_mi_os_commit, _mi_os_virtual_address_bits};
use crate::allocator::os::{_mi_os_free, _mi_os_has_overcommit};
use crate::allocator::page::MI_LARGE_PAGE_SIZE;
use crate::allocator::page::mi_page_slice_start;
use crate::internal::_mi_align_up;
use crate::internal::atomic::AllocMutex;
use crate::internal::bitmap::BFIELD_BITS;
use crate::types::PageMapSubIndex;
#[cfg(mi_os_process)]
use crate::types::Subproc;
use crate::types::ptr_is_aligned;
use crate::types::{DiagnosticError, MemId, PageMapLocation, PagePtr, SliceCount};
use crate::types::{MI_KIB, MI_MAX_VABITS};
use crate::types::{MI_PAGE_ALIGN, Page};

/// # Safety
///
/// `p` may be null or arbitrary. The page map must be initialized and not
/// concurrently destroyed while this lookup runs.
#[inline(always)]
pub(crate) unsafe fn _mi_safe_ptr_page_registered(p: *const c_void) -> Option<PagePtr> {
    if p.is_null() {
        return None;
    }
    let location = PageMapLocation::from_ptr(p)?;
    let idx = location.index();
    let sub_idx = location.sub_index();
    // Acquire on `PAGE_MAP_COMMIT` synchronizes with `_mi_page_map_init`'s
    // Release store after `PAGE_MAP`, `PAGE_MAP_COUNT`, and `sub0` have
    // all been initialized and frozen for the lifetime of the page map.
    if !mi_page_map_commit_status(idx).is_committed() {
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
    PagePtr::new(unsafe { _mi_page_map_sub_load(sub, sub_idx) })
}

/// # Safety
///
/// `p` may be null or arbitrary. The page map must be initialized and not
/// concurrently destroyed while this lookup runs.
pub(crate) unsafe fn mi_is_in_heap_region(p: *const c_void) -> bool {
    unsafe { _mi_safe_ptr_page_registered(p) }.is_some()
}

pub(crate) const MI_PAGE_MAP_SUB_SHIFT: usize = 13;
pub(crate) const MI_PAGE_MAP_SUB_COUNT: usize = 1usize << MI_PAGE_MAP_SUB_SHIFT;
pub(crate) const MI_PAGE_MAP_SHIFT: usize =
    MI_MAX_VABITS - MI_PAGE_MAP_SUB_SHIFT - crate::allocator::arena::MI_ARENA_SLICE_SHIFT;
pub(crate) const MI_PAGE_MAP_COUNT: usize = 1usize << MI_PAGE_MAP_SHIFT;

pub(crate) type SubmapSlot = AtomicPtr<Page>;
pub(crate) type Submap = *mut SubmapSlot;
pub(crate) type TopSlot = AtomicPtr<SubmapSlot>;

/// # Safety
/// The page map must be initialized and remain live for the returned load.
#[inline]
pub(crate) unsafe fn _mi_page_map_at(idx: crate::types::PageMapIndex) -> Submap {
    unsafe { (*_mi_page_map_base().add(idx.get())).load(Ordering::Acquire) }
}

/// # Safety
/// `sub` must be a non-null published submap whose slot at `sub_idx` is live.
#[inline(always)]
pub(crate) unsafe fn _mi_page_map_sub_load(
    sub: Submap,
    sub_idx: crate::types::PageMapSubIndex,
) -> *mut Page {
    unsafe { (*sub.add(sub_idx.get())).load(Ordering::Acquire) }
}

/// # Safety
/// `p` must be null (after page-map initialization is visible to this thread)
/// or a live pointer allocated by this allocator whose page-map entries
/// (`PAGE_MAP`, top-level submap slot, and submap entry) already happen-before
/// this lookup via allocation and program hand-off.
#[inline(always)]
pub(crate) unsafe fn _mi_unchecked_ptr_page(p: *const c_void) -> *mut Page {
    unsafe {
        let location = PageMapLocation::from_ptr(p).unwrap_unchecked();
        // SAFETY: valid-pointer lookups are already ordered after
        // `_mi_page_map_init`, `mi_page_map_ensure_submap_at`, and
        // `_mi_page_map_register` via allocation + hand-off (`free_resolves` /
        // `userView` in the Lean model), and none of the three slots is
        // mutated again until after `p` is freed. Arbitrary-pointer callers
        // without hand-off must use `_mi_safe_ptr_page_registered` (`Acquire`).
        let base = PAGE_MAP.load(Ordering::Relaxed);
        let sub = (*base.add(location.index().get())).load(Ordering::Relaxed);
        (*sub.add(location.sub_index().get())).load(Ordering::Relaxed)
    }
}

/// # Safety
/// `p` may be null or arbitrary. Concurrent unsafe page-map destruction must be
/// excluded while this lookup runs.
#[inline]
pub(crate) unsafe fn _mi_checked_ptr_page(p: *const c_void) -> *mut Page {
    unsafe { _mi_safe_ptr_page_registered(p) }
        .map(PagePtr::as_ptr)
        .unwrap_or(ptr::null_mut())
}

/// # Safety
/// `p` must be null or a pointer allocated by this allocator.
#[inline]
pub(crate) unsafe fn _mi_ptr_page(p: *const c_void) -> *mut Page {
    unsafe {
        crate::internal::mi_assert_internal!(p.is_null() || mi_is_in_heap_region(p));
        if crate::internal::MI_DEBUG
            || crate::internal::MI_SECURE
            || crate::pal::HAS_FOREIGN_POINTERS
        {
            _mi_checked_ptr_page(p)
        } else {
            _mi_unchecked_ptr_page(p)
        }
    }
}

pub const MI_PAGE_MAP_SUB_SIZE: usize = MI_PAGE_MAP_SUB_COUNT * core::mem::size_of::<*mut Page>();
const MI_PAGE_MAP_ENTRIES_PER_CBIT: usize = if MI_PAGE_MAP_COUNT < BFIELD_BITS {
    1
} else {
    MI_PAGE_MAP_COUNT / BFIELD_BITS
};

/// Non-owning witness for a published submap allocation. This type does not
/// extend the allocation lifetime or protect against allocator teardown.
#[repr(transparent)]
struct PublishedSubmap(NonNull<SubmapSlot>);

impl PublishedSubmap {
    /// # Safety
    ///
    /// If `submap` is non-null, it must address all `MI_PAGE_MAP_SUB_COUNT`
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
        // the typed index is strictly below `MI_PAGE_MAP_SUB_COUNT`.
        unsafe { NonNull::new_unchecked(self.0.as_ptr().add(index.get())) }
    }

    #[inline(always)]
    unsafe fn store_release(&self, index: PageMapSubIndex, page: *mut Page) {
        // SAFETY: submap slots are read concurrently without a lock by
        // `_mi_safe_ptr_page_registered` and `_mi_checked_ptr_page`.
        unsafe { (*self.slot_ptr(index).as_ptr()).store(page, Ordering::Release) };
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
    fn from_index_and_word(idx: crate::types::PageMapIndex, commit: usize) -> Self {
        let bit_index = idx.get() / MI_PAGE_MAP_ENTRIES_PER_CBIT;
        crate::internal::mi_assert_internal!(bit_index < BFIELD_BITS);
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
        self.bit_index * MI_PAGE_MAP_ENTRIES_PER_CBIT * core::mem::size_of::<Submap>()
    }
}

/// Non-owning snapshot of a committed top-level slot. This does not extend the
/// page-map allocation lifetime or protect against lifecycle teardown.
enum CommittedSubmapSlot {
    Empty,
    Published(PublishedSubmap),
}

impl CommittedSubmapSlot {
    /// # Safety
    /// If `submap` is non-null, it must be a published full-size submap that
    /// remains live while this snapshot is used. Concurrent teardown must be
    /// excluded. Null is accepted as an empty committed slot.
    #[inline(always)]
    unsafe fn from_raw(submap: Submap) -> Self {
        // SAFETY: the caller supplies the same conditional allocation and
        // lifecycle proof required by `PublishedSubmap::from_raw`.
        match unsafe { PublishedSubmap::from_raw(submap) } {
            Some(submap) => Self::Published(submap),
            None => Self::Empty,
        }
    }
}

pub(crate) static PAGE_MAP: AtomicPtr<TopSlot> = AtomicPtr::new(ptr::null_mut());

/// # Safety
///
/// The page map must be initialized before callers dereference the returned
/// base pointer. Concurrent teardown must be excluded by allocator lifecycle.
#[inline(always)]
pub(crate) unsafe fn _mi_page_map_base() -> *mut TopSlot {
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
fn mi_page_map_cannot_commit() {
    _mi_warning_message_fmt(format_args!(
        "unable to commit the allocation page-map on-demand\n"
    ));
}

type PageMapGetIndex = (
    crate::types::PageMapIndex,
    crate::types::PageMapSubIndex,
    SliceCount,
);

/// # Safety
/// `page` must identify live initialized page metadata whose allocation area, slice start, size, and
/// backing remain readable and stable through coordinate derivation. Its area and slice start must
/// belong to the same allocation with the area start no earlier than the slice start. Concurrent
/// page-map teardown, page metadata relink, or backing release must be excluded.
unsafe fn mi_page_map_get_idx(page: PagePtr) -> Option<PageMapGetIndex> {
    // SAFETY: `PagePtr` proves live initialized page metadata for the
    // registered block-area range.
    let area = unsafe { page.area()? };
    let page_start = area.start();
    let mut page_size = area.byte_len();
    if page_size > MI_LARGE_PAGE_SIZE {
        page_size = MI_LARGE_PAGE_SIZE - MI_ARENA_SLICE_SIZE;
    }
    let first_slice_offset = page_start.as_ptr().addr() % MI_ARENA_SLICE_SIZE;
    let covered = first_slice_offset.checked_add(page_size)?;
    let slice_count = SliceCount::from_usize(mi_slice_count_of_size(covered))?;
    let location = PageMapLocation::from_ptr(page_start.as_ptr().cast::<c_void>())?;
    Some((location.index(), location.sub_index(), slice_count))
}

#[inline]
fn mi_page_map_commit_status(idx: crate::types::PageMapIndex) -> PageMapCommitStatus {
    let commit = PAGE_MAP_COMMIT.load(Ordering::Acquire);
    PageMapCommitStatus::from_index_and_word(idx, commit)
}

/// # Safety
/// The process-global page map must be initialized and remain live. `idx` must
/// be below the active runtime page-map count. Concurrent unsafe destruction
/// must be excluded while the returned slot snapshot is used.
unsafe fn mi_page_map_ensure_committed(
    idx: crate::types::PageMapIndex,
) -> Option<CommittedSubmapSlot> {
    let commit = mi_page_map_commit_status(idx);
    if !commit.is_committed() {
        let _guard = PAGE_MAP_META.lock();
        let commit = mi_page_map_commit_status(idx);
        if !commit.is_committed() {
            let base = PAGE_MAP.load(Ordering::Acquire);
            let start = unsafe { base.cast::<u8>().add(commit.byte_offset()) };
            if unsafe {
                _mi_os_commit(
                    start.cast::<c_void>(),
                    MI_PAGE_MAP_ENTRIES_PER_CBIT * core::mem::size_of::<Submap>(),
                )
            }
            .is_err()
            {
                drop(_guard);
                mi_page_map_cannot_commit();
                return None;
            }
            PAGE_MAP_COMMIT.fetch_or(commit.mask(), Ordering::AcqRel);
        }
    }
    // SAFETY: the committed slot load through the audited accessor is null or
    // a published full-size submap, and the caller excludes concurrent
    // lifecycle teardown.
    Some(unsafe { CommittedSubmapSlot::from_raw(_mi_page_map_at(idx)) })
}

/// The number of address bits the page map covers.
fn mi_page_map_vbits() -> usize {
    // A platform with an address base fixes the mapped span itself.
    let mut vbits = if crate::pal::HAS_ADDRESS_BASE {
        0
    } else {
        option_get_clamp(OptionId::MaxVaBits, 0, MI_MAX_VABITS as i64) as usize
    };
    if vbits == 0 {
        vbits = _mi_os_virtual_address_bits().min(MI_MAX_VABITS);
    }
    vbits.max(MI_PAGE_MAP_SUB_SHIFT + MI_ARENA_SLICE_SHIFT)
}

/// The size of the page map's top level for `vbits` address bits.
fn mi_page_map_top_size(vbits: usize) -> usize {
    let count = 1usize << (vbits - MI_PAGE_MAP_SUB_SHIFT - MI_ARENA_SLICE_SHIFT);
    _mi_align_up(
        count * core::mem::size_of::<Submap>(),
        crate::allocator::os::_mi_os_page_size_typed().get(),
    )
}

/// An upper bound on the memory the page map requests from the platform to
/// cover a range of `len` bytes: the map itself while it does not exist, and
/// a submap for each top-level entry the range can touch.
///
/// # Safety
///
/// The platform's memory configuration must be initialized.
#[cfg(mi_pal = "hooks")]
pub(crate) fn _mi_page_map_reserve_bound(len: usize) -> usize {
    let os_page_size = crate::allocator::os::_mi_os_page_size_typed().get();
    // Each request is rounded as the platform layer rounds it, and may start
    // on the next page boundary.
    let request = |size: usize| {
        _mi_align_up(
            crate::allocator::os::_mi_os_good_alloc_size(size),
            os_page_size,
        )
    };
    let top = if PAGE_MAP.load(Ordering::Acquire).is_null() {
        request(mi_page_map_top_size(mi_page_map_vbits()) + MI_PAGE_MAP_SUB_SIZE)
    } else {
        0
    };
    // A range that is not aligned to an entry's span touches one entry more.
    let entries = (len.saturating_sub(1) >> (MI_PAGE_MAP_SUB_SHIFT + MI_ARENA_SLICE_SHIFT)) + 2;
    os_page_size
        .saturating_add(top)
        .saturating_add(entries.saturating_mul(request(MI_PAGE_MAP_SUB_SIZE)))
}

/// # Safety
///
/// Must be called during allocator initialization before concurrent page-map
/// use starts.
#[inline(never)]
pub(crate) unsafe fn _mi_page_map_init() -> bool {
    // Serialize one-time initialization (including lazy retries after a
    // transient init failure) so writers never race on `PAGE_MAP_COUNT`,
    // `PAGE_MAP`, or `PAGE_MAP_COMMIT`.
    let mut meta = PAGE_MAP_META.lock();
    if PAGE_MAP_COMMIT.load(Ordering::Acquire) != 0 {
        return true;
    }

    let vbits = mi_page_map_vbits();
    let count = 1usize << (vbits - MI_PAGE_MAP_SUB_SHIFT - MI_ARENA_SLICE_SHIFT);
    crate::internal::mi_assert!(count <= MI_PAGE_MAP_COUNT);

    let page_map_size = mi_page_map_top_size(vbits);
    let submap_size = MI_PAGE_MAP_SUB_SIZE;
    let reserve_size = page_map_size + submap_size;
    let commit = page_map_size <= 64 * MI_KIB
        || option_is_enabled(OptionId::PageMapCommit)
        || _mi_os_has_overcommit();

    let Some(alloc) = (unsafe { _mi_os_alloc_aligned(reserve_size, 1, commit, true) }) else {
        drop(meta);
        _mi_error_message_fmt(
            DiagnosticError::OutOfMemory,
            format_args!(
                "unable to reserve virtual memory for the page map ({} KiB)\n",
                page_map_size / MI_KIB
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
    if !memid.initially_committed()
        && unsafe { _mi_os_commit(sub0.cast::<c_void>(), submap_size) }.is_err()
    {
        unsafe {
            _mi_os_free_ex(
                base.cast::<c_void>(),
                reserve_size,
                false,
                memid,
                ptr::null_mut(),
            )
        };
        drop(meta);
        mi_page_map_cannot_commit();
        return false;
    }
    if !memid.initially_zero() {
        unsafe { crate::pal::memset_fast(sub0.cast::<u8>(), 0, submap_size) };
    }

    let zero_index = unsafe { crate::types::PageMapIndex::new_unchecked(0) };
    let zero_commit = PageMapCommitStatus::from_index_and_word(zero_index, 0);
    let initial_commit_mask = if memid.initially_committed() {
        usize::MAX
    } else {
        if unsafe {
            _mi_os_commit(
                base.cast::<c_void>(),
                MI_PAGE_MAP_ENTRIES_PER_CBIT * core::mem::size_of::<Submap>(),
            )
        }
        .is_err()
        {
            unsafe {
                let subproc = crate::allocator::init::_mi_subproc();
                if !subproc.is_null() {
                    (*subproc).stats.committed.decrease(submap_size);
                }
                _mi_os_free_ex(
                    base.cast::<c_void>(),
                    reserve_size,
                    false,
                    memid,
                    ptr::null_mut(),
                );
            }
            drop(meta);
            mi_page_map_cannot_commit();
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

    crate::internal::mi_assert_internal!(
        unsafe { crate::allocator::page_map::_mi_ptr_page(ptr::null()) }.is_null()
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
#[cfg(mi_pal = "hooks")]
pub(crate) unsafe fn _mi_page_map_ensure_range(start: *const c_void, len: usize) -> bool {
    if len == 0 {
        return true;
    }
    if PAGE_MAP_COMMIT.load(Ordering::Acquire) == 0 && !unsafe { _mi_page_map_init() } {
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
        let Some(idx) = crate::types::PageMapIndex::new(idx) else {
            return false;
        };
        if unsafe { mi_page_map_ensure_submap_at(idx) }.is_none() {
            return false;
        }
    }
    true
}

/// # Safety
///
/// `subproc` must point to the live sub-process owning the page-map memory.
/// No concurrent page-map users may remain.
#[cfg(mi_os_process)]
#[inline(never)]
pub(crate) unsafe fn _mi_page_map_unsafe_destroy(subproc: *mut Subproc) {
    let base = PAGE_MAP.load(Ordering::Acquire);
    crate::internal::mi_assert_internal!(!subproc.is_null());
    crate::internal::mi_assert_internal!(!base.is_null());
    if base.is_null() {
        return;
    }

    let mut meta = PAGE_MAP_META.lock();
    let count = PAGE_MAP_COUNT.load(Ordering::Acquire);
    for idx in 1..count {
        let Some(map_idx) = crate::types::PageMapIndex::new(idx) else {
            crate::internal::mi_assert_internal!(false);
            continue;
        };
        if mi_page_map_commit_status(map_idx).is_committed() {
            let sub = unsafe { _mi_page_map_at(map_idx) };
            if !sub.is_null() {
                let memid = MemId::os(
                    crate::types::OsMemPtr::new(sub.cast::<c_void>()),
                    crate::types::ReservedBytes::new(MI_PAGE_MAP_SUB_SIZE),
                    crate::types::InitiallyCommitted(true),
                    crate::types::InitiallyZero(false),
                    crate::types::Pinned(false),
                );
                unsafe {
                    _mi_os_free_ex(
                        sub.cast::<c_void>(),
                        MI_PAGE_MAP_SUB_SIZE,
                        true,
                        memid,
                        subproc,
                    );
                    (*base.add(idx)).store(ptr::null_mut(), Ordering::Relaxed);
                }
            }
        }
    }
    let memid = meta.memid;
    let size = match memid {
        MemId::Os { size, .. } => size.get(),
        #[cfg(any(test, mi_pal = "hooks"))]
        MemId::External { size, .. } => size.get(),
        _ => {
            crate::internal::mi_assert_internal!(false);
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
            _mi_os_free_ex(base.cast::<c_void>(), size, true, memid, subproc);
        }
    } else {
        let chunk_bytes = MI_PAGE_MAP_ENTRIES_PER_CBIT * core::mem::size_of::<Submap>();
        let top_committed = (commit_mask.count_ones() as usize)
            .saturating_mul(chunk_bytes)
            .min(size.saturating_sub(MI_PAGE_MAP_SUB_SIZE));
        unsafe {
            (*subproc)
                .stats
                .committed
                .decrease(MI_PAGE_MAP_SUB_SIZE + top_committed);
            _mi_os_free_ex(base.cast::<c_void>(), size, false, memid, subproc);
        }
    }
}

/// # Safety
///
/// The process-global page map and growth lock must be initialized and remain
/// live. Concurrent unsafe page-map destruction must be excluded, and the
/// returned witness must not outlive its backing page-map allocation.
unsafe fn mi_page_map_ensure_submap_at(idx: crate::types::PageMapIndex) -> Option<PublishedSubmap> {
    let committed = unsafe { mi_page_map_ensure_committed(idx) }?;
    if let CommittedSubmapSlot::Published(submap) = committed {
        return Some(submap);
    }
    let sub;
    {
        let _guard = PAGE_MAP_META.lock();
        let base = PAGE_MAP.load(Ordering::Acquire);
        let slot = unsafe { &*base.add(idx.get()) };
        let mut loaded = slot.load(Ordering::Acquire);
        if loaded.is_null() {
            match unsafe { _mi_os_zalloc(MI_PAGE_MAP_SUB_SIZE) } {
                None => {
                    _mi_warning_message_fmt(format_args!(
                        "internal error: unable to extend the page map\n"
                    ));
                }
                Some(alloc) => {
                    let new_sub = alloc.ptr.as_ptr().cast::<SubmapSlot>();
                    match slot.compare_exchange(
                        ptr::null_mut(),
                        new_sub,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => loaded = new_sub,
                        Err(existing) => {
                            unsafe {
                                _mi_os_free(alloc.ptr.as_ptr(), MI_PAGE_MAP_SUB_SIZE, alloc.memid)
                            };
                            loaded = existing;
                        }
                    }
                }
            }
        }
        if loaded.is_null() {
            return None;
        }
        sub = loaded;
    }
    // SAFETY: the non-null submap was loaded from or published into the
    // process-global page map and remains live until lifecycle teardown.
    unsafe { PublishedSubmap::from_raw(sub) }
}

unsafe fn mi_page_map_write_range_prim(
    page: *mut Page,
    mut idx: crate::types::PageMapIndex,
    mut sub_idx: crate::types::PageMapSubIndex,
    slice_count: crate::types::SliceCount,
) -> bool {
    let mut slice_count = slice_count.get() as usize;
    while slice_count > 0 {
        if idx.get() >= PAGE_MAP_COUNT.load(Ordering::Acquire) {
            crate::internal::mi_assert_internal!(false);
            return false;
        }
        let mut map_sub_idx = sub_idx;
        // SAFETY: typed top-level index bounds submap commit/allocation before
        // publishing or clearing entries, with lifecycle teardown excluded by the caller.
        let Some(sub) = (unsafe { mi_page_map_ensure_submap_at(idx) }) else {
            return false;
        };
        while slice_count > 0 && map_sub_idx.get() < MI_PAGE_MAP_SUB_COUNT {
            unsafe { sub.store_release(map_sub_idx, page) };
            slice_count -= 1;
            map_sub_idx = match crate::types::PageMapSubIndex::new(map_sub_idx.get() + 1) {
                Some(next) => next,
                None => break,
            };
        }
        if slice_count > 0 {
            let Some(next_idx) = crate::types::PageMapIndex::new(idx.get() + 1) else {
                crate::internal::mi_assert_internal!(false);
                return false;
            };
            idx = next_idx;
            sub_idx = unsafe { crate::types::PageMapSubIndex::new_unchecked(0) };
        }
    }
    true
}

/// # Safety
///
/// `page` must point to a live page whose page area and slice metadata are
/// initialized and stable for registration.
#[inline(never)]
pub(crate) unsafe fn _mi_page_map_register(page: *mut Page) -> bool {
    crate::internal::mi_assert_internal!(!page.is_null());
    let Some(page) = PagePtr::new(page) else {
        crate::internal::mi_assert_internal!(false);
        return false;
    };
    let page_raw = page.as_ptr();
    crate::internal::mi_assert_internal!(unsafe {
        ptr_is_aligned(mi_page_slice_start(page_raw), MI_PAGE_ALIGN)
    });
    if PAGE_MAP_COMMIT.load(Ordering::Acquire) == 0 && !unsafe { _mi_page_map_init() } {
        return false;
    }
    crate::internal::mi_assert!(!PAGE_MAP.load(Ordering::Acquire).is_null());
    let Some((idx, sub_idx, slice_count)) = (unsafe { mi_page_map_get_idx(page) }) else {
        crate::internal::mi_assert_internal!(false);
        return false;
    };
    if !unsafe { mi_page_map_write_range_prim(page_raw, idx, sub_idx, slice_count) } {
        unsafe { mi_page_map_write_range_prim(ptr::null_mut(), idx, sub_idx, slice_count) };
        return false;
    }
    true
}

/// # Safety
///
/// `page` must point to a previously registered live page whose slice metadata
/// remains valid for unregistering.
#[inline(never)]
pub(crate) unsafe fn _mi_page_map_unregister(page: *mut Page) {
    let Some(page) = PagePtr::new(page) else {
        crate::internal::mi_assert_internal!(false);
        return;
    };
    let base = PAGE_MAP.load(Ordering::Acquire);
    crate::internal::mi_assert_internal!(!base.is_null());
    let page_raw = page.as_ptr();
    crate::internal::mi_assert_internal!(unsafe {
        ptr_is_aligned(mi_page_slice_start(page_raw), MI_PAGE_ALIGN)
    });
    if base.is_null() {
        return;
    }
    let Some((idx, sub_idx, slice_count)) = (unsafe { mi_page_map_get_idx(page) }) else {
        crate::internal::mi_assert_internal!(false);
        return;
    };
    unsafe { mi_page_map_write_range_prim(ptr::null_mut(), idx, sub_idx, slice_count) };
}

/// A count that grows by exactly the bytes the page map commits as it covers
/// new address ranges: chunks of the top-level table and new submaps. That
/// memory is kept for the process lifetime, so a test comparing committed
/// bytes before and after an allocation subtracts this growth.
#[cfg(all(test, feature = "std", not(miri)))]
pub(crate) fn page_map_committed_bytes() -> usize {
    let chunk_bytes = MI_PAGE_MAP_ENTRIES_PER_CBIT * core::mem::size_of::<Submap>();
    let mut bytes = PAGE_MAP_COMMIT.load(Ordering::Acquire).count_ones() as usize * chunk_bytes;
    for index in 0..PAGE_MAP_COUNT.load(Ordering::Acquire) {
        let Some(idx) = crate::types::PageMapIndex::new(index) else {
            break;
        };
        // SAFETY: a committed top-level entry below the runtime count is
        // readable; the process-lifetime page map is never torn down here.
        if mi_page_map_commit_status(idx).is_committed()
            && !unsafe { _mi_page_map_at(idx) }.is_null()
        {
            bytes += MI_PAGE_MAP_SUB_SIZE;
        }
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::PageMapIndex;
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

        let last_in_first_chunk = (MI_PAGE_MAP_ENTRIES_PER_CBIT - 1).min(MI_PAGE_MAP_COUNT - 1);
        let status = PageMapCommitStatus::from_index_and_word(
            PageMapIndex::new(last_in_first_chunk)
                .expect("last index in the first commit chunk is valid"),
            1,
        );
        assert!(status.is_committed());
        assert_eq!(status.mask(), 1);

        if MI_PAGE_MAP_COUNT > MI_PAGE_MAP_ENTRIES_PER_CBIT {
            let rollover = PageMapCommitStatus::from_index_and_word(
                PageMapIndex::new(MI_PAGE_MAP_ENTRIES_PER_CBIT)
                    .expect("first index in the second commit chunk is valid"),
                1,
            );
            assert!(!rollover.is_committed());
            assert_eq!(rollover.mask(), 2);
            assert_eq!(
                rollover.byte_offset(),
                MI_PAGE_MAP_ENTRIES_PER_CBIT * size_of::<Submap>()
            );
            let committed = PageMapCommitStatus::from_index_and_word(
                PageMapIndex::new(MI_PAGE_MAP_ENTRIES_PER_CBIT)
                    .expect("first index in the second commit chunk is valid"),
                2,
            );
            assert!(committed.is_committed());
        }

        let last_index = MI_PAGE_MAP_COUNT - 1;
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
            1usize << (last_index / MI_PAGE_MAP_ENTRIES_PER_CBIT)
        );
    }

    #[test]
    fn committed_submap_slot_classifies_empty_slot() {
        // SAFETY: null is explicitly accepted as an empty committed slot.
        assert!(matches!(
            unsafe { CommittedSubmapSlot::from_raw(ptr::null_mut()) },
            CommittedSubmapSlot::Empty
        ));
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
        let slots: std::boxed::Box<[SubmapSlot]> = (0..MI_PAGE_MAP_SUB_COUNT)
            .map(|_| AtomicPtr::new(ptr::null_mut()))
            .collect();
        let base = slots.as_ptr().cast_mut();
        // SAFETY: the boxed slice provides every submap slot and remains live
        // until after all derived slot pointers are checked.
        let committed = unsafe { CommittedSubmapSlot::from_raw(base) };
        let CommittedSubmapSlot::Published(submap) = committed else {
            panic!("boxed full-size submap must classify as published");
        };
        let first = PageMapSubIndex::new(0).expect("zero is a valid submap index");
        let last = PageMapSubIndex::new(MI_PAGE_MAP_SUB_COUNT - 1)
            .expect("last in-range submap index must be valid");

        assert_eq!(submap.slot_ptr(first).as_ptr(), base);
        // SAFETY: the boxed slice contains exactly `MI_PAGE_MAP_SUB_COUNT`
        // elements, so its last element is in bounds.
        assert_eq!(submap.slot_ptr(last).as_ptr(), unsafe {
            base.add(MI_PAGE_MAP_SUB_COUNT - 1)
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
            ptr::null::<c_void>(),
            ptr::from_ref(&stack_word).cast::<c_void>(),
            ptr::dangling::<u8>().cast::<c_void>(),
            ptr::without_provenance::<c_void>(usize::MAX),
            ptr::without_provenance::<c_void>(1usize << 47),
            ptr::without_provenance::<c_void>(0x0001_6b00_0000),
        ];
        for p in samples {
            // SAFETY: `_mi_checked_ptr_page` and `_mi_safe_ptr_page_registered`
            // must safely reject null, uninitialized, uncommitted, or
            // out-of-range pointers.
            unsafe {
                assert!(crate::allocator::page_map::_mi_checked_ptr_page(p).is_null());
                assert!(_mi_safe_ptr_page_registered(p).is_none());
            }
        }
        for _ in 0..64 {
            let raw = rng.r#gen::<usize>();
            let p = ptr::without_provenance::<c_void>(raw);
            // SAFETY: arbitrary address lookup must not dereference null or OOB.
            let checked = unsafe { crate::allocator::page_map::_mi_checked_ptr_page(p) };
            let registered =
                unsafe { _mi_safe_ptr_page_registered(p) }.map_or(ptr::null_mut(), PagePtr::as_ptr);
            assert_eq!(checked, registered);
        }
    }

    /// Regression property: `mi_page_map_get_idx` must cover `[page_start, page_start + page_size)`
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
        let base_addr = base_slice_idx * MI_ARENA_SLICE_SIZE;

        for iter in 0..iters {
            let (block_start, block_size, reserved) = match iter % 4 {
                // Case 0: `os_align` page (`alignment > 64 KiB`) — block starts at slice 1.
                0 => {
                    let slices = rng.gen_range(1..=32usize);
                    (MI_ARENA_SLICE_SIZE, slices * MI_ARENA_SLICE_SIZE, 1u16)
                }
                // Case 1: colocated OS singleton page — block starts mid-slice 0 (4/16/32 KiB).
                1 => {
                    let off = [4096usize, 16384, 32768][rng.gen_range(0..3)];
                    let bsize = rng.gen_range(1..=32usize) * MI_ARENA_SLICE_SIZE;
                    (off, bsize, 1u16)
                }
                // Case 2: normal arena page (`block_start` small or 0, multiple blocks).
                2 => {
                    let bsize = [16usize, 64, 256, 1024, 4096, 16384][rng.gen_range(0..6)];
                    let page_bytes = [
                        MI_ARENA_SLICE_SIZE,
                        8 * MI_ARENA_SLICE_SIZE,
                        MI_LARGE_PAGE_SIZE,
                    ][rng.gen_range(0..3)];
                    let off = if bsize <= 512 { bsize } else { 0 };
                    let reserved = ((page_bytes - off) / bsize).min(u16::MAX as usize) as u16;
                    (off, bsize, reserved.max(1))
                }
                // Case 3: huge page (`page_size > MI_LARGE_PAGE_SIZE`).
                _ => {
                    let off = [0usize, 4096, 16384, MI_ARENA_SLICE_SIZE][rng.gen_range(0..4)];
                    let extra_slices = rng.gen_range(1..=32usize);
                    (
                        off,
                        MI_LARGE_PAGE_SIZE + extra_slices * MI_ARENA_SLICE_SIZE,
                        1u16,
                    )
                }
            };

            let slice_offset = rng.gen_range(0..64usize);
            let slice_start_addr = base_addr + slice_offset * MI_ARENA_SLICE_SIZE;
            let page_start_addr = slice_start_addr + block_start;
            let total_area = block_size * (reserved as usize);

            let mut page = MaybeUninit::<Page>::zeroed();
            let raw = page.as_mut_ptr();
            // SAFETY: synthetic page metadata stays live on the stack; `mi_page_map_get_idx`
            // reads only `start`, `block_size`, and `reserved` without dereferencing `start`.
            let (idx, sub_idx, slice_count) = unsafe {
                ptr::addr_of_mut!((*raw).start)
                    .write(ptr::without_provenance_mut::<u8>(page_start_addr));
                ptr::addr_of_mut!((*raw).block_size).write(block_size);
                ptr::addr_of_mut!((*raw).reserved).write(reserved);
                mi_page_map_get_idx(PagePtr::new_unchecked(raw)).expect("valid page map coords")
            };

            let registered_first_slice = (idx.get() << MI_PAGE_MAP_SUB_SHIFT) + sub_idx.get();
            let registered_end_slice = registered_first_slice + (slice_count.get() as usize);

            let expected_first_slice = page_start_addr / MI_ARENA_SLICE_SIZE;
            let clamped_len = if total_area > MI_LARGE_PAGE_SIZE {
                MI_LARGE_PAGE_SIZE - MI_ARENA_SLICE_SIZE
            } else {
                total_area
            };
            let expected_last_slice = (page_start_addr + clamped_len - 1) / MI_ARENA_SLICE_SIZE;

            assert_eq!(registered_first_slice, expected_first_slice);
            assert_eq!(
                registered_end_slice,
                expected_last_slice + 1,
                "iter={iter} block_start={block_start} block_size={block_size} reserved={reserved}"
            );
            // Must never overrun past the actual block area's last slice.
            let actual_last_slice = (page_start_addr + total_area - 1) / MI_ARENA_SLICE_SIZE;
            assert!(registered_end_slice <= actual_last_slice + 1);
        }
    }
}
