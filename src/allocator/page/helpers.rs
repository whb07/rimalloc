//! Page metadata, block-size, and guarded-block helpers.

use core::ffi::c_void;
use core::mem::size_of;

use crate::internal::{GUARDED_MODE, align_up, words_for_bytes};
use crate::types::{Block, BlockTag, DirectBin, HeapPtr, PAGES_DIRECT, PaddedSize, Page, PagePtr};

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
/// `page` must point to live page metadata owned by this allocator.
#[inline]
pub(crate) unsafe fn page_heap(page: PagePtr) -> HeapPtr {
    unsafe {
        let mut heap = (*page.as_ptr()).heap;
        if heap.is_null() {
            heap = crate::allocator::init::heap_main();
        }
        crate::internal::alloc_debug_assert!(!heap.is_null());
        HeapPtr::new_unchecked(heap)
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
