//! Page metadata, flag, location, and block-layout helpers.

use core::ffi::c_void;
use core::mem::size_of;
use core::ptr;

use crate::allocator::arena::ARENA_SLICE_ALIGN;
use crate::internal::{GUARDED_MODE, align_up, words_for_bytes};
use crate::types::{
    Block, HeapMeta, LARGE_MAX_OBJ_SIZE, PAGES_DIRECT, Page, PageQueue, ThreadHeap, ptr_align_down,
};
use crate::types::{
    BlockSize, BlockTag, DirectBin, PaddedSize, PageFlags, PageOwnerId, PagePtr, PageQueuePtr,
    PageThreadId, UsableSize,
};

#[inline(always)]
pub(crate) fn direct_bin_from_size(size: usize) -> DirectBin {
    let idx = words_for_bytes(size);
    crate::internal::alloc_debug_assert!(idx < PAGES_DIRECT);
    crate::internal::alloc_debug_assert!(u16::try_from(idx).is_ok());
    unsafe { DirectBin::new_unchecked(idx as u16) }
}

#[inline(always)]
pub(crate) fn direct_bin_from_padded(padded: PaddedSize) -> DirectBin {
    direct_bin_from_size(padded.get())
}

#[inline]
pub(crate) const fn page_info_size() -> usize {
    align_up(size_of::<Page>(), 16)
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(super) unsafe fn page_xthread_id(page: *const Page) -> PageThreadId {
    unsafe {
        PagePtr::new_unchecked(page.cast_mut())
            .thread_id_cell()
            .load()
    }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(super) unsafe fn page_flags(page: *const Page) -> PageFlags {
    unsafe { page_xthread_id(page) }.flags()
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn page_has_interior_pointers(page: *const Page) -> bool {
    unsafe { page_flags(page) }.contains(PageFlags::HAS_INTERIOR_POINTERS)
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn page_is_abandoned_mapped(page: *const Page) -> bool {
    unsafe { page_xthread_id(page) }.is_abandoned_mapped()
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn page_thread_free(page: *const Page) -> *mut Block {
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
pub(crate) unsafe fn page_is_owned(page: *const Page) -> bool {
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
pub(crate) unsafe fn page_set_has_interior_pointers(page: PagePtr, has_aligned: bool) {
    unsafe {
        page.thread_id_cell()
            .set_flags(PageFlags::HAS_INTERIOR_POINTERS, has_aligned);
    }
}

/// # Safety
/// `page` must point to mutable abandoned-mapped page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn page_clear_abandoned_mapped(page: PagePtr) {
    crate::internal::alloc_debug_assert!(unsafe { page_is_abandoned_mapped(page.as_ptr()) });
    unsafe { page.thread_id_cell().store_owner(PageOwnerId::Abandoned) };
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn page_start(page: *const Page) -> *mut u8 {
    unsafe { (*page).start }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
unsafe fn page_is_in_arena(page: *const Page) -> bool {
    unsafe { (*page).memid.is_arena() }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn page_meta_is_separated(page: *const Page) -> bool {
    unsafe {
        page_is_in_arena(page)
            && page.cast_mut().cast::<c_void>() != ptr_align_down((*page).start, ARENA_SLICE_ALIGN)
    }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn page_slice_start(page: *const Page) -> *mut u8 {
    unsafe {
        if page_meta_is_separated(page) {
            ptr_align_down((*page).start, ARENA_SLICE_ALIGN).cast::<u8>()
        } else {
            page.cast_mut().cast::<u8>()
        }
    }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn page_slice_offset_of(
    page: *const Page,
    offset_relative_to_page_start: usize,
) -> usize {
    unsafe {
        ((*page).start as usize - page_slice_start(page) as usize) + offset_relative_to_page_start
    }
}

#[inline]
pub(crate) unsafe fn page_block_size_typed(page: *const Page) -> BlockSize {
    unsafe { PagePtr::new_unchecked(page.cast_mut()).block_size() }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn page_block_size(page: *const Page) -> usize {
    unsafe { page_block_size_typed(page).get() }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn page_heap(page: *const Page) -> *mut HeapMeta {
    unsafe {
        let mut heap = (*page).heap;
        if heap.is_null() {
            heap = crate::allocator::init::heap_main();
        }
        crate::internal::alloc_debug_assert!(!heap.is_null());
        heap
    }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn page_is_singleton(page: *const Page) -> bool {
    unsafe { Page::reserved_count(page).get() == 1 }
}

#[inline]
pub(crate) unsafe fn page_usable_block_size(page: *const Page) -> UsableSize {
    unsafe { page_block_size_typed(page).usable() }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn page_all_free(page: *const Page) -> bool {
    unsafe {
        crate::internal::alloc_debug_assert!(!page.is_null());
        Page::used_count(page).get() == 0
    }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn page_has_immediate_free(page: *const Page) -> bool {
    unsafe {
        crate::internal::alloc_debug_assert!(!page.is_null());
        !PagePtr::new_unchecked(page.cast_mut()).free().is_empty()
    }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn page_is_expandable(page: *const Page) -> bool {
    unsafe {
        crate::internal::alloc_debug_assert!(!page.is_null());
        let capacity = Page::capacity_count(page);
        let reserved = Page::reserved_count(page);
        crate::internal::alloc_debug_assert!(capacity.get() <= reserved.get());
        capacity.get() < reserved.get()
    }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn page_is_full(page: *const Page) -> bool {
    unsafe {
        let full = Page::reserved_count(page).get() == Page::used_count(page).get();
        let page_ptr = PagePtr::new_unchecked(page.cast_mut());
        crate::internal::alloc_debug_assert!(!full || page_ptr.free().is_empty());
        full
    }
}

/// # Safety
/// `page` must be null or identify live initialized page metadata with stable
/// `reserved` and `used` fields.
#[inline]
pub(crate) unsafe fn page_is_mostly_used(page: *const Page) -> bool {
    if page.is_null() {
        return true;
    }
    let (reserved, used) = unsafe { (Page::reserved_count(page), Page::used_count(page)) };
    let frac = reserved.get() / 8u16;
    reserved.get() - used.get() <= frac
}

#[inline]
pub(crate) unsafe fn page_queue_for_size(
    theap: *const ThreadHeap,
    block_size: BlockSize,
) -> *mut PageQueue {
    unsafe {
        let size = block_size.get();
        let pq = ptr::addr_of!(
            (*(theap as *mut ThreadHeap)).pages[super::bin_from_block_size(block_size).as_usize()]
        )
        .cast_mut();
        if size <= LARGE_MAX_OBJ_SIZE {
            let queue = PageQueuePtr::new_unchecked(pq);
            crate::internal::alloc_debug_assert!(
                queue
                    .block_size()
                    .is_some_and(|block_size| block_size.get() <= LARGE_MAX_OBJ_SIZE)
            );
        }
        pq
    }
}

/// # Safety
/// `block` and `p` must refer to the same allocated block when guarded allocation is enabled.
#[inline]
pub(crate) unsafe fn block_ptr_is_guarded(block: *const Block, p: *const c_void) -> bool {
    unsafe {
        if !GUARDED_MODE {
            return false;
        }
        let offset = p.cast::<u8>().offset_from(block.cast::<u8>());
        offset >= size_of::<Block>() as isize && BlockTag::is_guarded_raw(block)
    }
}
