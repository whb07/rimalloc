//! Free-list encoding, block links, and typed free-list handles (`AvailableFreeList`, `LocalFreeList`).
//!
//! All free-list link decoding preserves strict pointer provenance by deriving
//! each next-block pointer from the owning page's root backing pointer
//! (`Page::start`) via `ptr::with_addr`.

use core::{ffi::c_void, mem::size_of, ptr};

use super::constants::{Block, MI_ENCODE_FREELIST, Page};
use super::page_states::{AvailablePage, LocalPage};
use super::ptr::{BlockPtr, PagePtr};
use super::scalar::DiagnosticError;
use super::validation::{FreeBlock, PoppedBlock};
use crate::allocator::options::_mi_error_message_fmt;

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
    unsafe fn read_from_raw(block: *const Block) -> Self {
        Self(unsafe { (*block.cast_mut()).next })
    }

    /// Write the raw encoded free-list word into a block link.
    ///
    /// # Safety
    /// `block` must point to a valid block whose `next` field is accessible for
    /// the current tracking state.
    #[inline(always)]
    unsafe fn write_to_raw(self, block: BlockPtr) {
        unsafe { (*block.as_ptr()).next = self.0 };
    }

    /// Wrap an unencoded raw block pointer as a free-list word.
    #[inline(always)]
    fn from_unencoded(block: *const Block) -> Self {
        Self(block.addr())
    }

    /// Interpret this word as an unencoded raw block pointer, preserving
    /// strict provenance from `provenance`.
    #[inline(always)]
    fn as_unencoded(self, provenance: *mut Block) -> *mut Block {
        if self.0 == 0 {
            ptr::null_mut()
        } else {
            provenance.with_addr(self.0)
        }
    }

    /// Encode a block pointer (or `None` for null) into an encoded word.
    #[inline]
    pub(crate) fn encode_block(
        block: Option<BlockPtr>,
        null_context: PagePtr,
        keys: PageKeys,
    ) -> Self {
        let p = block
            .map(|b| b.as_ptr().cast::<c_void>())
            .unwrap_or(ptr::null_mut());
        mi_ptr_encode(null_context.as_ptr().cast(), p, keys.as_raw())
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
        let raw = mi_ptr_decode(
            null_context.as_ptr().cast(),
            provenance.cast(),
            self,
            keys.as_raw(),
        );
        BlockPtr::new(raw.cast())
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
    pub(crate) unsafe fn is_guarded_raw(block: *const Block) -> bool {
        unsafe { (*block.cast_mut()).next == Self::GUARDED.0 }
    }

    #[inline(always)]
    unsafe fn write_to(self, block: BlockPtr) {
        unsafe { (*block.as_ptr()).next = self.0 };
    }
}

/// Decodes an encoded pointer word, restoring provenance from `provenance`.
#[inline]
pub(crate) fn mi_ptr_decode(
    null: *const c_void,
    provenance: *mut c_void,
    x: EncodedWord,
    keys: &[usize; 2],
) -> *mut c_void {
    let decoded_addr = x.get().wrapping_sub(keys[0]).rotate_right(keys[0] as u32) ^ keys[1];
    if decoded_addr == null.addr() {
        ptr::null_mut()
    } else {
        provenance.with_addr(decoded_addr)
    }
}

/// Encodes a nullable pointer against page null sentinel `null` and `keys`.
#[inline]
pub(crate) fn mi_ptr_encode(
    null: *const c_void,
    p: *const c_void,
    keys: &[usize; 2],
) -> EncodedWord {
    let x = if p.is_null() { null.addr() } else { p.addr() };
    EncodedWord::new((x ^ keys[1]).rotate_left(keys[0] as u32).wrapping_add(keys[0]))
}

/// Encodes a 32-bit padding canary with the buffer-adjacent byte zeroed to
/// catch NUL-terminated string overflows.
#[inline]
pub(crate) fn mi_ptr_encode_canary(
    null: *const c_void,
    p: *const c_void,
    keys: &[usize; 2],
) -> u32 {
    let x = mi_ptr_encode(null, p, keys).get() as u32;
    if cfg!(target_endian = "big") {
        x & 0x00FF_FFFF
    } else {
        x & 0xFFFF_FF00
    }
}

