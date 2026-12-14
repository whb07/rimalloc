//! Page map management.

#![allow(non_camel_case_types, non_upper_case_globals)]

use core::ffi::c_void;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

use crate::allocator::arena::MI_ARENA_SLICE_SIZE;
use crate::allocator::options::{
    _mi_error_message_fmt, _mi_warning_message_fmt, mi_option_get_clamp, mi_option_is_enabled,
    mi_option_t,
};
use crate::allocator::page::MI_LARGE_PAGE_SIZE;
use crate::internal::atomic::AllocMutex;
use crate::internal::bitmap::BFIELD_BITS;
use crate::types::{MI_KiB, MI_MAX_VABITS};
use crate::core_types::{Errno, MemId, PageMapLocation, PagePtr, RegisteredPageRange, SliceCount};
use crate::allocator::os::{_mi_os_free, _mi_os_has_overcommit};
use crate::internal::_mi_align_up;
#[cfg(mi_os_process)]
use crate::allocator::os::_mi_os_free_ex;
use crate::allocator::arena::{MI_ARENA_SLICE_SHIFT, mi_slice_count_of_size};
use crate::allocator::os::{_mi_os_commit, _mi_os_virtual_address_bits};
use crate::allocator::page::mi_page_slice_start;
use crate::internal::_mi_is_aligned;
use crate::allocator::os::_mi_os_alloc_aligned;
use crate::allocator::os::_mi_os_zalloc;
#[cfg(mi_os_process)]
use crate::types::mi_subproc_t;
use crate::types::{MI_PAGE_ALIGN, mi_page_t};
use crate::types::PageMapSubIndex;

pub(crate) mod lookup;

pub(crate) use lookup::{_mi_safe_ptr_page, _mi_safe_ptr_page_registered};

pub(crate) const MI_PAGE_MAP_SUB_SHIFT: usize = 13;
pub(crate) const MI_PAGE_MAP_SUB_COUNT: usize = 1usize << MI_PAGE_MAP_SUB_SHIFT;
pub(crate) const MI_PAGE_MAP_SHIFT: usize =
    MI_MAX_VABITS - MI_PAGE_MAP_SUB_SHIFT - crate::allocator::arena::MI_ARENA_SLICE_SHIFT;
pub(crate) const MI_PAGE_MAP_COUNT: usize = 1usize << MI_PAGE_MAP_SHIFT;

pub(crate) type mi_submap_t = *mut *mut mi_page_t;

/// # Safety
/// The page map must be initialized and remain live for the returned load.
#[inline]
pub(crate) unsafe fn _mi_page_map_at(
    idx: crate::core_types::PageMapPrimaryIndex,
) -> mi_submap_t {
    unsafe {
        crate::core_types::AtomicPtrField::from_raw(_mi_page_map_base().add(idx.get()))
            .load(crate::core_types::MemoryOrder::Acquire)
    }
}

/// # Safety
/// `sub` must be a non-null published submap whose slot at `sub_idx` is live.
#[inline(always)]
pub(crate) unsafe fn _mi_page_map_sub_load(
    sub: mi_submap_t,
    sub_idx: crate::core_types::PageMapSubIndex,
) -> *mut mi_page_t {
    unsafe {
        crate::core_types::AtomicPtrField::from_raw(sub.add(sub_idx.get()))
            .load(crate::core_types::MemoryOrder::Acquire)
    }
}

/// # Safety
/// `p` must be a pointer in the allocator's page-map domain.
#[inline]
pub(crate) unsafe fn _mi_unchecked_ptr_page(p: *const c_void) -> *mut mi_page_t {
    unsafe {
        let location = PageMapLocation::from_ptr(p).unwrap_unchecked();
        _mi_page_map_sub_load(_mi_page_map_at(location.index()), location.sub_index())
    }
}

/// # Safety
/// `p` may be null or arbitrary. Concurrent unsafe page-map destruction must be
/// excluded while this lookup runs.
#[inline]
pub(crate) unsafe fn _mi_checked_ptr_page(p: *const c_void) -> *mut mi_page_t {
    unsafe { _mi_safe_ptr_page_registered(p) }
        .map(|registered| registered.page().as_ptr())
        .unwrap_or(ptr::null_mut())
}

