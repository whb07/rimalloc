//! Validated free-block and pointer-location witnesses.

use crate::allocator::block::BlockPtr;
use crate::allocator::page::{PagePtr, PageRef};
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

/// A pointer into a live allocation, with the page that allocation is in.
///
/// Made once, where the allocation's owner hands the pointer in (a free, a
/// reallocation, a size query) or where the allocator has just made the
/// allocation. For `'a` nobody else frees or reallocates the allocation, which
/// also keeps its page live.
///
/// Not `Copy`: locating the allocation consumes it, so one pointer cannot be
/// turned into two frees.
#[must_use = "allocator state capabilities must be consumed or explicitly returned"]
pub(crate) struct LivePtr<'a> {
    page: PageRef<'a>,
    user: UserPtr,
}

impl<'a> LivePtr<'a> {
    /// # Safety
    /// `user` must point into a block of `page` that is currently allocated: at
    /// its start, or anywhere in it if the page has interior pointers. For `'a`
    /// the page must stay live and the caller must be the only one that frees,
    /// reallocates or resizes that allocation. (A free of a block that is
    /// already free breaks this; the configurations that check pointers catch
    /// most such frees before anything is written, see `validate_pointer`.)
    #[inline(always)]
    pub(crate) unsafe fn new_unchecked(page: PagePtr, user: UserPtr) -> Self {
        Self {
            // SAFETY: a page with a live allocation is set up and stays live.
            page: unsafe { PageRef::new_unchecked(page) },
            user,
        }
    }

    #[inline(always)]
    pub(crate) fn page(&self) -> PageRef<'a> {
        self.page
    }

    #[inline(always)]
    pub(crate) fn user(&self) -> UserPtr {
        self.user
    }
}

/// The block of a live allocation, with its page: where the allocation
/// starts, and whether it is a guarded one.
///
/// What [`LivePtr`] says about the allocation holds here too, so the block's
/// own bytes (its padding trailer, its guard page) may be read and marked.
/// It can be copied: nothing safe turns it into a free.
#[derive(Clone, Copy)]
pub(crate) struct LiveBlock<'a> {
    page: PageRef<'a>,
    block: BlockPtr,
    guarded: bool,
}

impl<'a> LiveBlock<'a> {
    /// # Safety
    /// `block` must be the start of a block of `page` that is currently
    /// allocated, and `guarded` must say whether it is a guarded allocation.
    /// For `'a` the caller must be the only one that frees, reallocates or
    /// resizes that allocation.
    #[inline(always)]
    pub(crate) unsafe fn new_unchecked(page: PageRef<'a>, block: BlockPtr, guarded: bool) -> Self {
        Self {
            page,
            block,
            guarded,
        }
    }

    #[inline(always)]
    pub(crate) fn page(self) -> PageRef<'a> {
        self.page
    }

    #[inline(always)]
    pub(crate) fn block(self) -> BlockPtr {
        self.block
    }

    #[inline(always)]
    pub(crate) fn is_guarded(self) -> bool {
        self.guarded
    }
}

/// A user pointer located in its allocation: the allocation's block, and how
/// far into it the pointer is (zero for a pointer to the block's start). Not
/// `Copy`, like the [`LivePtr`] it is made from.
#[must_use = "allocator state capabilities must be consumed or explicitly returned"]
pub(crate) struct LocatedPtr<'a> {
    block: LiveBlock<'a>,
    user: UserPtr,
    offset: BlockOffset,
}

impl<'a> LocatedPtr<'a> {
    /// # Safety
    /// `user` must be `offset` bytes into `block`'s allocation, and the caller
    /// must hold the [`LivePtr`] for `user` (which this replaces).
    #[inline(always)]
    pub(crate) unsafe fn new_unchecked(
        block: LiveBlock<'a>,
        user: UserPtr,
        offset: BlockOffset,
    ) -> Self {
        Self {
            block,
            user,
            offset,
        }
    }

    #[inline(always)]
    pub(crate) fn live_block(&self) -> LiveBlock<'a> {
        self.block
    }

    #[inline(always)]
    pub(crate) fn page(&self) -> PageRef<'a> {
        self.block.page()
    }

    #[inline(always)]
    pub(crate) fn user(&self) -> UserPtr {
        self.user
    }

    #[inline(always)]
    pub(crate) fn block(&self) -> BlockPtr {
        self.block.block()
    }

    #[inline(always)]
    pub(crate) fn is_guarded(&self) -> bool {
        self.block.is_guarded()
    }

    #[inline(always)]
    pub(crate) fn offset(&self) -> BlockOffset {
        self.offset
    }
}

/// Result of a user pointer lookup.
pub(crate) enum PointerLookup<'a> {
    Null,
    Valid(LocatedPtr<'a>),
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

/// A live block ready to be freed: located, and with its guard page (if it
/// has one) made writable again. Not `Copy`: freeing consumes it.
#[must_use = "allocator state capabilities must be consumed or explicitly returned"]
pub(crate) struct ValidatedFree<'a> {
    block: LiveBlock<'a>,
}

impl<'a> ValidatedFree<'a> {
    /// # Safety
    /// If `block` is guarded, its guard page must have been unprotected.
    #[inline(always)]
    pub(crate) unsafe fn new_unchecked(block: LiveBlock<'a>) -> Self {
        Self { block }
    }

    #[inline(always)]
    pub(crate) fn page(&self) -> PageRef<'a> {
        self.block.page()
    }

    #[cfg(test)]
    pub(crate) fn block(&self) -> LiveBlock<'a> {
        self.block
    }

    /// The block, for the page-side free operations.
    #[inline(always)]
    pub(crate) fn into_block(self) -> BlockForFree {
        // SAFETY: a validated free is the start of a live allocation, and
        // carries whether it is guarded.
        unsafe { BlockForFree::new(self.block.block(), self.block.is_guarded()) }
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
        let live_block = unsafe { LiveBlock::new_unchecked(page.as_live(), block, true) };
        let located = unsafe { LocatedPtr::new_unchecked(live_block, user, BlockOffset(8)) };

        let lookup = PointerLookup::Valid(located);
        let PointerLookup::Valid(located) = lookup else {
            panic!("expected valid lookup");
        };

        assert_eq!(located.page().ptr().as_ptr(), page.as_ptr());
        assert_eq!(located.user().as_ptr(), user.as_ptr());
        assert_eq!(located.block().as_ptr(), block.as_ptr());
        assert!(located.is_guarded());
        assert_eq!(located.offset(), BlockOffset(8));
    }
}