/// # Safety
/// `p` must resolve to live initialized allocator page metadata with stable,
/// valid block-area geometry. `q` is compared by exposed address only and need
/// not be dereferenceable.
#[inline]
pub(crate) unsafe fn mi_is_in_same_page(p: *const c_void, q: *const c_void) -> bool {
    let page = unsafe { crate::allocator::page_map::_mi_ptr_page(p) };
    unsafe { PagePtr::new_unchecked(page).area().is_some_and(|area| area.contains(q)) }
}

/// # Safety
/// When keys are enabled, `page` must be aligned live page metadata whose
/// initialized `keys` field remains readable and stable for the snapshot.
#[inline]
pub(crate) unsafe fn mi_page_keys(page: *const Page) -> [usize; 2] {
    #[cfg(any(
        feature = "secure",
        debug_assertions,
        feature = "track-valgrind",
        feature = "track-asan"
    ))]
    {
        unsafe { (*page).keys }
    }

    #[cfg(not(any(
        feature = "secure",
        debug_assertions,
        feature = "track-valgrind",
        feature = "track-asan"
    )))]
    {
        let _ = page;
        [0, 0]
    }
}

/// # Safety
/// When keys are enabled, `page` must refer to aligned live page backing with
/// a writable `keys` field.
#[inline]
pub(crate) unsafe fn mi_page_set_keys(page: PagePtr, keys: PageKeys) {
    unsafe { page.set_keys(keys) }
}

/// # Safety
/// `page` must point to live initialized page metadata whose `start` field is
/// readable. `block` must be aligned and point to a live, initialized block
/// link word. `keys` must be the exact keys used to encode that list.
#[inline]
pub(crate) unsafe fn mi_block_nextx(
    page: *const Page,
    block: *const Block,
    keys: &[usize; 2],
) -> *mut Block {
    unsafe {
        crate::allocator::tracking::mi_track_mem_defined(
            block.cast_mut().cast(),
            size_of::<Block>(),
        )
    };
    let link = unsafe { EncodedWord::read_from_raw(block) };
    // Derive the decoded next block's provenance from `(*page).start` (the
    // page's root mutable backing pointer) when available, rather than `block`,
    // so narrowed provenance from a freed `Box<T>` / `&mut T` / `&Block` is
    // never propagated onto subsequent blocks in the free list.
    let page_start = unsafe { ptr::read(ptr::addr_of!((*page).start)) };
    let provenance = if page_start.is_null() {
        block.cast_mut().cast::<c_void>()
    } else {
        page_start.cast::<c_void>()
    };
    let next = if MI_ENCODE_FREELIST {
        mi_ptr_decode(page.cast(), provenance, link, keys).cast()
    } else {
        link.as_unencoded(provenance.cast())
    };
    unsafe {
        crate::allocator::tracking::mi_track_mem_noaccess(
            block.cast_mut().cast(),
            size_of::<Block>(),
        )
    };
    next
}

/// # Safety
/// `page` must be the live owning page of `block` and every non-null `next`.
#[inline]
pub(crate) unsafe fn mi_block_set_nextx_typed(
    page: PagePtr,
    block: BlockPtr,
    next: Option<BlockPtr>,
    keys: PageKeys,
) {
    unsafe {
        crate::allocator::tracking::mi_track_mem_undefined(
            block.as_ptr().cast(),
            size_of::<Block>(),
        )
    };
    let link = if MI_ENCODE_FREELIST {
        EncodedWord::encode_block(next, page, keys)
    } else {
        EncodedWord::from_unencoded(
            next.map(BlockPtr::as_ptr)
                .unwrap_or(ptr::null_mut())
                .cast_const(),
        )
    };
    unsafe { link.write_to_raw(block) };
    unsafe {
        crate::allocator::tracking::mi_track_mem_noaccess(
            block.as_ptr().cast(),
            size_of::<Block>(),
        )
    };
}

