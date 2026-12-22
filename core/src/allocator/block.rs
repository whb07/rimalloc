//! Allocated/free block header, encoded free-list wrappers, and atomic remote-free protocol.

pub(crate) mod atomic;
#[cfg(all(test, not(miri)))]
mod concurrency_models;
pub(crate) mod padding;

use core::marker::PhantomData;
use core::ptr;

use crate::allocator::config::ENCODE_FREELIST;
use crate::allocator::free::{FreeBlock, PoppedBlock};
use crate::allocator::options::error_message;
use crate::allocator::page::{AvailablePage, LocalPage, PagePtr};
use crate::allocator::ptr::{UserPtr, define_ptr_wrapper};
use crate::allocator::scalar::DiagnosticError;
use crate::allocator::tracking;
use crate::internal::GUARDED_MODE;
use crate::pal::Pal;

pub use atomic::{
    AtomicThreadFree, DetachedRemoteList, PublishedRemoteHead, ThreadFreeOwner, ThreadFreeWord,
};
pub(crate) use padding::{Padding, PaddingCanary, PaddingDelta, PaddingPtr};

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Block {
    pub(in crate::allocator::block) next: usize,
}

impl Block {
    /// Byte offset of the encoded link word; the release assembly writes it.
    pub const NEXT_OFFSET: usize = core::mem::offset_of!(Block, next);
}

define_ptr_wrapper!(
    BlockPtr,
    Block,
    "Non-null block pointer, block-aligned for its page",
    new,
    new_unchecked,
    from_non_null,
    as_non_null
);

impl BlockPtr {
    /// Read the next block pointer in `page`'s free list (without a page-map
    /// lookup, since `scan_detached_chain` performs its own range validation
    /// and foreign-link classification).
    ///
    /// # Safety
    /// `self` must be a readable, properly aligned block link under the active
    /// tracking state. `page` must be its live owning page with initialized,
    /// stable encoding keys.
    #[inline(always)]
    pub(crate) unsafe fn next(self, page: PagePtr) -> Option<BlockPtr> {
        let keys = unsafe { page.as_live().keys() };
        BlockPtr::new(unsafe { block_next_with_keys(page, self, keys) })
    }

    /// # Safety
    /// `self` must be a writable, properly aligned block link under the active
    /// tracking state. `page` must be its live owning page with initialized,
    /// stable encoding keys, and `next` must be null or a block in that same
    /// free-list domain.
    #[inline(always)]
    pub(crate) unsafe fn set_next(self, page: PagePtr, next: Option<BlockPtr>) {
        let keys = unsafe { page.as_live().keys() };
        unsafe { set_block_next_with_keys(page, self, next, keys) };
    }

    /// Returns true if `user` is a guarded allocation inside this block.
    ///
    /// # Safety
    /// `self` and `user` must refer to the same allocated block when guarded
    /// allocation is enabled.
    #[inline]
    pub(crate) unsafe fn is_guarded(self, user: UserPtr) -> bool {
        if !GUARDED_MODE {
            return false;
        }
        unsafe {
            let offset = user.as_ptr().offset_from(self.as_ptr().cast::<u8>());
            offset >= core::mem::size_of::<Block>() as isize && BlockTag::is_guarded(self)
        }
    }
}

/// Keys used to encode and decode free-list pointers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct PageKeys([usize; 2]);

impl PageKeys {
    #[inline(always)]
    pub(crate) const fn from_raw(keys: [usize; 2]) -> Self {
        Self(keys)
    }

    #[cfg(any(test, feature = "bench-diagnostics"))]
    pub(crate) const fn disabled() -> Self {
        Self([0, 0])
    }

    #[inline(always)]
    pub(crate) const fn as_raw(&self) -> &[usize; 2] {
        &self.0
    }
}

/// An encoded free-list link word stored inside a free [`Block::next`].
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct EncodedWord(usize);

impl EncodedWord {
    #[inline(always)]
    pub(crate) const fn new(word: usize) -> Self {
        Self(word)
    }