/// # Safety
/// `p` must be null or a pointer allocated by this allocator.
#[inline]
pub(crate) unsafe fn _mi_ptr_page(p: *const c_void) -> *mut mi_page_t {
    unsafe {
        crate::internal::mi_assert_internal!(
            p.is_null() || lookup::mi_is_in_heap_region(p)
        );
        if crate::internal::MI_DEBUG != 0
            || crate::internal::MI_SECURE != 0
            || crate::pal::HAS_FOREIGN_POINTERS
        {
            _mi_checked_ptr_page(p)
        } else {
            _mi_unchecked_ptr_page(p)
        }
    }
}

pub const MI_PAGE_MAP_SUB_SIZE: usize =
    MI_PAGE_MAP_SUB_COUNT * core::mem::size_of::<*mut mi_page_t>();
const MI_PAGE_MAP_ENTRIES_PER_CBIT: usize = if MI_PAGE_MAP_COUNT < BFIELD_BITS {
    1
} else {
    MI_PAGE_MAP_COUNT / BFIELD_BITS
};

/// Non-owning witness for a published submap allocation. This type does not
/// extend the allocation lifetime or protect against allocator teardown.
#[repr(transparent)]
struct PublishedSubmap(NonNull<*mut mi_page_t>);

impl PublishedSubmap {
    /// # Safety
    ///
    /// If `submap` is non-null, it must address all `MI_PAGE_MAP_SUB_COUNT`
    /// slots and remain allocated while the returned value is used. Concurrent
    /// page-map teardown must be excluded. A null pointer is accepted and
    /// returns `None` without being dereferenced.
    #[inline(always)]
    unsafe fn from_raw(submap: mi_submap_t) -> Option<Self> {
        NonNull::new(submap).map(Self)
    }

    #[inline(always)]
    fn slot_ptr(&self, index: PageMapSubIndex) -> NonNull<*mut mi_page_t> {
        // SAFETY: construction proves the full submap allocation is live and
        // the typed index is strictly below `MI_PAGE_MAP_SUB_COUNT`.
        unsafe { NonNull::new_unchecked(self.0.as_ptr().add(index.get())) }
    }