/// # Safety
/// `page` must be aligned live initialized page metadata with stable geometry,
/// block size, and encoding keys. `block` must be an aligned initialized link
/// node belonging to that page.
#[inline]
pub(crate) unsafe fn mi_block_next(page: *const Page, block: *const Block) -> *mut Block {
    let keys = unsafe { mi_page_keys(page) };
    let mut next = unsafe { mi_block_nextx(page, block, &keys) };
    if !MI_ENCODE_FREELIST {
        return next;
    }
    if !next.is_null() && !unsafe { mi_is_in_same_page(block.cast(), next.cast()) } {
        let block_size = unsafe { (*page).block_size };
        _mi_error_message_fmt(
            DiagnosticError::Corruption,
            format_args!(
                "corrupted free list entry of size {block_size}b at {block:p}: value 0x{:x}\n",
                next.addr()
            ),
        );
        next = ptr::null_mut();
    }
    next
}

/// # Safety
/// `page` must be the live initialized owner of `block` and every non-null `next`.
#[inline]
pub(crate) unsafe fn mi_block_set_next_typed(
    page: PagePtr,
    block: BlockPtr,
    next: Option<BlockPtr>,
) {
    let keys = unsafe { page.keys() };
    unsafe { mi_block_set_nextx_typed(page, block, next, keys) };
}

/// # Safety
/// `page` must be non-null, aligned, live initialized page metadata and own
/// `block` plus every non-null `next`.
#[inline]
pub(crate) unsafe fn mi_block_set_next(
    page: *const Page,
    block: *mut Block,
    next: *const Block,
) {
    let page = unsafe { PagePtr::new_unchecked(page.cast_mut()) };
    let block = unsafe { BlockPtr::new_unchecked(block) };
    let next = BlockPtr::new(next.cast_mut());
    unsafe { mi_block_set_next_typed(page, block, next) };
}

/// The available free list of a page. This is `page.free`: the LIFO stack of
/// free blocks served by the allocation fast path.
#[repr(transparent)]
#[derive(Debug)]
#[must_use = "available free-list ownership must be stored or consumed"]
pub(crate) struct AvailableFreeList(Option<BlockPtr>);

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
    #[inline(always)]
    pub(crate) unsafe fn pop_one(page: AvailablePage) -> (PoppedBlock, AvailableFreeList) {
        let raw_page = page.page().as_ptr();
        let free = unsafe { AvailableFreeList::from_raw((*raw_page).free) };
        let head = unsafe { free.0.unwrap_unchecked() };
        let head_raw = head.as_ptr();
        let next_raw = unsafe { mi_block_next(raw_page, head_raw) };
        let next = BlockPtr::new(next_raw);
        (
            unsafe { PoppedBlock::new_unchecked(head) },
            AvailableFreeList(next),
        )
    }

    /// Push a block freed by the page's owner onto the available list, returning
    /// the new list head, so the next allocation reuses it.
    ///
    /// # Safety
    /// `page` must be a valid `LocalPage` whose `free` field matches `self`.
    #[inline(always)]
    pub(crate) unsafe fn push(self, page: &LocalPage, block: FreeBlock) -> Self {
        let raw_page = page.page().as_ptr();
        let block_raw = block.as_ptr().as_ptr();
        let prev_raw = self.as_raw();
        unsafe { mi_block_set_next(raw_page, block_raw, prev_raw) };
        Self(Some(unsafe { BlockPtr::new_unchecked(block_raw) }))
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
pub(crate) struct EncodedBlockIter {
    page: *const Page,
    current: *const Block,
}

impl EncodedBlockIter {
    /// # Safety
    /// `page` and every block reachable from `head` must remain live, readable,
    /// and unmutated while iterating.
    #[inline(always)]
    pub(crate) unsafe fn new(page: *const Page, head: *const Block) -> Self {
        Self {
            page,
            current: head,
        }
    }
}

impl Iterator for EncodedBlockIter {
    type Item = *const Block;

    #[inline(always)]
    fn next(&mut self) -> Option<Self::Item> {
        if self.current.is_null() {
            return None;
        }
        let block = self.current;
        // SAFETY: caller guarantees the encoded list stays live and well-formed.
        self.current = unsafe { mi_block_next(self.page, block) };
        Some(block)
    }
}

#[cfg(test)]
mod tests;
