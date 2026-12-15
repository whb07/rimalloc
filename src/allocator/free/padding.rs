//! Block padding canary verification and shrinking.

use core::cmp;
use core::ffi::c_void;

use crate::allocator::options::_mi_error_message_fmt;
use crate::allocator::page::{mi_page_is_huge, mi_page_usable_block_size};
use crate::allocator::tracking::{mi_track_mem_defined, mi_track_mem_noaccess};
use crate::types::freelist_wrappers::mi_page_keys;
use crate::types::{
    Block, DiagnosticError, MI_DEBUG_PADDING, MI_MAX_ALIGN_SIZE, MI_PADDING, MI_PADDING_CHECK,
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
pub(super) unsafe fn mi_page_decode_padding(
    page: *const Page,
    block: *const Block,
) -> Result<DecodedPadding, usize> {
    let (block_size, delta, canary_ok) = unsafe {
        let page_ptr = crate::types::PagePtr::new_unchecked(page.cast_mut());
        let block_ptr = crate::types::BlockPtr::new_unchecked(block.cast_mut());
        let usable_size = mi_page_usable_block_size(page);
        let padding = crate::types::PaddingPtr::from_block_usable(block_ptr, usable_size);
        let padding_ptr = padding.as_ptr();
        mi_track_mem_defined(
            padding_ptr.cast::<c_void>(),
            crate::types::PaddingPtr::SIZE,
        );
        let metadata = padding.read();
        let delta = metadata.delta().get() as usize;
        let canary = metadata.canary().get();
        let keys = crate::types::PageKeys::from_raw(mi_page_keys(page));
        let canary_ok =
            crate::types::PaddingCanary::from_page_block_keys(page_ptr, block_ptr, keys).get()
                == canary;
        mi_track_mem_noaccess(
            padding_ptr.cast::<c_void>(),
            crate::types::PaddingPtr::SIZE,
        );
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
pub(crate) unsafe fn _mi_padding_shrink(
    page: *const Page,
    block: *const Block,
    min_size: usize,
) {
    if !MI_PADDING {
        return;
    }

    let decoded = unsafe { mi_page_decode_padding(page, block) };
    crate::internal::mi_assert_internal!(decoded.is_ok());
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

    crate::internal::mi_assert_internal!(bsize >= min_size);
    if bsize < min_size {
        return;
    }

    let new_delta = bsize - min_size;
    crate::internal::mi_assert_internal!(new_delta < bsize);
    unsafe {
        let padding = crate::types::PaddingPtr::from_block_usable(
            crate::types::BlockPtr::new_unchecked(block.cast_mut()),
            crate::types::UsableSize::new(bsize),
        );
        let padding_ptr = padding.as_ptr();
        mi_track_mem_defined(
            padding_ptr.cast::<c_void>(),
            crate::types::PaddingPtr::SIZE,
        );
        padding.write_delta(
            crate::types::PaddingDelta::for_usable(
                new_delta,
                crate::types::UsableSize::new(bsize),
            )
            .unwrap_or_else(|| {
                crate::internal::mi_assert_internal!(false);
                crate::types::PaddingDelta::new_unchecked(new_delta as u32)
            }),
        );
        mi_track_mem_noaccess(
            padding_ptr.cast::<c_void>(),
            crate::types::PaddingPtr::SIZE,
        );
    }
}

/// # Safety
///
/// `page` must be a live initialized page and `block` must be a live allocated
/// block owned by that page.
unsafe fn mi_verify_padding(
    page: *const Page,
    block: *const Block,
) -> Result<(), PaddingFailure> {
    let DecodedPadding {
        block_size: bsize,
        delta,
    } = match unsafe { mi_page_decode_padding(page, block) } {
        Ok(decoded) => decoded,
        Err(block_size) => {
            return Err(PaddingFailure {
                block_size,
                wrong_offset: block_size,
            });
        }
    };
    crate::internal::mi_assert_internal!(bsize >= delta);
    let size = bsize - delta;
    unsafe {
        if !mi_page_is_huge(page) {
            let fill = block.cast::<u8>().add(size);
            let maxpad = cmp::min(delta, MI_MAX_ALIGN_SIZE);
            mi_track_mem_defined(fill.cast_mut().cast::<c_void>(), maxpad);
            let wrong = core::slice::from_raw_parts(fill, maxpad)
                .iter()
                .position(|&b| b != MI_DEBUG_PADDING)
                .map(|i| size + i);
            mi_track_mem_noaccess(fill.cast_mut().cast::<c_void>(), maxpad);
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
pub(super) unsafe fn mi_check_padding(page: *const Page, block: *const Block) {
    if !MI_PADDING || !MI_PADDING_CHECK {
        return;
    }

    if let Err(PaddingFailure {
        block_size,
        wrong_offset,
    }) = unsafe { mi_verify_padding(page, block) }
    {
        _mi_error_message_fmt(
            DiagnosticError::Corruption,
            format_args!(
                "buffer overflow in theap block {block:p} of size {block_size}: write after {wrong_offset} bytes\n"
            ),
        );
    }
}
