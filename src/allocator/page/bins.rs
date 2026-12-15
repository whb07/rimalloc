use core::mem::size_of;

use crate::allocator::init::THEAP_EMPTY;
use crate::allocator::stats::BIN_HUGE;
use crate::types::{BIN_FULL, LARGE_MAX_OBJ_WORDS, Page};

use super::{page_block_size_typed, page_is_huge, page_is_in_full};

#[inline(always)]
pub(crate) fn bin_index_for_size(size: usize) -> usize {
    let mut wsize = crate::internal::words_for_bytes(size);
    if wsize <= 8 {
        return if wsize <= 1 { 1 } else { (wsize + 1) & !1 };
    }

    if wsize > LARGE_MAX_OBJ_WORDS {
        return BIN_HUGE;
    }

    wsize -= 1;
    let b = (usize::BITS as usize - 1) - wsize.leading_zeros() as usize;
    let bin = ((b << 2) + ((wsize >> (b - 2)) & 0x03)) - 3;
    crate::internal::alloc_debug_assert!(bin > 0 && bin < BIN_HUGE);
    bin
}

#[inline(always)]
fn bin_from_raw_size(size: usize) -> crate::types::Bin {
    let bin = bin_index_for_size(size);
    crate::internal::alloc_debug_assert!(u16::try_from(bin).is_ok());
    crate::internal::alloc_debug_assert!(bin < crate::types::BIN_COUNT);
    unsafe { crate::types::Bin::new_unchecked(bin as u16) }
}

#[inline(always)]
pub(crate) fn bin_from_padded(padded: crate::types::PaddedSize) -> crate::types::Bin {
    bin_from_raw_size(padded.get())
}

#[inline(always)]
pub(crate) fn bin_from_block_size(block_size: crate::types::BlockSize) -> crate::types::Bin {
    bin_from_raw_size(block_size.get())
}

#[inline(always)]
pub(crate) fn bin_from_usable(usable: crate::types::UsableSize) -> crate::types::Bin {
    bin_from_raw_size(usable.get())
}

#[inline(never)]
pub(crate) fn bin_block_size(bin: usize) -> usize {
    crate::internal::alloc_debug_assert!(bin <= BIN_HUGE);
    unsafe { (*THEAP_EMPTY.as_ptr()).pages[bin].block_size }
}

#[inline(always)]
fn rounded_size_small(padded: crate::types::PaddedSize) -> usize {
    bin_block_size(bin_from_padded(padded).as_usize())
}

pub(crate) fn rounded_alloc_size_typed(size: crate::types::RequestedSize) -> usize {
    if size.get() == 0 {
        return size_of::<usize>();
    }
    let sz = size.effective_size();
    let size = crate::types::RequestedSize::new(sz);
    if sz <= super::LARGE_MAX_OBJ_SIZE {
        let Ok(padded) = size.checked_padded() else {
            return sz;
        };
        rounded_size_small(padded)
    } else if sz <= super::MAX_ALLOC_SIZE {
        let Ok(padded) = size.checked_padded() else {
            return sz;
        };
        let os_page_size = crate::allocator::os::os_page_size_typed().get();
        crate::internal::align_up(padded.get(), os_page_size)
    } else {
        sz
    }
}

#[cfg(any(rimalloc_export_libc_aliases, rimalloc_osx_interpose))]
pub(crate) fn rounded_alloc_size(size: usize) -> usize {
    rounded_alloc_size_typed(crate::types::RequestedSize::new(size))
}

/// Classify a page into its owning thread-heap queue bin.
///
/// # Safety
/// `page` must be nonnull and point to live initialized allocator page
/// metadata. Its full flag and the geometry, MemId, reserved count, and block
/// size used by huge/normal classification must remain readable and stable for
/// the reads reached by the full-then-huge short circuit. A normal page's block
/// size must be nonzero. Page teardown, classification/geometry mutation, and
/// incompatible diagnostic callback reentry are excluded; any diagnostic
/// callback and opaque argument reached by an assertion must remain valid and
/// must not unwind.
#[inline]
pub(crate) unsafe fn page_bin(page: *const Page) -> crate::types::Bin {
    // SAFETY: the caller keeps this live page's initialized full flag stable for the first
    // classification read, which intentionally precedes all huge-page metadata reads.
    let bin = if unsafe { page_is_in_full(page) } {
        BIN_FULL
    } else if unsafe {
        // SAFETY: after the full-page fast path, the caller keeps the page's initialized geometry,
        // MemId, reserved count, and block size live and stable for huge classification.
        page_is_huge(page)
    } {
        BIN_HUGE
    } else {
        // SAFETY: the remaining normal page has a live initialized nonzero block size stable for
        // this read and unchecked typed materialization.
        let block_size = unsafe { page_block_size_typed(page) };
        bin_from_block_size(block_size).as_usize()
    };
    crate::internal::alloc_debug_assert!(bin <= BIN_FULL);
    crate::internal::alloc_debug_assert!(u16::try_from(bin).is_ok());
    // SAFETY: `BIN_FULL` is the last valid bin, and the assertion above proves `bin` fits the
    // fixed queue table and the `u16` representation.
    unsafe { crate::types::Bin::new_unchecked(bin as u16) }
}

/// # Safety
/// `page` must point to page metadata owned by this allocator.
#[inline(never)]
pub(crate) unsafe fn page_stats_bin(page: *const Page) -> usize {
    unsafe {
        let bin = if page_is_huge(page) {
            BIN_HUGE
        } else {
            bin_from_block_size(page_block_size_typed(page)).as_usize()
        };
        crate::internal::alloc_debug_assert!(bin <= BIN_HUGE);
        bin
    }
}