    #[inline(always)]
    pub(crate) const fn get(self) -> usize {
        self.0
    }

    /// Read the raw encoded free-list word stored in a block link.
    ///
    /// # Safety
    /// `block` must point to a valid block whose `next` field is accessible for
    /// the current tracking state.
    #[inline(always)]
    unsafe fn read_from(block: BlockPtr) -> Self {
        let block = block.as_ptr();
        Self(unsafe { (*block).next })
    }

    /// Write the raw encoded free-list word into a block link.
    ///
    /// # Safety
    /// `block` must point to a valid block whose `next` field is accessible for
    /// the current tracking state.
    #[inline(always)]
    unsafe fn write_to(self, block: BlockPtr) {
        let block = block.as_ptr();
        unsafe { (*block).next = self.0 };
    }

    /// Wrap an unencoded raw block pointer as a free-list word.
    #[inline(always)]
    fn from_unencoded(block: Option<BlockPtr>) -> Self {
        Self(block.map_or(0, |b| b.as_ptr().addr()))
    }

    /// Interpret this word as an unencoded raw block pointer, preserving
    /// strict provenance from `provenance`.
    ///
    /// A zero word yields a pointer with address zero, which `is_null` and
    /// `NonNull::new` treat as null. No branch on zero: the compiler cannot
    /// fold one away, and it would cost a compare and select on every pop.
    #[inline(always)]
    fn as_unencoded(self, provenance: *mut Block) -> *mut Block {
        provenance.with_addr(self.0)
    }

    /// Encode a block pointer (or `None` for null) into an encoded word.
    #[inline]
    pub(crate) fn encode_block(
        block: Option<BlockPtr>,
        null_context: PagePtr,
        keys: PageKeys,
    ) -> Self {
        let keys = keys.as_raw();
        let x = match block {
            Some(block) => block.as_ptr().addr(),
            None => null_context.as_ptr().addr(),
        };
        Self::new(
            (x ^ keys[1])
                .rotate_left(keys[0] as u32)
                .wrapping_add(keys[0]),
        )
    }

    /// Decode an encoded block-pointer word, restoring provenance from `provenance`.
    #[inline]
    fn decode_raw(
        self,
        provenance: *mut Block,
        null_context: PagePtr,
        keys: PageKeys,
    ) -> *mut Block {
        let keys = keys.as_raw();
        let decoded_addr = self.0.wrapping_sub(keys[0]).rotate_right(keys[0] as u32) ^ keys[1];
        if decoded_addr == null_context.as_ptr().addr() {
            ptr::null_mut()
        } else {
            provenance.with_addr(decoded_addr)
        }
    }

    /// Decode an encoded block-pointer word back to a `BlockPtr`.
    #[cfg(test)]
    #[inline]
    pub(crate) fn decode_block(
        self,
        provenance: *mut Block,
        null_context: PagePtr,
        keys: PageKeys,
    ) -> Option<BlockPtr> {
        BlockPtr::new(self.decode_raw(provenance, null_context, keys))
    }
}

/// Defines whether a block link is a normal free-list link or guarded.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct BlockTag(usize);

impl BlockTag {
    const ALIGNED: Self = Self(0);
    const GUARDED: Self = Self(!0);

    #[inline(always)]
    pub(crate) unsafe fn write_aligned_to(block: BlockPtr) {
        unsafe { Self::ALIGNED.write_to(block) };
    }

    #[inline(always)]
    pub(crate) unsafe fn write_guarded_to(block: BlockPtr) {
        unsafe { Self::GUARDED.write_to(block) };
    }

    #[inline(always)]
    pub(crate) unsafe fn is_guarded(block: BlockPtr) -> bool {
        let block = block.as_ptr();
        unsafe { (*block).next == Self::GUARDED.0 }
    }

    #[inline(always)]
    unsafe fn write_to(self, block: BlockPtr) {
        let block = block.as_ptr();
        unsafe { (*block).next = self.0 };
    }
}

