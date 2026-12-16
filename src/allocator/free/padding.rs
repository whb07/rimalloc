//! Block padding canary verification and shrinking.

use core::cmp;

use crate::allocator::block::BlockPtr;
use crate::allocator::config::{
    DEBUG_PADDING_BYTE, MAX_ALIGN_SIZE, PADDING_CHECK, PADDING_ENABLED,
};
use crate::allocator::options::error_message;
use crate::allocator::page::PagePtr;
use crate::allocator::scalar::DiagnosticError;
use crate::allocator::tracking::{track_mem_defined, track_mem_noaccess};
use crate::internal::alloc_debug_assert;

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

impl PagePtr {
    /// Decode one allocated block's padding trailer into its stored delta and page
    /// usable block size, or `Err(block_size)` if the canary or delta is invalid.
    ///
    /// # Safety
    /// `self` must identify live initialized page metadata and `block` must be the
    /// aligned start of a live allocated block owned by that page.
    pub(super) unsafe fn decode_padding(self, block: BlockPtr) -> Result<DecodedPadding, usize> {
        let (block_size, delta, canary_ok) = unsafe {
            let usable_size = self.usable_block_size();
            let padding =
                crate::allocator::block::PaddingPtr::from_block_usable(block, usable_size);
            let padding_ptr = padding.as_ptr();
            track_mem_defined(padding_ptr, crate::allocator::block::PaddingPtr::SIZE);
            let metadata = padding.read();
            let delta = metadata.delta().get() as usize;
            let canary = metadata.canary().get();
            let keys = self.keys();
            let canary_ok =
                crate::allocator::block::PaddingCanary::from_page_block_keys(self, block, keys)
                    .get()
                    == canary;
            track_mem_noaccess(padding_ptr, crate::allocator::block::PaddingPtr::SIZE);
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
    /// When padding is enabled, `self` must identify live initialized page metadata
    /// and `block` must be the aligned start of a live allocated block owned by that
    /// page.
    pub(crate) unsafe fn shrink_padding(self, block: BlockPtr, min_size: usize) {
        if !PADDING_ENABLED {
            return;
        }

        let decoded = unsafe { self.decode_padding(block) };
        alloc_debug_assert!(decoded.is_ok());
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

        alloc_debug_assert!(bsize >= min_size);
        if bsize < min_size {
            return;
        }

        let new_delta = bsize - min_size;
        alloc_debug_assert!(new_delta < bsize);
        unsafe {
            let padding = crate::allocator::block::PaddingPtr::from_block_usable(
                block,
                crate::allocator::scalar::UsableSize::new(bsize),
            );
            let padding_ptr = padding.as_ptr();
            track_mem_defined(padding_ptr, crate::allocator::block::PaddingPtr::SIZE);
            padding.write_delta(
                crate::allocator::block::PaddingDelta::for_usable(
                    new_delta,
                    crate::allocator::scalar::UsableSize::new(bsize),
                )
                .unwrap_or_else(|| {
                    alloc_debug_assert!(false);
                    crate::allocator::block::PaddingDelta::new_unchecked(new_delta as u32)
                }),
            );
            track_mem_noaccess(padding_ptr, crate::allocator::block::PaddingPtr::SIZE);
        }
    }

    /// # Safety
    ///
    /// `self` must be a live initialized page and `block` must be a live allocated
    /// block owned by that page.
    unsafe fn verify_padding(self, block: BlockPtr) -> Result<(), PaddingFailure> {
        let DecodedPadding {
            block_size: bsize,
            delta,
        } = match unsafe { self.decode_padding(block) } {
            Ok(decoded) => decoded,
            Err(block_size) => {
                return Err(PaddingFailure {
                    block_size,
                    wrong_offset: block_size,
                });
            }
        };
        alloc_debug_assert!(bsize >= delta);
        let size = bsize - delta;
        unsafe {
            if !self.is_huge() {
                let fill = block.as_ptr().cast::<u8>().add(size);
                let maxpad = cmp::min(delta, MAX_ALIGN_SIZE);
                track_mem_defined(fill, maxpad);
                let wrong = core::slice::from_raw_parts(fill, maxpad)
                    .iter()
                    .position(|&b| b != DEBUG_PADDING_BYTE)
                    .map(|i| size + i);
                track_mem_noaccess(fill, maxpad);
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
    /// When padding checks are enabled, `self` must be a live initialized page and
    /// `block` must be a live allocated block owned by that page.
    pub(super) unsafe fn check_padding(self, block: BlockPtr) {
        if !PADDING_ENABLED || !PADDING_CHECK {
            return;
        }

        if let Err(PaddingFailure {
            block_size,
            wrong_offset,
        }) = unsafe { self.verify_padding(block) }
        {
            error_message(
                DiagnosticError::Corruption,
                format_args!(
                    "buffer overflow in theap block {:p} of size {block_size}: write after {wrong_offset} bytes\n",
                    block.as_ptr(),
                ),
            );
        }
    }
}