    #[inline(always)]
    unsafe fn store_release(&self, index: PageMapSubIndex, page: *mut mi_page_t) {
        // SAFETY: submap slots are read concurrently without a lock by
        // `_mi_safe_ptr_page_registered` and `_mi_checked_ptr_page`.
        unsafe {
            crate::core_types::AtomicPtrField::from_raw(self.slot_ptr(index).as_ptr())
                .store(page, crate::core_types::MemoryOrder::Release);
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
    fn from_index_and_word(idx: crate::core_types::PageMapIndex, commit: usize) -> Self {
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
        self.bit_index * MI_PAGE_MAP_ENTRIES_PER_CBIT * core::mem::size_of::<mi_submap_t>()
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
    unsafe fn from_raw(submap: mi_submap_t) -> Self {
        // SAFETY: the caller supplies the same conditional allocation and
        // lifecycle proof required by `PublishedSubmap::from_raw`.
        match unsafe { PublishedSubmap::from_raw(submap) } {
            Some(submap) => Self::Published(submap),
            None => Self::Empty,
        }
    }
}

pub(crate) static _mi_page_map: AtomicPtr<mi_submap_t> = AtomicPtr::new(ptr::null_mut());

/// # Safety
///
/// The page map must be initialized before callers dereference the returned
/// base pointer. Concurrent teardown must be excluded by allocator lifecycle.
#[inline(always)]
pub(crate) unsafe fn _mi_page_map_base() -> *mut mi_submap_t {
    _mi_page_map.load(Ordering::Acquire)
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
static mi_page_map_commit: AtomicUsize = AtomicUsize::new(0);

#[inline]
fn mi_page_map_cannot_commit() {
    _mi_warning_message_fmt(format_args!(
        "unable to commit the allocation page-map on-demand\n"
    ));
}

#[inline]
fn mi_page_map_index(raw: usize) -> Option<crate::core_types::PageMapIndex> {
    crate::core_types::PageMapIndex::new(raw)
}

#[inline]
fn mi_page_map_sub_index(raw: usize) -> Option<crate::core_types::PageMapSubIndex> {
    crate::core_types::PageMapSubIndex::new(raw)
}

type PageMapGetIndex = (
    crate::core_types::PageMapIndex,
    crate::core_types::PageMapSubIndex,
    SliceCount,
);

struct PageMapPageSpan {
    page_start: crate::types::ptr::PageStart,
    slice_count: SliceCount,
}

/// # Safety
/// `page` must identify live initialized page metadata whose allocation area, slice metadata, and
/// backing remain readable and stable through the returned span's use. The area's start must be at
/// or after its slice start in the same allocation, and the capped page size plus their address
/// difference must be representable as a nonzero `SliceCount`. Concurrent page teardown, metadata
/// relink, or backing release must be excluded.
unsafe fn mi_page_map_page_span(page: PagePtr) -> Option<PageMapPageSpan> {
    // SAFETY: `PagePtr` proves live initialized page metadata for the
    // registered block-area range.
    let area = unsafe { page.area()? };
    let page_start = area.start();
    let mut page_size = area.byte_len();
    let page = page.as_ptr();
    if page_size > MI_LARGE_PAGE_SIZE {
        page_size = MI_LARGE_PAGE_SIZE - MI_ARENA_SLICE_SIZE;
    }
    let slice_start = unsafe { mi_page_slice_start(page) };
    let slice_count = mi_slice_count_of_size(page_size)
        + (crate::core_types::ptr_addr_diff(page_start.as_ptr(), slice_start)
            / MI_ARENA_SLICE_SIZE);
    let slice_count = SliceCount::from_usize(slice_count)?;
    Some(PageMapPageSpan {
        page_start,
        slice_count,
    })
}

fn mi_page_map_get_idx_from_span(_page: PagePtr, span: PageMapPageSpan) -> Option<PageMapGetIndex> {
    let location = PageMapLocation::from_ptr(span.page_start.as_ptr().cast::<c_void>())?;
    Some((location.index(), location.sub_index(), span.slice_count))
}

/// # Safety
/// `page` must identify live initialized page metadata whose allocation area, slice start, size, and
/// backing remain readable and stable through coordinate derivation. Its area and slice start must
/// belong to the same allocation with the area start no earlier than the slice start. Concurrent
/// page-map teardown, page metadata relink, or backing release must be excluded.
unsafe fn mi_page_map_get_idx(page: PagePtr) -> Option<PageMapGetIndex> {
    let span = unsafe { mi_page_map_page_span(page) }?;
    mi_page_map_get_idx_from_span(page, span)
}

#[inline]
fn mi_page_map_commit_status(idx: crate::core_types::PageMapIndex) -> PageMapCommitStatus {
    let commit = mi_page_map_commit.load(Ordering::Acquire);
    PageMapCommitStatus::from_index_and_word(idx, commit)
}

/// # Safety
/// The process-global page map must be initialized and remain live. `idx` must
/// be below the active runtime page-map count. Concurrent unsafe destruction
/// must be excluded while the returned slot snapshot is used.
unsafe fn mi_page_map_ensure_committed(
    idx: crate::core_types::PageMapIndex,
) -> Option<CommittedSubmapSlot> {
    let commit = mi_page_map_commit_status(idx);
    if !commit.is_committed() {
        let base = _mi_page_map.load(Ordering::Acquire);
        let start = unsafe { base.cast::<u8>().add(commit.byte_offset()) };
        if !unsafe {
            _mi_os_commit(
                start.cast::<c_void>(),
                MI_PAGE_MAP_ENTRIES_PER_CBIT * core::mem::size_of::<mi_submap_t>(),
            )
            .success()
        } {
            mi_page_map_cannot_commit();
            return None;
        }
        mi_page_map_commit.fetch_or(commit.mask(), Ordering::AcqRel);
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
        mi_option_get_clamp(
            mi_option_t::mi_option_max_vabits,
            0,
            MI_MAX_VABITS as core::ffi::c_long,
        ) as usize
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
        count * core::mem::size_of::<mi_submap_t>(),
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
    let request = |size: usize| _mi_align_up(crate::allocator::os::_mi_os_good_alloc_size(size), os_page_size);
    let top = if _mi_page_map.load(Ordering::Acquire).is_null() {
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
pub(crate) unsafe extern "C" fn _mi_page_map_init() -> bool {
    // Serialize one-time initialization (including lazy retries after a
    // transient init failure) so writers never race on `PAGE_MAP_COUNT`,
    // `_mi_page_map`, or `mi_page_map_commit`.
    let mut meta = PAGE_MAP_META.lock();
    if mi_page_map_commit.load(Ordering::Acquire) != 0 {
        return true;
    }

    let vbits = mi_page_map_vbits();
    let count = 1usize << (vbits - MI_PAGE_MAP_SUB_SHIFT - MI_ARENA_SLICE_SHIFT);
    crate::internal::mi_assert!(count <= MI_PAGE_MAP_COUNT);

    let page_map_size = mi_page_map_top_size(vbits);
    let submap_size = MI_PAGE_MAP_SUB_SIZE;
    let reserve_size = page_map_size + submap_size;
    let commit = page_map_size <= 64 * MI_KiB
        || mi_option_is_enabled(mi_option_t::mi_option_pagemap_commit)
        || _mi_os_has_overcommit();

    let mut memid = MemId::none();
    let base = unsafe { _mi_os_alloc_aligned(reserve_size, 1, commit, true, &raw mut memid) }
        as *mut mi_submap_t;
    if base.is_null() {
        drop(meta);
        _mi_error_message_fmt(
            Errno::ENOMEM,
            format_args!(
                "unable to reserve virtual memory for the page map ({} KiB)\n",
                page_map_size / MI_KiB
            ),
        );
        return false;
    }

    // Prepare the entire top-level entry 0 and `sub0` before publishing
    // `_mi_page_map` and `mi_page_map_commit`, so concurrent lock-free
    // lookups cannot observe unzeroed memory or race with initialization.
    if memid.initially_committed() && !memid.initially_zero() {
        unsafe {
            crate::pal::memset_fast(base.cast::<u8>(), 0, page_map_size);
        }
    }

    let sub0 = unsafe { base.cast::<u8>().add(page_map_size) }.cast::<*mut mi_page_t>();
    if !memid.initially_committed()
        && !unsafe { _mi_os_commit(sub0.cast::<c_void>(), submap_size) }.success()
    {
        unsafe { _mi_os_free(base.cast::<c_void>(), reserve_size, memid) };
        drop(meta);
        mi_page_map_cannot_commit();
        return false;
    }
    if !memid.initially_zero() {
        unsafe { crate::pal::memset_fast(sub0.cast::<u8>(), 0, submap_size) };
    }

    let zero_index = unsafe { crate::core_types::PageMapIndex::new_unchecked(0) };
    let zero_commit = PageMapCommitStatus::from_index_and_word(zero_index, 0);
    let initial_commit_mask = if memid.initially_committed() {
        usize::MAX
    } else {
        if !unsafe {
            _mi_os_commit(
                base.cast::<c_void>(),
                MI_PAGE_MAP_ENTRIES_PER_CBIT * core::mem::size_of::<mi_submap_t>(),
            )
            .success()
        } {
            unsafe { _mi_os_free(base.cast::<c_void>(), reserve_size, memid) };
            drop(meta);
            mi_page_map_cannot_commit();
            return false;
        }
        zero_commit.mask()
    };

    unsafe {
        *base.add(0) = sub0;
    }
    meta.memid = memid;
    PAGE_MAP_COUNT.store(count, Ordering::Release);
    _mi_page_map.store(base, Ordering::Release);
    mi_page_map_commit.store(initial_commit_mask, Ordering::Release);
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
    if mi_page_map_commit.load(Ordering::Acquire) == 0 && !unsafe { _mi_page_map_init() } {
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
        let Some(idx) = mi_page_map_index(idx) else {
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
pub(crate) unsafe extern "C" fn _mi_page_map_unsafe_destroy(subproc: *mut mi_subproc_t) {
    let base = _mi_page_map.load(Ordering::Acquire);
    crate::internal::mi_assert_internal!(!subproc.is_null());
    crate::internal::mi_assert_internal!(!base.is_null());
    if base.is_null() {
        return;
    }

    let mut meta = PAGE_MAP_META.lock();
    let count = PAGE_MAP_COUNT.load(Ordering::Acquire);
    for idx in 1..count {
        let Some(map_idx) = mi_page_map_index(idx) else {
            crate::internal::mi_assert_internal!(false);
            continue;
        };
        if mi_page_map_commit_status(map_idx).is_committed() {
            let sub = unsafe { _mi_page_map_at(map_idx) };
            if !sub.is_null() {
                let memid = MemId::os(
                    crate::core_types::OsMemPtr::new(sub.cast::<c_void>()),
                    crate::core_types::ReservedBytes::new(MI_PAGE_MAP_SUB_SIZE),
                    crate::core_types::InitiallyCommitted(true),
                    crate::core_types::InitiallyZero(false),
                    crate::core_types::Pinned(false),
                );
                unsafe {
                    _mi_os_free_ex(
                        sub.cast::<c_void>(),
                        MI_PAGE_MAP_SUB_SIZE,
                        true,
                        memid,
                        subproc,
                    );
                    *base.add(idx) = ptr::null_mut();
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
    mi_page_map_commit.store(0, Ordering::Release);
    _mi_page_map.store(ptr::null_mut(), Ordering::Release);
    PAGE_MAP_COUNT.store(0, Ordering::Release);
    meta.memid = MemId::none();
    drop(meta);
    unsafe {
        _mi_os_free_ex(base.cast::<c_void>(), size, true, memid, subproc);
    }
}

/// # Safety
///
/// The process-global page map and growth lock must be initialized and remain
/// live. Concurrent unsafe page-map destruction must be excluded, and the
/// returned witness must not outlive its backing page-map allocation.
unsafe fn mi_page_map_ensure_submap_at(
    idx: crate::core_types::PageMapIndex,
) -> Option<PublishedSubmap> {
    let committed = unsafe { mi_page_map_ensure_committed(idx) }?;
    if let CommittedSubmapSlot::Published(submap) = committed {
        return Some(submap);
    }
    let sub;
    {
        let _guard = PAGE_MAP_META.lock();
        let base = _mi_page_map.load(Ordering::Acquire);
        let atomic_submap =
            crate::core_types::AtomicPtrField::from_raw(unsafe { base.add(idx.get()) });
        let mut loaded = unsafe { atomic_submap.load(crate::core_types::MemoryOrder::Acquire) };
        if loaded.is_null() {
            let mut memid = MemId::none();
            let new_sub = unsafe { _mi_os_zalloc(MI_PAGE_MAP_SUB_SIZE, &raw mut memid) }
                .cast::<*mut mi_page_t>();
            if new_sub.is_null() {
                _mi_warning_message_fmt(format_args!(
                    "internal error: unable to extend the page map\n"
                ));
            } else {
                let mut expect: mi_submap_t = ptr::null_mut();
                if !unsafe { atomic_submap.compare_exchange_acq_rel(&mut expect, new_sub) } {
                    unsafe { _mi_os_free(new_sub.cast::<c_void>(), MI_PAGE_MAP_SUB_SIZE, memid) };
                    loaded = expect;
                } else {
                    loaded = new_sub;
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
    page: *mut mi_page_t,
    mut idx: crate::core_types::PageMapIndex,
    mut sub_idx: crate::core_types::PageMapSubIndex,
    slice_count: crate::core_types::SliceCount,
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
            map_sub_idx = match mi_page_map_sub_index(map_sub_idx.get() + 1) {
                Some(next) => next,
                None => break,
            };
        }
        if slice_count > 0 {
            let Some(next_idx) = mi_page_map_index(idx.get() + 1) else {
                crate::internal::mi_assert_internal!(false);
                return false;
            };
            idx = next_idx;
            sub_idx = unsafe { crate::core_types::PageMapSubIndex::new_unchecked(0) };
        }
    }
    true
}

unsafe fn mi_page_map_set_range_prim(
    page: PagePtr,
    idx: crate::core_types::PageMapIndex,
    sub_idx: crate::core_types::PageMapSubIndex,
    slice_count: crate::core_types::SliceCount,
) -> bool {
    unsafe { mi_page_map_write_range_prim(page.as_ptr(), idx, sub_idx, slice_count) }
}

unsafe fn mi_page_map_clear_range_prim(
    idx: crate::core_types::PageMapIndex,
    sub_idx: crate::core_types::PageMapSubIndex,
    slice_count: crate::core_types::SliceCount,
) -> bool {
    unsafe { mi_page_map_write_range_prim(ptr::null_mut(), idx, sub_idx, slice_count) }
}

unsafe fn mi_page_map_set_range(
    page: PagePtr,
    idx: crate::core_types::PageMapIndex,
    sub_idx: crate::core_types::PageMapSubIndex,
    slice_count: crate::core_types::SliceCount,
) -> bool {
    if !unsafe { mi_page_map_set_range_prim(page, idx, sub_idx, slice_count) } {
        unsafe { mi_page_map_clear_range_prim(idx, sub_idx, slice_count) };
        return false;
    }
    true
}

unsafe fn mi_page_map_clear_range(
    idx: crate::core_types::PageMapIndex,
    sub_idx: crate::core_types::PageMapSubIndex,
    slice_count: crate::core_types::SliceCount,
) -> bool {
    unsafe { mi_page_map_clear_range_prim(idx, sub_idx, slice_count) }
}

/// # Safety
///
/// `page` must point to a live page whose page area and slice metadata are
/// initialized and stable for registration.
#[inline(never)]
pub(crate) unsafe extern "C" fn _mi_page_map_register(page: *mut mi_page_t) -> bool {
    crate::internal::mi_assert_internal!(!page.is_null());
    let Some(page) = PagePtr::new(page) else {
        crate::internal::mi_assert_internal!(false);
        return false;
    };
    unsafe { mi_page_map_register_typed(page) }
}

unsafe fn mi_page_map_register_typed(page: PagePtr) -> bool {
    let page_raw = page.as_ptr();
    crate::internal::mi_assert_internal!(unsafe {
        _mi_is_aligned(
            mi_page_slice_start(page_raw).cast::<c_void>(),
            MI_PAGE_ALIGN,
        )
    });
    if mi_page_map_commit.load(Ordering::Acquire) == 0 && !unsafe { _mi_page_map_init() } {
        return false;
    }
    crate::internal::mi_assert!(!_mi_page_map.load(Ordering::Acquire).is_null());
    let Some((idx, sub_idx, slice_count)) = (unsafe { mi_page_map_get_idx(page) }) else {
        crate::internal::mi_assert_internal!(false);
        return false;
    };
    let Some(registered) =
        (unsafe { mi_page_map_register_range_typed(page, idx, sub_idx, slice_count) })
    else {
        return false;
    };
    crate::internal::mi_debug_assert!(registered.page().as_ptr() == page.as_ptr());
    crate::internal::mi_debug_assert!(registered.index() == idx);
    crate::internal::mi_debug_assert!(registered.sub_index() == sub_idx);
    crate::internal::mi_debug_assert!(registered.slice_count() == slice_count);
    true
}

unsafe fn mi_page_map_register_range_typed(
    page: PagePtr,
    idx: crate::core_types::PageMapIndex,
    sub_idx: crate::core_types::PageMapSubIndex,
    slice_count: crate::core_types::SliceCount,
) -> Option<RegisteredPageRange> {
    if !unsafe { mi_page_map_set_range(page, idx, sub_idx, slice_count) } {
        return None;
    }
    let registered = unsafe {
        crate::core_types::RegisteredPageRange::new_unchecked(page, idx, sub_idx, slice_count)
    };
    Some(registered)
}

/// # Safety
///
/// `page` must point to a previously registered live page whose slice metadata
/// remains valid for unregistering.
#[inline(never)]
pub(crate) unsafe extern "C" fn _mi_page_map_unregister(page: *mut mi_page_t) {
    let Some(page) = PagePtr::new(page) else {
        crate::internal::mi_assert_internal!(false);
        return;
    };
    unsafe { mi_page_map_unregister_typed(page) };
}

unsafe fn mi_page_map_unregister_typed(page: PagePtr) {
    let base = _mi_page_map.load(Ordering::Acquire);
    crate::internal::mi_assert_internal!(!base.is_null());
    let page_raw = page.as_ptr();
    crate::internal::mi_assert_internal!(unsafe {
        _mi_is_aligned(
            mi_page_slice_start(page_raw).cast::<c_void>(),
            MI_PAGE_ALIGN,
        )
    });
    if base.is_null() {
        return;
    }
    let Some((idx, sub_idx, slice_count)) = (unsafe { mi_page_map_get_idx(page) }) else {
        crate::internal::mi_assert_internal!(false);
        return;
    };
    let registered = unsafe { RegisteredPageRange::new_unchecked(page, idx, sub_idx, slice_count) };
    unsafe { mi_page_map_unregister_range_typed(registered) };
}

unsafe fn mi_page_map_unregister_range_typed(registered: RegisteredPageRange) {
    unsafe {
        mi_page_map_clear_range(
            registered.index(),
            registered.sub_index(),
            registered.slice_count(),
        )
    };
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
                MI_PAGE_MAP_ENTRIES_PER_CBIT * size_of::<mi_submap_t>()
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
        assert_eq!(size_of::<PublishedSubmap>(), size_of::<mi_submap_t>());
        assert_eq!(
            size_of::<Option<PublishedSubmap>>(),
            size_of::<mi_submap_t>()
        );
    }

    #[test]
    fn published_submap_addresses_first_and_last_typed_slots() {
        let mut slots = std::vec![ptr::null_mut(); MI_PAGE_MAP_SUB_COUNT].into_boxed_slice();
        let base = slots.as_mut_ptr();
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

        // Run only when this test binary has not yet initialized `_mi_page_map`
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
            let safe = unsafe { _mi_safe_ptr_page(p) };
            assert_eq!(checked, safe);
        }
    }
}