/// Encodes a 32-bit padding canary with the buffer-adjacent low byte zeroed
/// (all supported targets are little-endian) to catch NUL-terminated string
/// overflows.
#[inline]
pub(super) fn ptr_encode_canary(null: PagePtr, p: BlockPtr, keys: PageKeys) -> u32 {
    (EncodedWord::encode_block(Some(p), null, keys).get() as u32) & 0xFFFF_FF00
}

/// # Safety
/// `page` must point to live initialized page metadata whose `start` field is
/// readable. `block` must be aligned and point to a live, initialized block
/// link word. `keys` must be the exact keys used to encode that list.
#[inline]
unsafe fn block_next_with_keys(page: PagePtr, block: BlockPtr, keys: PageKeys) -> *mut Block {
    unsafe {
        tracking::mem_defined(block.as_ptr(), size_of::<Block>());
    }
    let link = unsafe { EncodedWord::read_from(block) };
    // Derive the decoded next block's provenance from the page start (the
    // page's root mutable backing pointer) rather than `block`, so narrowed
    // provenance from a freed `Box<T>` / `&mut T` / `&Block` is never
    // propagated onto subsequent blocks in the free list.
    let provenance = unsafe { page.as_live().start_raw() }.cast::<Block>();
    let next = if ENCODE_FREELIST {
        link.decode_raw(provenance, page, keys)
    } else {
        link.as_unencoded(provenance)
    };
    unsafe {
        tracking::mem_noaccess(block.as_ptr(), size_of::<Block>());
    }
    next
}

/// # Safety
/// `page` must be the live owning page of `block` and every non-null `next`.
#[inline]
pub(crate) unsafe fn set_block_next_with_keys(
    page: PagePtr,
    block: BlockPtr,
    next: Option<BlockPtr>,
    keys: PageKeys,
) {
    unsafe {
        tracking::mem_undefined(block.as_ptr(), size_of::<Block>());
    }
    let link = if ENCODE_FREELIST {
        EncodedWord::encode_block(next, page, keys)
    } else {
        EncodedWord::from_unencoded(next)
    };
    unsafe { link.write_to(block) };
    unsafe {
        tracking::mem_noaccess(block.as_ptr(), size_of::<Block>());
    }
}

/// The block after `block` on its list, or `Err` with the decoded value when
/// free lists are encoded and it does not lead into `page`'s block area: the
/// link word was overwritten. Reports nothing, so it is the form for callers
/// that must not reach diagnostic output.
///
/// # Safety
/// `page` must be aligned live initialized page metadata with stable geometry,
/// block size, and encoding keys. `block` must be an aligned initialized link
/// node belonging to that page.
#[inline]
pub(crate) unsafe fn block_next_checked(
    page: PagePtr,
    block: BlockPtr,
) -> Result<*mut Block, *mut Block> {
    let keys = unsafe { page.as_live().keys() };
    let next = unsafe { block_next_with_keys(page, block, keys) };
    if ENCODE_FREELIST
        && !next.is_null()
        && !unsafe {
            page.as_live()
                .area()
                .is_some_and(|area| area.contains(next))
        }
    {
        return Err(next);
    }
    Ok(next)
}

/// [`block_next_checked`] that reports a corrupt link and ends the list there.
///
/// # Safety
/// As for [`block_next_checked`].
#[inline]
pub(crate) unsafe fn block_next<P: Pal>(page: PagePtr, block: BlockPtr) -> *mut Block {
    match unsafe { block_next_checked(page, block) } {
        Ok(next) => next,
        Err(bad) => {
            let block_size = unsafe { page.block_size_raw() };
            error_message::<P>(
                DiagnosticError::Corruption,
                format_args!(
                    "corrupted free list entry of size {block_size}b at {:p}: value 0x{:x}\n",
                    block.as_ptr(),
                    bad.addr()
                ),
            );
            ptr::null_mut()
        }
    }
}

