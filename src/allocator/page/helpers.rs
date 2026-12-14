//! Page metadata, flag, location, and block-layout helpers.

use core::ffi::c_void;
use core::mem::size_of;
use core::ptr;

use crate::allocator::arena::MI_ARENA_SLICE_ALIGN;
use crate::core_types::{
    BlockLink, BlockSize, DirectBin, PaddedSize, PageFlags, PageOwnerId, PagePtr, PageQueuePtr,
    PageThreadId, UsableSize,
};
use crate::internal::{_mi_align_down_ptr, _mi_align_up, _mi_wsize_from_size, MI_GUARDED, MI_PAGE_META_IS_SEPARATED};
use crate::types::{
    MI_LARGE_MAX_OBJ_SIZE, MI_PAGES_DIRECT, mi_block_t, mi_heap_t, mi_page_flags_t,
    mi_page_queue_t, mi_page_t, mi_theap_t, mi_threadid_t,
};

#[inline(always)]
pub(crate) fn mi_direct_bin_from_size(size: usize) -> DirectBin {
    let idx = _mi_wsize_from_size(size);
    crate::internal::mi_debug_assert!(idx < MI_PAGES_DIRECT);
    crate::internal::mi_debug_assert!(u16::try_from(idx).is_ok());
    unsafe { DirectBin::new_unchecked(idx as u16) }
}

#[inline(always)]
pub(crate) fn mi_direct_bin_from_padded(padded: PaddedSize) -> DirectBin {
    mi_direct_bin_from_size(padded.get())
}

