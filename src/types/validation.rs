//! User pointer validation and block-ownership handoff types.

use super::ptr::{BlockPtr, PagePtr, UserPtr};

/// A freshly popped block from a page's available free list.
#[repr(transparent)]
#[must_use = "allocator state capabilities must be consumed or explicitly returned"]
pub(crate) struct PoppedBlock(BlockPtr);

impl PoppedBlock {
    /// # Safety
    /// `block` must be a valid block freshly popped from a page available free list.
    #[inline(always)]
    pub(in crate::types) unsafe fn new_unchecked(block: BlockPtr) -> Self {
        Self(block)
    }

    #[inline(always)]
    #[cfg(test)]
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
    pub(in crate::types) unsafe fn new_unchecked(block: BlockPtr) -> Self {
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
    BlockStart(BlockPtr),
    Interior {
        block: BlockPtr,
        offset: BlockOffset,
    },
    Guarded {
        block: GuardedBlock,
        offset: BlockOffset,
    },
}

/// Block facts derived from a validated pointer location.
#[derive(PartialEq, Eq, Debug)]
#[must_use = "allocator state capabilities must be consumed or explicitly returned"]
pub(crate) struct LocatedBlock {
    block: BlockPtr,
    was_guarded: WasGuarded,
    offset: BlockOffset,
}

impl LocatedBlock {
    #[inline(always)]
    pub(crate) fn block(&self) -> BlockPtr {
        self.block
    }

    #[inline(always)]
    pub(crate) fn was_guarded(&self) -> WasGuarded {
        self.was_guarded
    }

    #[inline(always)]
    pub(crate) fn offset(&self) -> BlockOffset {
        self.offset
    }
}

impl PointerLocation {
    #[inline(always)]
    pub(crate) fn located_block(self) -> LocatedBlock {
        match self {
            PointerLocation::BlockStart(block) => LocatedBlock {
                block,
                was_guarded: WasGuarded::No,
                offset: BlockOffset(0),
            },
            PointerLocation::Interior { block, offset } => LocatedBlock {
                block,
                was_guarded: WasGuarded::No,
                offset,
            },
            PointerLocation::Guarded { block, offset } => LocatedBlock {
                block: block.block(),
                was_guarded: WasGuarded::Yes,
                offset,
            },
        }
    }
}

/// Result of a user pointer lookup.
pub(crate) enum PointerLookup {
    Null,
    Valid(ValidPointerLookup),
    Invalid,
}

#[must_use = "allocator state capabilities must be consumed or explicitly returned"]
pub(crate) struct ValidPointerLookup {
    user: UserPtr,
    page: PagePtr,
    location: PointerLocation,
}

impl ValidPointerLookup {
    #[inline(always)]
    pub(crate) fn into_parts(self) -> (UserPtr, PagePtr, PointerLocation) {
        (self.user, self.page, self.location)
    }
}

impl PointerLookup {
    #[inline(always)]
    pub(crate) fn valid(user: UserPtr, page: PagePtr, location: PointerLocation) -> Self {
        Self::Valid(ValidPointerLookup {
            user,
            page,
            location,
        })
    }

    #[inline(always)]
    pub(crate) fn prepare_free(self) -> Option<ValidatedFree> {
        let PointerLookup::Valid(valid) = self else {
            return None;
        };
        let (user, page, location) = valid.into_parts();
        let located = location.located_block();
        let block = BlockForFree::new(located.block(), located.was_guarded());
        Some(ValidatedFree { user, page, block })
    }
}

/// Indicates whether a block was guarded before being passed to free.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum WasGuarded {
    No,
    Yes,
}

/// A block that has been completely validated and is ready for the typed free path.
#[must_use = "allocator state capabilities must be consumed or explicitly returned"]
pub(crate) struct BlockForFree {
    block: BlockPtr,
    was_guarded: WasGuarded,
}

impl BlockForFree {
    fn new(block: BlockPtr, was_guarded: WasGuarded) -> Self {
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
            was_guarded: WasGuarded::No,
        }
    }

    pub(crate) fn block(&self) -> BlockPtr {
        self.block
    }

    pub(crate) fn was_guarded(&self) -> WasGuarded {
        self.was_guarded
    }

    pub(crate) fn is_guarded(&self) -> bool {
        self.was_guarded == WasGuarded::Yes
    }

    #[inline(always)]
    pub(crate) fn into_free_block(self) -> FreeBlock {
        unsafe { FreeBlock::new_unchecked(self.block) }
    }
}

/// A fully validated free request ready to be routed.
#[must_use = "allocator state capabilities must be consumed or explicitly returned"]
pub(crate) struct ValidatedFree {
    pub(crate) user: UserPtr,
    pub(crate) page: PagePtr,
    pub(crate) block: BlockForFree,
}

impl ValidatedFree {
    #[cfg(test)]
    pub(crate) fn user(&self) -> UserPtr {
        self.user
    }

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
mod tests;