/// The available free list of a page. This is `page.free`: the LIFO stack of
/// free blocks served by the allocation fast path.
#[repr(transparent)]
#[derive(Debug)]
#[must_use = "available free-list ownership must be stored or consumed"]
pub struct AvailableFreeList(Option<BlockPtr>);

impl AvailableFreeList {
    #[cfg(any(test, feature = "bench-diagnostics"))]
    #[inline(always)]
    pub(crate) const fn empty() -> Self {
        Self(None)
    }

    #[inline(always)]
    pub(crate) fn from_head(head: BlockPtr) -> Self {
        Self(Some(head))
    }

    #[inline(always)]
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    #[inline(always)]
    pub(crate) fn head(&self) -> Option<BlockPtr> {
        self.0
    }

    /// Return the raw nullable head stored in `(*page).free`.
    #[inline(always)]
    pub(crate) fn as_raw(&self) -> *mut Block {
        self.0.map(BlockPtr::as_ptr).unwrap_or(ptr::null_mut())
    }

    /// Pop a block off the page's available free list, returning the allocated
    /// block and the updated list head. This is the allocation fast path.
    ///
    /// # Safety
    /// `page` must be a valid `AvailablePage`; the caller must subsequently
    /// store the returned list head back into `(*page).free` and increment
    /// `(*page).used`.
    #[cfg(test)]
    #[inline(always)]
    pub(crate) unsafe fn pop_one<P: Pal>(
        page: AvailablePage<'_>,
    ) -> (PoppedBlock, AvailableFreeList) {
        let (block, next_raw) = unsafe { Self::pop_one_raw::<P>(page) };
        (block, AvailableFreeList(BlockPtr::new(next_raw)))
    }

    /// [`Self::pop_one`] returning the decoded next link as is, for
    /// [`crate::allocator::page::PagePtr::set_free_raw`].
    ///
    /// # Safety
    /// Same contract as [`Self::pop_one`].
    #[inline(always)]
    pub(crate) unsafe fn pop_one_raw<P: Pal>(page: AvailablePage<'_>) -> (PoppedBlock, *mut Block) {
        let page_ptr = page.page();
        let head = unsafe { BlockPtr::new_unchecked(page_ptr.free_raw()) };
        let next_raw = unsafe { block_next::<P>(page_ptr, head) };
        (unsafe { PoppedBlock::new_unchecked(head) }, next_raw)
    }

    /// Push a block freed by the page's owner onto the available list, returning
    /// the new list head, so the next allocation reuses it.
    ///
    /// # Safety
    /// `page` must be a valid `LocalPage` whose `free` field matches `self`.
    #[inline(always)]
    pub(crate) unsafe fn push(self, page: &LocalPage<'_>, block: FreeBlock) -> Self {
        let block_ptr = block.as_ptr();
        unsafe { block_ptr.set_next(page.page(), self.0) };
        Self(Some(block_ptr))
    }

    /// Construct from a raw `Block*` head (the value of `(*page).free`).
    #[inline(always)]
    pub(crate) unsafe fn from_raw(head: *mut Block) -> Self {
        Self(BlockPtr::new(head))
    }
}

/// The local free list of a page. This is `page.local_free`: remote frees
/// collected from `xthread_free`.
#[repr(transparent)]
#[derive(Debug)]
#[must_use = "local free-list ownership must be stored or consumed"]
pub(crate) struct LocalFreeList(Option<BlockPtr>);

impl LocalFreeList {
    #[inline(always)]
    pub(crate) const fn empty() -> Self {
        Self(None)
    }

    #[inline(always)]
    pub(crate) fn from_head(head: BlockPtr) -> Self {
        Self(Some(head))
    }

    #[inline(always)]
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    #[inline(always)]
    pub(crate) fn into_available(self) -> AvailableFreeList {
        AvailableFreeList(self.0)
    }

    #[inline(always)]
    pub(crate) fn head(&self) -> Option<BlockPtr> {
        self.0
    }

