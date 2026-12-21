//! Block padding canary verification and shrinking.

use crate::allocator::block::{PaddingCanary, PaddingDelta, PaddingPtr};
use crate::allocator::config::{
    DEBUG_PADDING_BYTE, MAX_ALIGN_SIZE, PADDING_CHECK, PADDING_ENABLED,
};
use crate::allocator::free::validation::LiveBlock;
use crate::allocator::options::error_message;
use crate::allocator::scalar::{DiagnosticError, UsableSize};
use crate::allocator::tracking;
use crate::internal::alloc_debug_assert;
use crate::pal::Pal;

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

impl LiveBlock<'_> {
    /// Decode the block's padding trailer into its stored delta and the page's
    /// usable block size, or `Err(block_size)` if the canary or delta is invalid.
    pub(super) fn decode_padding(self) -> Result<DecodedPadding, usize> {
        let block = self.block();
        // SAFETY: the trailer is the last bytes of the block's usable area, part
        // of the live allocation.
        let (block_size, delta, canary_ok) = unsafe {
            let usable_size = self.page().usable_block_size();
            let padding = PaddingPtr::from_block_usable(block, usable_size);
            let padding_ptr = padding.as_ptr();
            tracking::mem_defined(padding_ptr, PaddingPtr::SIZE);
            let metadata = padding.read();
            let delta = metadata.delta().get() as usize;
            let keys = self.page().keys();
            let canary_ok = PaddingCanary::from_page_block_keys(self.page().ptr(), block, keys)
                == metadata.canary();
            tracking::mem_noaccess(padding_ptr, PaddingPtr::SIZE);
            (usable_size.get(), delta, canary_ok)
        };
        if canary_ok && delta <= block_size {
            Ok(DecodedPadding { block_size, delta })
        } else {
            Err(block_size)
        }
    }

    /// Shrink the padding delta so at least `min_size` bytes are reported
    /// usable, when the page's block size permits it. Any delta is safe: a
    /// decoded one is checked against the block size before it is used.
    #[inline]
    pub(crate) fn shrink_padding(self, min_size: usize) {
        let block = self.block();
        if !PADDING_ENABLED {
            return;
        }

        let decoded = self.decode_padding();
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
        let usable = UsableSize::new(bsize);
        // SAFETY: the trailer is part of the live allocation, which is the
        // caller's.
        unsafe {
            let padding = PaddingPtr::from_block_usable(block, usable);
            let padding_ptr = padding.as_ptr();
            tracking::mem_defined(padding_ptr, PaddingPtr::SIZE);
            padding.write_delta(PaddingDelta::for_usable_or_truncate(new_delta, usable));
            tracking::mem_noaccess(padding_ptr, PaddingPtr::SIZE);
        }
    }

    /// Check the block's padding: the canary, and the fill bytes between the
    /// requested size and the trailer.
    fn verify_padding(self) -> Result<(), PaddingFailure> {
        let block = self.block();
        let DecodedPadding {
            block_size: bsize,
            delta,
        } = match self.decode_padding() {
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
        // SAFETY: `delta <= bsize` was checked, so the fill bytes lie inside the
        // block's usable area, part of the live allocation.
        unsafe {
            if !self.page().is_huge() {
                let fill = block.as_ptr().cast::<u8>().add(size);
                let maxpad = delta.min(MAX_ALIGN_SIZE);
                tracking::mem_defined(fill, maxpad);
                let wrong = core::slice::from_raw_parts(fill, maxpad)
                    .iter()
                    .position(|&b| b != DEBUG_PADDING_BYTE)
                    .map(|i| size + i);
                tracking::mem_noaccess(fill, maxpad);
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

    /// Lock-free padding check returning `true` when padding checks are off or
    /// the canary and fill bytes are intact, without emitting diagnostic output.
    #[inline]
    pub(super) fn verify_padding_ok(self) -> bool {
        if !PADDING_ENABLED || !PADDING_CHECK {
            return true;
        }
        self.verify_padding().is_ok()
    }

    /// Report a corrupted canary or overwritten fill bytes in the block's
    /// padding, when padding checks are on.
    pub(super) fn check_padding<P: Pal>(self) {
        let block = self.block();
        if !PADDING_ENABLED || !PADDING_CHECK {
            return;
        }

        if let Err(PaddingFailure {
            block_size,
            wrong_offset,
        }) = self.verify_padding()
        {
            error_message::<P>(
                DiagnosticError::Corruption,
                format_args!(
                    "buffer overflow in theap block {:p} of size {block_size}: write after {wrong_offset} bytes\n",
                    block.as_ptr(),
                ),
            );
        }
    }
}
