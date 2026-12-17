//! Validated free-block and pointer-location witnesses.

use crate::allocator::block::BlockPtr;
use crate::allocator::page::PagePtr;
use crate::allocator::ptr::UserPtr;

#[repr(transparent)]
#[must_use = "allocator state capabilities must be consumed or explicitly returned"]
pub(crate) struct PoppedBlock(BlockPtr);

impl PoppedBlock {
    /// # Safety
    /// `block` must be a valid block freshly popped from a page available free list.
    #[inline(always)]
    pub(crate) unsafe fn new_unchecked(block: BlockPtr) -> Self {
        Self(block)
    }

    #[inline(always)]
    #[cfg(any(test, rimalloc_model_trace))]
    pub(crate) fn as_ptr(&self) -> BlockPtr {
        self.0
    }

    #[inline(always)]
    pub(crate) fn into_ptr(self) -> BlockPtr {
        self.0
    }
}

/// A validated block ready to be linked back onto a page free list.
#[repr(transparent)]
#[must_use = "allocator state capabilities must be consumed or explicitly returned"]
pub(crate) struct FreeBlock(BlockPtr);

impl FreeBlock {
    /// # Safety
    /// `block` must be a valid block that has completed pointer validation and
    /// is ready to be linked onto a free list.
    #[inline(always)]
    pub(crate) unsafe fn new_unchecked(block: BlockPtr) -> Self {
        Self(block)
    }

    #[inline(always)]
    pub(crate) fn as_ptr(&self) -> BlockPtr {
        self.0
    }
}

/// Offset from the start of a block.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct BlockOffset(pub(crate) usize);

/// Represents a guarded block that needs special handling.
#[repr(transparent)]
#[derive(PartialEq, Eq, Debug)]
#[must_use = "allocator state capabilities must be consumed or explicitly returned"]
pub(crate) struct GuardedBlock(BlockPtr);

impl GuardedBlock {
    /// # Safety
    /// `block` must have been classified as guarded by the allocator's guarded
    /// block tag or guarded-pointer predicate.
    #[inline(always)]
    pub(crate) unsafe fn after_guarded_detection(block: BlockPtr) -> Self {
        Self(block)
    }

    #[inline(always)]
    pub(crate) fn block(&self) -> BlockPtr {
        self.0
    }
}

/// Location of a pointer within a block.
#[must_use = "allocator state capabilities must be consumed or explicitly returned"]
pub(crate) enum PointerLocation {
    /// A non-guarded block; `offset` is 0 for a block-start pointer.
    Interior {
        block: BlockPtr,
        offset: BlockOffset,
    },
    Guarded {
        block: GuardedBlock,
        offset: BlockOffset,
    },
}

impl PointerLocation {
    #[inline(always)]
    pub(crate) fn block(&self) -> BlockPtr {
        match self {
            Self::Interior { block, .. } => *block,
            Self::Guarded { block, .. } => block.block(),
        }
    }

    #[inline(always)]
    pub(crate) fn is_guarded(&self) -> bool {
        matches!(self, Self::Guarded { .. })
    }

    #[inline(always)]
    pub(crate) fn offset(&self) -> BlockOffset {
        match self {
            Self::Interior { offset, .. } | Self::Guarded { offset, .. } => *offset,
        }
    }
}

/// Result of a user pointer lookup.
pub(crate) enum PointerLookup {
    Null,
    Valid {
        user: UserPtr,
        page: PagePtr,
        location: PointerLocation,
    },
    Invalid,
}

/// A block that has been completely validated and is ready for the typed free path.
#[must_use = "allocator state capabilities must be consumed or explicitly returned"]
pub(crate) struct BlockForFree {
    block: BlockPtr,
    was_guarded: bool,
}

impl BlockForFree {
    /// # Safety
    /// `block` must be the validated block start of a live allocation ready to
    /// be freed, and `was_guarded` must truthfully reflect whether it came from
    /// a guarded allocation.
    #[inline(always)]
    pub(crate) unsafe fn new(block: BlockPtr, was_guarded: bool) -> Self {
        Self { block, was_guarded }
    }

    /// # Safety
    /// `block` must be the exact start of a live, non-guarded block that is
    /// ready to be freed. This is only for release fast paths that have already
    /// ruled out interior-pointer and guarded-page modes.
    #[inline(always)]
    pub(crate) unsafe fn from_block_start_unchecked(block: BlockPtr) -> Self {
        Self {
            block,
            was_guarded: false,
        }
    }

    #[inline(always)]
    pub(crate) fn block(&self) -> BlockPtr {
        self.block
    }

    #[inline(always)]
    pub(crate) fn is_guarded(&self) -> bool {
        self.was_guarded
    }

    #[inline(always)]
    pub(crate) fn into_free_block(self) -> FreeBlock {
        unsafe { FreeBlock::new_unchecked(self.block) }
    }
}

/// A fully validated free request ready to be routed.
#[must_use = "allocator state capabilities must be consumed or explicitly returned"]
pub(crate) struct ValidatedFree {
    pub(crate) page: PagePtr,
    pub(crate) block: BlockForFree,
}

impl ValidatedFree {
    #[cfg(test)]
    pub(crate) fn page(&self) -> PagePtr {
        self.page
    }

    #[cfg(test)]
    pub(crate) fn block(&self) -> &BlockForFree {
        &self.block
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::allocator::block::Block;
    use crate::allocator::page::Page;
    use core::mem::MaybeUninit;

    #[test]
    fn guarded_pointer_lookup_preserves_guarded_location_fields() {
        let mut raw_page = MaybeUninit::<Page>::zeroed();
        let mut raw_block = Block::default();
        let mut raw_user = 0usize;

        let page = unsafe { PagePtr::new_unchecked(raw_page.as_mut_ptr()) };
        let block = unsafe { BlockPtr::new_unchecked(core::ptr::addr_of_mut!(raw_block)) };
        let user = unsafe { UserPtr::new_unchecked(core::ptr::addr_of_mut!(raw_user).cast()) };
        let guarded = unsafe { GuardedBlock::after_guarded_detection(block) };

        let lookup = PointerLookup::Valid {
            user,
            page,
            location: PointerLocation::Guarded {
                block: guarded,
                offset: BlockOffset(8),
            },
        };

        let PointerLookup::Valid {
            user: got_user,
            page: got_page,
            location,
        } = lookup
        else {
            panic!("expected valid lookup");
        };

        assert_eq!(got_page.as_ptr(), page.as_ptr());
        assert_eq!(got_user.as_ptr(), user.as_ptr());
        assert_eq!(location.block().as_ptr(), block.as_ptr());
        assert!(location.is_guarded());
        assert_eq!(location.offset(), BlockOffset(8));
    }
}
