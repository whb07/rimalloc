//! Block padding canary verification and shrinking.

use core::cmp;
use core::ffi::c_void;

use crate::allocator::options::error_message;
use crate::allocator::page::{page_is_huge, page_usable_block_size};
use crate::allocator::tracking::{track_mem_defined, track_mem_noaccess};
use crate::types::{
    Block, DEBUG_PADDING_BYTE, DiagnosticError, MAX_ALIGN_SIZE, PADDING_CHECK, PADDING_ENABLED,
    Page,
};

/// Validated padding metadata decoded from an allocated block's trailer.
pub(super) struct DecodedPadding {
    pub(super) block_size: usize,
    pub(super) delta: usize,
}

/// Detected padding corruption or buffer overflow details.
struct PaddingFailure {
    block_size: usize,
    wrong_offset: usize,
}

/// Decode one allocated block's padding trailer into its stored delta and page
/// usable block size, or `Err(block_size)` if the canary or delta is invalid.
///
/// # Safety
/// `page` must identify live initialized page metadata and `block` must be the
/// aligned start of a live allocated block owned by that page.
pub(super) unsafe fn decode_padding(
    page: *const Page,
    block: *const Block,
) -> Result<DecodedPadding, usize> {
    let (block_size, delta, canary_ok) = unsafe {
        let page_ptr = crate::types::PagePtr::new_unchecked(page.cast_mut());
        let block_ptr = crate::types::BlockPtr::new_unchecked(block.cast_mut());
        let usable_size = page_usable_block_size(page);
        let padding = crate::types::PaddingPtr::from_block_usable(block_ptr, usable_size);
        let padding_ptr = padding.as_ptr();
        track_mem_defined(padding_ptr.cast::<c_void>(), crate::types::PaddingPtr::SIZE);
        let metadata = padding.read();
        let delta = metadata.delta().get() as usize;
        let canary = metadata.canary().get();
        let keys = Page::keys(page);
        let canary_ok =
            crate::types::PaddingCanary::from_page_block_keys(page_ptr, block_ptr, keys).get()
                == canary;
        track_mem_noaccess(padding_ptr.cast::<c_void>(), crate::types::PaddingPtr::SIZE);
        (usable_size.get(), delta, canary_ok)
    };
    if canary_ok && delta <= block_size {
        Ok(DecodedPadding { block_size, delta })
    } else {
        Err(block_size)
    }
}

#[inline]
/// Shrink the logical padding delta so at least `min_size` bytes are reported
/// usable when the page's physical block size permits it.
///
/// # Safety
/// When padding is enabled, `page` must identify live initialized page metadata
/// and `block` must be the aligned start of a live allocated block owned by that
/// page.
pub(crate) unsafe fn shrink_padding(page: *const Page, block: *const Block, min_size: usize) {
    if !PADDING_ENABLED {
        return;
    }

    let decoded = unsafe { decode_padding(page, block) };
    crate::internal::alloc_debug_assert!(decoded.is_ok());
    let Ok(DecodedPadding {
        block_size: bsize,
        delta,
    }) = decoded
    else {
        return;
    };
    if (bsize - delta) >= min_size {
        return;
    }

    crate::internal::alloc_debug_assert!(bsize >= min_size);
    if bsize < min_size {
        return;
    }

    let new_delta = bsize - min_size;
    crate::internal::alloc_debug_assert!(new_delta < bsize);
    unsafe {
        let padding = crate::types::PaddingPtr::from_block_usable(
            crate::types::BlockPtr::new_unchecked(block.cast_mut()),
            crate::types::UsableSize::new(bsize),
        );
        let padding_ptr = padding.as_ptr();
        track_mem_defined(padding_ptr.cast::<c_void>(), crate::types::PaddingPtr::SIZE);
        padding.write_delta(
            crate::types::PaddingDelta::for_usable(new_delta, crate::types::UsableSize::new(bsize))
                .unwrap_or_else(|| {
                    crate::internal::alloc_debug_assert!(false);
                    crate::types::PaddingDelta::new_unchecked(new_delta as u32)
                }),
        );
        track_mem_noaccess(padding_ptr.cast::<c_void>(), crate::types::PaddingPtr::SIZE);
    }
}

/// # Safety
///
/// `page` must be a live initialized page and `block` must be a live allocated
/// block owned by that page.
unsafe fn verify_padding(page: *const Page, block: *const Block) -> Result<(), PaddingFailure> {
    let DecodedPadding {
        block_size: bsize,
        delta,
    } = match unsafe { decode_padding(page, block) } {
        Ok(decoded) => decoded,
        Err(block_size) => {
            return Err(PaddingFailure {
                block_size,
                wrong_offset: block_size,
            });
        }
    };
    crate::internal::alloc_debug_assert!(bsize >= delta);
    let size = bsize - delta;
    unsafe {
        if !page_is_huge(page) {
            let fill = block.cast::<u8>().add(size);
            let maxpad = cmp::min(delta, MAX_ALIGN_SIZE);
            track_mem_defined(fill.cast_mut().cast::<c_void>(), maxpad);
            let wrong = core::slice::from_raw_parts(fill, maxpad)
                .iter()
                .position(|&b| b != DEBUG_PADDING_BYTE)
                .map(|i| size + i);
            track_mem_noaccess(fill.cast_mut().cast::<c_void>(), maxpad);
            if let Some(wrong_offset) = wrong {
                return Err(PaddingFailure {
                    block_size: size,
                    wrong_offset,
                });
            }
        }
    }
    Ok(())
}

/// # Safety
///
/// When padding checks are enabled, `page` must be a live initialized page and
/// `block` must be a live allocated block owned by that page.
pub(super) unsafe fn check_padding(page: *const Page, block: *const Block) {
    if !PADDING_ENABLED || !PADDING_CHECK {
        return;
    }

    if let Err(PaddingFailure {
        block_size,
        wrong_offset,
    }) = unsafe { verify_padding(page, block) }
    {
        error_message(
            DiagnosticError::Corruption,
            format_args!(
                "buffer overflow in theap block {block:p} of size {block_size}: write after {wrong_offset} bytes\n"
            ),
        );
    }
}