    /// Return the raw nullable head stored in `(*page).local_free`.
    #[inline(always)]
    pub(crate) fn as_raw(&self) -> *mut Block {
        self.0.map(BlockPtr::as_ptr).unwrap_or(ptr::null_mut())
    }

    /// Construct from a raw `Block*` head (the value of `(*page).local_free`).
    #[inline(always)]
    pub(crate) unsafe fn from_raw(head: *mut Block) -> Self {
        Self(BlockPtr::new(head))
    }
}

/// Zero-cost iterator over an encoded same-page free list.
pub(crate) struct EncodedBlockIter<P: Pal> {
    page: PagePtr,
    current: Option<BlockPtr>,
    _pal: PhantomData<fn() -> P>,
}

impl<P: Pal> EncodedBlockIter<P> {
    /// # Safety
    /// `page` and every block reachable from `head` must remain live, readable,
    /// and unmutated while iterating.
    #[inline(always)]
    pub(crate) unsafe fn new(page: PagePtr, head: Option<BlockPtr>) -> Self {
        Self {
            page,
            current: head,
            _pal: PhantomData,
        }
    }
}

impl<P: Pal> Iterator for EncodedBlockIter<P> {
    type Item = BlockPtr;

    #[inline(always)]
    fn next(&mut self) -> Option<Self::Item> {
        let block = self.current?;
        // SAFETY: caller guarantees the encoded list stays live and well-formed.
        self.current = BlockPtr::new(unsafe { block_next::<P>(self.page, block) });
        Some(block)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::allocator::page::{ActivePage, LocalPage, Page, PagePtr};
    use crate::test_pal::TestPal as P;
    use core::{mem::MaybeUninit, ptr};

    #[test]
    fn encoded_pointer_round_trips_block_and_null() {
        let mut page = MaybeUninit::<Page>::zeroed();
        let mut block = Block::default();
        unsafe {
            let raw_page = page.as_mut_ptr();
            let page_ptr = PagePtr::new_unchecked(raw_page);
            page_ptr.set_keys(PageKeys::from_raw([0x1234_5678, 0x8765_4321]));
            let block_ptr = BlockPtr::new_unchecked(ptr::addr_of_mut!(block));

            let keys = page_ptr.as_live().keys();
            let encoded = EncodedWord::encode_block(Some(block_ptr), page_ptr, keys);
            assert_eq!(
                encoded
                    .decode_block(block_ptr.as_ptr(), page_ptr, keys)
                    .map(BlockPtr::as_ptr),
                Some(block_ptr.as_ptr())
            );

            let encoded_null = EncodedWord::encode_block(None, page_ptr, keys);
            assert!(
                encoded_null
                    .decode_block(block_ptr.as_ptr(), page_ptr, keys)
                    .is_none()
            );
        }
    }

    #[test]
    fn block_tag_explicit_aligned_write_is_not_guarded() {
        let mut block = Block::default();
        unsafe {
            let block_ptr = BlockPtr::new_unchecked(ptr::addr_of_mut!(block));
            BlockTag::write_guarded_to(block_ptr);
            assert!(BlockTag::is_guarded(block_ptr));

            BlockTag::write_aligned_to(block_ptr);
            assert!(!BlockTag::is_guarded(block_ptr));
        }
    }

    #[test]
    fn available_pop_consumes_available_page_witness() {
        let mut page = MaybeUninit::<Page>::zeroed();
        let mut block = Block::default();
        unsafe {
            let raw_page = page.as_mut_ptr();
            let page_ptr = PagePtr::new_unchecked(raw_page);
            page_ptr.set_keys(PageKeys::from_raw([0x1234_5678, 0x8765_4321]));
            page_ptr.set_start_raw(ptr::addr_of_mut!(block).cast());
            page_ptr.as_held().set_free_raw(ptr::addr_of_mut!(block));
            page_ptr
                .as_held()
                .set_used(crate::allocator::scalar::UsedBlockCount::new(0));
            let block_ptr = BlockPtr::new_unchecked(ptr::addr_of_mut!(block));
            block_ptr.set_next(page_ptr, None);

            let active = ActivePage::new_unchecked(page_ptr);
            let available = active
                .try_available()
                .expect("free head creates available page");
            let (allocated, next) = AvailableFreeList::pop_one::<P>(available);

            assert_eq!(allocated.as_ptr().as_ptr(), ptr::addr_of_mut!(block));
            assert!(next.is_empty());
        }
    }

    #[test]
    fn owner_push_requires_free_block_witness() {
        let mut page = MaybeUninit::<Page>::zeroed();
        let mut block = Block::default();
        unsafe {
            let raw_page = page.as_mut_ptr();
            let page_ptr = PagePtr::new_unchecked(raw_page);
            page_ptr.set_keys(PageKeys::from_raw([0x1234_5678, 0x8765_4321]));
            page_ptr.set_start_raw(ptr::addr_of_mut!(block).cast());
            page_ptr.as_held().set_free_raw(ptr::null_mut());

            let local_page = LocalPage::new_unchecked(page_ptr);
            let block_ptr = BlockPtr::new_unchecked(ptr::addr_of_mut!(block));
            let free = FreeBlock::new_unchecked(block_ptr);
            let list = AvailableFreeList::from_raw(ptr::null_mut()).push(&local_page, free);

            assert_eq!(list.as_raw(), block_ptr.as_ptr());
            assert!(block_next::<P>(page_ptr, block_ptr).is_null());
        }
    }

    #[test]
    fn block_next_derives_provenance_from_page_start() {
        let mut page = MaybeUninit::<Page>::zeroed();
        let mut blocks = [Block::default(), Block::default()];
        unsafe {
            let raw_page = page.as_mut_ptr();
            let page_ptr = PagePtr::new_unchecked(raw_page);
            let blocks_base = blocks.as_mut_ptr();
            page_ptr.set_keys(PageKeys::from_raw([0x1234_5678, 0x8765_4321]));
            page_ptr.set_start_raw(blocks_base.cast());

            let second = BlockPtr::new_unchecked(blocks_base.add(1));
            BlockPtr::new_unchecked(blocks_base).set_next(page_ptr, Some(second));

            // Narrow provenance strictly to `blocks[0]`; decoding the link must
            // derive provenance from `page.start` so accessing `blocks[1]` is valid
            // under Miri's strict-provenance / Stacked Borrows rules.
            let keys = page_ptr.as_live().keys();
            let narrowed_first = BlockPtr::new_unchecked(ptr::from_ref(&blocks[0]).cast_mut());
            let decoded = block_next_with_keys(page_ptr, narrowed_first, keys);
            assert_eq!(decoded.addr(), second.as_ptr().addr());
            (*decoded).next = 0xDEAD_BEEF;
            assert_eq!((*decoded).next, 0xDEAD_BEEF);
        }
    }

    #[test]
    fn block_ptr_free_list_link_helpers_delegate_to_encoded_links() {
        let mut raw_page = MaybeUninit::<Page>::zeroed();
        let page = unsafe { PagePtr::new_unchecked(raw_page.as_mut_ptr()) };
        unsafe { page.set_keys(PageKeys::disabled()) };

        let mut first = MaybeUninit::<Block>::zeroed();
        let mut second = MaybeUninit::<Block>::zeroed();
        let first = unsafe { BlockPtr::new_unchecked(first.as_mut_ptr()) };
        let second = unsafe { BlockPtr::new_unchecked(second.as_mut_ptr()) };

        unsafe { first.set_next(page, Some(second)) };
        unsafe {
            assert_eq!(
                first.next(page).map(BlockPtr::as_ptr),
                Some(second.as_ptr())
            );
        }

        unsafe { first.set_next(page, None) };
        unsafe {
            assert!(first.next(page).is_none());
        }
    }
}