#[inline]
pub(crate) const fn mi_page_info_size() -> usize {
    _mi_align_up(size_of::<mi_page_t>(), 16)
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn mi_page_xthread_id(page: *const mi_page_t) -> mi_threadid_t {
    unsafe { PagePtr::new_unchecked(page.cast_mut()).thread_id_cell().load().raw() }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn mi_page_flags(page: *const mi_page_t) -> mi_page_flags_t {
    PageThreadId::new(unsafe { mi_page_xthread_id(page) }).flags().bits()
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn mi_page_has_interior_pointers(page: *const mi_page_t) -> bool {
    PageFlags::from_low_bits(unsafe { mi_page_flags(page) })
        .contains(PageFlags::HAS_INTERIOR_POINTERS)
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn mi_page_is_abandoned_mapped(page: *const mi_page_t) -> bool {
    PageThreadId::new(unsafe { mi_page_xthread_id(page) }).is_abandoned_mapped()
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn mi_page_thread_free(page: *const mi_page_t) -> *mut mi_block_t {
    unsafe {
        PagePtr::new_unchecked(page.cast_mut())
            .thread_free_cell()
            .load_relaxed()
            .head_raw()
    }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn mi_page_is_owned(page: *const mi_page_t) -> bool {
    unsafe {
        PagePtr::new_unchecked(page.cast_mut())
            .thread_free_cell()
            .load_relaxed()
            .is_owned()
    }
}

/// # Safety
/// `page` must point to mutable page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn mi_page_set_has_interior_pointers(page: PagePtr, has_aligned: bool) {
    unsafe {
        page.thread_id_cell()
            .set_flags(PageFlags::HAS_INTERIOR_POINTERS, has_aligned);
    }
}

/// # Safety
/// `page` must point to mutable abandoned-mapped page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn mi_page_clear_abandoned_mapped(page: PagePtr) {
    unsafe {
        crate::internal::mi_assert_internal!(mi_page_is_abandoned_mapped(page.as_ptr()));
        let atomic_tid = page.thread_id_cell();
        let mut old = atomic_tid.load();
        loop {
            let new = old.with_owner(PageOwnerId::Abandoned);
            if atomic_tid.compare_exchange_owner(&mut old, new) {
                break;
            }
        }
    }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn mi_page_start(page: *const mi_page_t) -> *mut u8 {
    unsafe { (*page).page_start }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn mi_page_is_in_arena(page: *const mi_page_t) -> bool {
    unsafe { (*page).memid.is_arena() }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn mi_page_meta_is_separated(page: *const mi_page_t) -> bool {
    unsafe {
        if MI_PAGE_META_IS_SEPARATED != 0 {
            mi_page_is_in_arena(page)
                && page.cast_mut().cast::<c_void>()
                    != _mi_align_down_ptr((*page).page_start.cast(), MI_ARENA_SLICE_ALIGN)
        } else {
            false
        }
    }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn mi_page_slice_start(page: *const mi_page_t) -> *mut u8 {
    unsafe {
        if mi_page_meta_is_separated(page) {
            _mi_align_down_ptr((*page).page_start.cast(), MI_ARENA_SLICE_ALIGN).cast::<u8>()
        } else {
            page.cast_mut().cast::<u8>()
        }
    }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn mi_page_slice_offset_of(
    page: *const mi_page_t,
    offset_relative_to_page_start: usize,
) -> usize {
    unsafe {
        ((*page).page_start as usize - mi_page_slice_start(page) as usize)
            + offset_relative_to_page_start
    }
}

#[inline]
pub(crate) unsafe fn mi_page_block_size_typed(page: *const mi_page_t) -> BlockSize {
    unsafe { PagePtr::new_unchecked(page.cast_mut()).block_size() }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn mi_page_block_size(page: *const mi_page_t) -> usize {
    unsafe { mi_page_block_size_typed(page).get() }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn mi_page_heap(page: *const mi_page_t) -> *mut mi_heap_t {
    unsafe {
        let mut heap = (*page).heap;
        if heap.is_null() {
            heap = crate::allocator::init::mi_heap_main();
        }
        crate::internal::mi_assert_internal!(!heap.is_null());
        heap
    }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn mi_page_is_singleton(page: *const mi_page_t) -> bool {
    unsafe { super::mi_page_reserved_count(page).get() == 1 }
}

#[inline]
pub(crate) unsafe fn mi_page_usable_block_size(page: *const mi_page_t) -> UsableSize {
    unsafe { mi_page_block_size_typed(page).usable() }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn mi_page_all_free(page: *const mi_page_t) -> bool {
    unsafe {
        crate::internal::mi_assert_internal!(!page.is_null());
        super::mi_page_used_count(page).get() == 0
    }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn mi_page_immediate_available(page: *const mi_page_t) -> bool {
    unsafe {
        crate::internal::mi_assert_internal!(!page.is_null());
        !PagePtr::new_unchecked(page.cast_mut()).free().is_empty()
    }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn mi_page_is_expandable(page: *const mi_page_t) -> bool {
    unsafe {
        crate::internal::mi_assert_internal!(!page.is_null());
        let capacity = super::mi_page_capacity_count(page);
        let reserved = super::mi_page_reserved_count(page);
        crate::internal::mi_assert_internal!(capacity.get() <= reserved.get());
        capacity.get() < reserved.get()
    }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn mi_page_is_full(page: *const mi_page_t) -> bool {
    unsafe {
        let full = super::mi_page_reserved_count(page).get() == super::mi_page_used_count(page).get();
        let page_ptr = PagePtr::new_unchecked(page.cast_mut());
        crate::internal::mi_assert_internal!(!full || page_ptr.free().is_empty());
        full
    }
}

/// # Safety
/// `page` must be null or identify live initialized page metadata with stable
/// `reserved` and `used` fields.
#[inline]
pub(crate) unsafe fn mi_page_is_mostly_used(page: *const mi_page_t) -> bool {
    if page.is_null() {
        return true;
    }
    let (reserved, used) = unsafe {
        (
            super::mi_page_reserved_count(page),
            super::mi_page_used_count(page),
        )
    };
    let frac = reserved.get() / 8u16;
    reserved.get() - used.get() <= frac
}

#[inline]
pub(crate) unsafe fn mi_page_queue(
    theap: *const mi_theap_t,
    block_size: BlockSize,
) -> *mut mi_page_queue_t {
    unsafe {
        let size = block_size.get();
        let pq = ptr::addr_of!(
            (*(theap as *mut mi_theap_t)).pages[super::mi_bin_from_block_size(block_size).as_usize()]
        )
        .cast_mut();
        if size <= MI_LARGE_MAX_OBJ_SIZE {
            let queue = PageQueuePtr::new_unchecked(pq);
            crate::internal::mi_assert_internal!(
                queue
                    .block_size()
                    .is_some_and(|block_size| block_size.get() <= MI_LARGE_MAX_OBJ_SIZE)
            );
        }
        pq
    }
}

/// # Safety
/// `block` and `p` must refer to the same allocated block when guarded allocation is enabled.
#[inline]
pub(crate) unsafe fn mi_block_ptr_is_guarded(block: *const mi_block_t, p: *const c_void) -> bool {
    unsafe {
        if MI_GUARDED == 0 {
            return false;
        }
        let offset = p.cast::<u8>().offset_from(block.cast::<u8>());
        offset >= size_of::<mi_block_t>() as isize && BlockLink::is_guarded_raw(block)
    }
}
