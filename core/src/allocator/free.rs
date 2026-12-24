//! Deallocation fast/slow routing, pointer validation, and usable-size queries.

mod abandoned;
mod padding;
pub(crate) mod validation;

pub(crate) use validation::FreeBlock;
pub(crate) use validation::{
    BlockForFree, BlockOffset, GuardedBlock, LiveBlock, LivePtr, LocatedPtr, PointerLookup,
    PoppedBlock, ValidatedFree,
};
#[cfg(test)]
mod tests;

use core::ffi::c_void;

use crate::allocator::block::Block;
#[cfg(debug_assertions)]
use crate::allocator::block::BlockTag;
use crate::allocator::block::PublishedRemoteHead;
use crate::allocator::block::{BlockPtr, EncodedBlockIter, block_next_checked};
use crate::allocator::config::{
    DEBUG_FREED_BYTE, ENCODE_FREELIST, INTPTR_SIZE, LARGE_MAX_OBJ_SIZE, MIB, PADDING_ENABLED,
    STATS_ENABLED,
};
use crate::allocator::init::{default_theap, thread_id};
use crate::allocator::layout::AllocatedBlock;
use crate::allocator::options::{self, error_message};
use crate::allocator::os;
use crate::allocator::page::OwnedAbandonedPage;
use crate::allocator::page::{
    ForeignPage, FreeRouteSnapshot, HeldPage, LocalClass, LocalPage, Page, PagePtr, PageRef,
    RemoteFreeTransition, bin_from_usable,
};
use crate::allocator::page_map;
use crate::allocator::ptr::UserPtr;
use crate::allocator::scalar::{DiagnosticError, UsableSize};
use crate::allocator::tracking;
use crate::internal::{DEBUG_MODE, GUARDED_MODE, SECURE_MODE, TRACK_ENABLED, alloc_debug_assert};
use crate::pal::{self, Memory as _, Pal};

use padding::DecodedPadding;

/// How far a byte `diff` bytes past a page's first block lies from the start
/// of its block (`blockOffset` in `formal/Rimalloc/Spec/Arith.lean`, which
/// proves it is `diff % block_size`).
#[inline(always)]
pub(super) const fn block_offset(diff: usize, block_size: usize) -> usize {
    if block_size.is_power_of_two() {
        diff & (block_size - 1)
    } else {
        diff % block_size
    }
}

impl HeldPage<'_> {
    /// Whether `elem` is on the list that starts at `list`, which must be the
    /// head of one of this page's own lists.
    fn free_list_contains<P: Pal>(self, list: Option<BlockPtr>, elem: BlockPtr) -> bool {
        // SAFETY: the holder alone relinks the page's available and local
        // lists, and a remote list only grows at its head: links already
        // published are not rewritten. `elem` is only compared.
        unsafe { EncodedBlockIter::<P>::new(self.ptr(), list) }.any(|block| block == elem)
    }

    /// The heads of this page's own free lists: available, local and remote.
    fn free_list_heads(self) -> [Option<BlockPtr>; 3] {
        [
            self.free().head(),
            self.local_free().head(),
            self.thread_free_head(),
        ]
    }

    /// Whether `block` is on one of this page's free lists.
    fn is_in_any_free_list<P: Pal>(self, block: BlockPtr) -> bool {
        self.free_list_heads()
            .into_iter()
            .any(|list| self.free_list_contains::<P>(list, block))
    }

    /// Whether `block` is on one of this page's free lists, with a report if so.
    fn scan_lists_for_double_free<P: Pal>(self, block: BlockPtr) -> bool {
        if self.is_in_any_free_list::<P>(block) {
            let block_size = self.block_size().get();
            error_message::<P>(
                DiagnosticError::Recoverable,
                format_args!(
                    "double free detected of block {:p} with size {block_size}\n",
                    block.as_ptr()
                ),
            );
            return true;
        }
        false
    }

    /// Whether encoded-freelist double-free checking is active and `block`'s
    /// first word decodes to an aligned pointer inside this page's block area
    /// (or null).
    fn has_encoded_free_link(self, block: BlockPtr) -> bool {
        if !ENCODE_FREELIST || (!SECURE_MODE && !DEBUG_MODE) {
            return false;
        }
        // SAFETY: the block lies in a page's block area, so its first word is
        // readable whether or not it is really still allocated.
        if let Some(next) = unsafe { block.next(self.ptr()) } {
            let next_raw = next.as_ptr();
            if !next_raw.addr().is_multiple_of(INTPTR_SIZE)
                || !self.area().is_some_and(|area| area.contains(next_raw))
            {
                return false;
            }
        }
        true
    }

    /// Whether `elem` is on the list that starts at `list`, or that list has a
    /// corrupt link. Reports nothing.
    fn free_list_contains_or_is_corrupt(self, list: Option<BlockPtr>, elem: BlockPtr) -> bool {
        let mut current = list;
        while let Some(block) = current {
            if block == elem {
                return true;
            }
            // SAFETY: as for `free_list_contains`: the holder alone relinks the
            // page's available and local lists, and published remote links
            // are not rewritten.
            match unsafe { block_next_checked(self.ptr(), block) } {
                Ok(next) => current = BlockPtr::new(next),
                Err(_) => return true,
            }
        }
        false
    }

    /// Whether `try_free_atomic` must leave `block` to an ordinary free: it
    /// appears on one of this page's free lists, or a list is corrupt so that
    /// cannot be told. Takes no lock and reports nothing; the ordinary free
    /// that follows does the reporting.
    fn is_probable_double_free(self, block: LiveBlock<'_>) -> bool {
        let block = block.block();
        self.has_encoded_free_link(block)
            && self
                .free_list_heads()
                .into_iter()
                .any(|list| self.free_list_contains_or_is_corrupt(list, block))
    }

    /// Whether `block`, which its owner says it is freeing, is in fact already
    /// free. Checked only when free lists are encoded: a block whose first word
    /// decodes to a pointer into this page is looked up in the page's lists.
    fn check_double_free<P: Pal>(self, block: LiveBlock<'_>) -> bool {
        let block = block.block();
        self.has_encoded_free_link(block) && self.scan_lists_for_double_free::<P>(block)
    }
}

impl LivePtr<'_> {
    /// The start of the block the pointer is in.
    #[inline(never)]
    fn block_start(&self) -> BlockPtr {
        let page = self.page();
        let start = page.start();
        let user_addr = self.user().as_ptr().addr();
        let diff = user_addr.wrapping_sub(start.as_ptr().addr());
        let adjust = block_offset(diff, page.block_size().get());
        // SAFETY: the pointer is in one of the page's blocks, so rounding it
        // down to a block boundary stays in the page's block area.
        unsafe { start.block_at(user_addr.wrapping_sub(adjust)) }
    }
}

impl LiveBlock<'_> {
    /// The usable size of the allocation, excluding its padding or its
    /// trailing guard page as applicable.
    #[inline]
    pub fn usable_size(self) -> UsableSize {
        let page = self.page();
        if self.is_guarded() {
            let bsize = page.block_size().get();
            let os_page_size = os::page_size();
            return UsableSize::new(bsize.saturating_sub(os_page_size));
        }
        if !PADDING_ENABLED {
            return page.usable_block_size();
        }

        let decoded = self.decode_padding();
        alloc_debug_assert!(decoded.is_ok());
        if let Ok(DecodedPadding { block_size, delta }) = decoded {
            alloc_debug_assert!(delta <= block_size);
            UsableSize::new(block_size.saturating_sub(delta))
        } else {
            UsableSize::new(0)
        }
    }

    /// Run padding validation, free-stat accounting, and sanitizer tracking on
    /// a block that is being freed.
    #[inline(always)]
    fn account_and_track_free<P: Pal>(self) {
        if !self.is_guarded() {
            self.check_padding::<P>();
        }
        self.account_and_track_free_unchecked_padding::<P>();
    }

    /// Run free-stat accounting and sanitizer tracking on a block whose
    /// padding has already been checked (or is guarded).
    #[inline(always)]
    fn account_and_track_free_unchecked_padding<P: Pal>(self) {
        self.page().record_free_stat::<P>();
        if TRACK_ENABLED {
            let usable = self.usable_size().get();
            let poison_size = self.page().block_size().get();
            // SAFETY: the block's own bytes, which its owner is giving back.
            unsafe {
                tracking::free_size(self.block().as_ptr(), usable);
                tracking::mem_noaccess(self.block().as_ptr(), poison_size);
            }
        }
    }
}

fn record_free_stat_sizes<P: Pal>(
    bsize: UsableSize,
    page_block_size: crate::allocator::scalar::BlockSize,
) {
    if !STATS_ENABLED {
        return;
    }

    // SAFETY: the slot holds the calling thread's default thread heap or
    // the empty sentinel, both readable; an initialized one is this
    // thread's, and only this thread touches its statistics.
    let theap = unsafe { default_theap::<P>() };
    if !unsafe { theap.as_ref().is_initialized() } {
        return;
    }

    // SAFETY: as above.
    let stats = unsafe { theap.as_ref().stats() };
    if bsize.get() <= LARGE_MAX_OBJ_SIZE {
        stats.malloc_normal.decrease(bsize.get());
        let bin = bin_from_usable(bsize);
        stats.malloc_bins[bin.as_usize()].decrease(1);
    } else {
        stats.malloc_huge.decrease(page_block_size.get());
    }
}

impl PageRef<'_> {
    /// Take one freed block of this page out of the calling thread's
    /// statistics.
    fn record_free_stat<P: Pal>(self) {
        if !STATS_ENABLED {
            return;
        }
        record_free_stat_sizes::<P>(self.usable_block_size(), self.block_size());
    }
}

/// Local free mode options.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum LocalFreeMode {
    /// Track stats and unfull pages when needed.
    TrackAndCheckFull,
    /// Track stats but skip the full-queue check.
    TrackOnly,
}

impl LocalFreeMode {
    #[inline(always)]
    const fn check_full(self) -> bool {
        matches!(self, Self::TrackAndCheckFull)
    }
}

impl<'h> LocalPage<'h> {
    /// Handle a locally owned page whose last allocated block was just freed.
    ///
    /// Outlined cold so `LocalPage::free_block` stays tiny and inlines into
    /// `route_free` without spilling callee-saved registers.
    #[cold]
    #[inline(never)]
    fn free_block_empty<P: Pal>(self) {
        match self.classify() {
            LocalClass::Full(full_page) => {
                let Ok(all_free) = full_page.try_mark_all_free() else {
                    alloc_debug_assert!(false);
                    return;
                };
                let _ = all_free.free_from_full::<P>();
            }
            LocalClass::Active(active) => {
                if active.held().retire_expire().is_some() {
                    return;
                }
                let Ok(all_free) = active.try_mark_all_free() else {
                    alloc_debug_assert!(false);
                    return;
                };
                all_free.retire::<P>();
            }
        }
    }

    /// Free one block of this page, which the current thread owns.
    ///
    /// # Safety
    /// `block_wrapper` must be a currently allocated block of this page that
    /// nothing else frees or reallocates.
    #[inline(always)]
    unsafe fn free_block<P: Pal>(self, block_wrapper: BlockForFree, mode: LocalFreeMode) {
        let page_ptr = self.held();
        let block_ptr = block_wrapper.block();
        let block = block_ptr.as_ptr();
        let was_guarded = block_wrapper.is_guarded();
        let check_full = mode.check_full();

        // SAFETY: the caller's contract.
        let live = unsafe { LiveBlock::new_unchecked(page_ptr.live(), block_ptr, was_guarded) };
        if page_ptr.check_double_free::<P>(live) {
            return;
        }
        live.account_and_track_free::<P>();
        if !TRACK_ENABLED && DEBUG_MODE && !was_guarded {
            let block_size = page_ptr.block_size().get();
            // SAFETY: the block's own bytes, which its owner is giving back.
            unsafe {
                pal::memset_fast::<P>(block.cast::<u8>(), DEBUG_FREED_BYTE, block_size);
            }
        }

        // SAFETY: the block is this page's and no longer in use, so it can go on
        // the page's free list.
        let (used, local_page) = unsafe { self.push_free_block(block_wrapper.into_free_block()) };
        if used.get() == 0 {
            local_page.free_block_empty::<P>();
        } else if check_full && let LocalClass::Full(full_page) = local_page.classify() {
            let _ = full_page.move_from_full_queue();
        }
    }
}

impl ForeignPage {
    /// Free one block of this page, which another thread owns or which is
    /// abandoned: publish it on the page's remote free list. If that claims an
    /// abandoned page, collect it.
    ///
    /// # Safety
    /// `block_wrapper` must be a currently allocated block of this page that
    /// nothing else frees or reallocates, and the calling thread must not be
    /// inside another allocator operation: a claimed page may be reclaimed into
    /// its heap.
    // Where an atomic read-modify-write is a call (`rimalloc_atomic_calls`), the
    // push's compare-and-swap is one. Inlined, that call would make `route_free`
    // save registers on every free, the local ones too.
    #[cfg_attr(not(rimalloc_atomic_calls), inline)]
    #[cfg_attr(rimalloc_atomic_calls, inline(never))]
    pub(crate) unsafe fn free_block<P: Pal>(self, block_wrapper: BlockForFree) {
        let page_ptr = self.page_ref();
        let bp = block_wrapper.block();
        let block = bp.as_ptr();
        let was_guarded = block_wrapper.is_guarded();

        // SAFETY: the caller's contract.
        let live = unsafe { LiveBlock::new_unchecked(page_ptr, bp, was_guarded) };
        live.account_and_track_free::<P>();
        if !TRACK_ENABLED && DEBUG_MODE && !was_guarded {
            let dbgsize = live.usable_size().get().min(MIB);
            // SAFETY: the block's own bytes, which its owner is giving back.
            unsafe {
                pal::memset_fast::<P>(block.cast::<u8>(), DEBUG_FREED_BYTE, dbgsize);
            }
        }

        // SAFETY: the block is this page's and no longer in use.
        match unsafe { self.push_remote_free(bp) } {
            RemoteFreeTransition::Published => {}
            RemoteFreeTransition::ClaimedAbandoned { page: owned, head } => {
                // The push ended this thread's use of the page as a remote
                // freer; it now reads the page through the claim it won.
                alloc_debug_assert!(owned.held().is_abandoned());
                // SAFETY: `head` is the link this push published, and the
                // caller's contract covers a reclaim into this thread's heap.
                unsafe { owned.collect_after_remote_free::<P>(head).discard() };
            }
        }
    }
}

impl<'a> LivePtr<'a> {
    /// The block the pointer is in, and how far into it the pointer is.
    ///
    /// With `force_unalign` the block start is computed even on a page
    /// without interior pointers (secure builds do not trust a pointer to be a
    /// block start); with `assert_block_start`, debug builds check that a
    /// pointer on such a page is one.
    #[inline]
    fn locate(self, force_unalign: bool, assert_block_start: bool) -> LocatedPtr<'a> {
        let page = self.page();
        let user = self.user();
        let user_raw = user.as_ptr();
        let has_interior = page.has_interior_pointers();

        let block = if has_interior || force_unalign {
            self.block_start()
        } else {
            // SAFETY: a live allocation's address is not zero.
            unsafe { page.start().block_at(user_raw.addr()) }
        };
        if assert_block_start && !has_interior {
            alloc_debug_assert!(self.block_start().as_ptr() == user_raw.cast());
        }

        let offset = BlockOffset(user_raw.addr() - block.as_ptr().addr());
        // SAFETY: the block's first word is part of the live allocation.
        let guarded = unsafe { block.is_guarded(user) };
        // SAFETY: `block` starts the allocation `user` is in, `offset` bytes
        // before it, and this consumes the `LivePtr`.
        unsafe {
            LocatedPtr::new_unchecked(LiveBlock::new_unchecked(page, block, guarded), user, offset)
        }
    }

    /// [`Self::locate`] as a free does it.
    #[inline]
    pub(crate) fn locate_for_free(self) -> LocatedPtr<'a> {
        self.locate(SECURE_MODE, true)
    }
}

impl<'a> LocatedPtr<'a> {
    /// Make a guarded allocation's guard page writable again before the block
    /// is freed. Returns `false` if restoring write access failed, in which
    /// case the block must stay quarantined rather than being recycled.
    fn unguard<P: Pal>(&self) -> bool {
        if !GUARDED_MODE || !self.is_guarded() {
            return true;
        }

        let page = self.page();
        let block_raw = self.block().as_ptr();
        alloc_debug_assert!(page.has_interior_pointers());
        #[cfg(debug_assertions)]
        {
            alloc_debug_assert!(self.offset().0 >= core::mem::size_of::<Block>());
            // SAFETY: the block's first word is part of the live allocation.
            alloc_debug_assert!(unsafe { BlockTag::is_guarded(self.block()) });
        }

        let bsize = page.block_size().get();
        let psize = os::page_size();
        alloc_debug_assert!(bsize > psize);
        if page.memid().is_pinned() {
            return true;
        }

        // SAFETY: the guard page is the last OS page of the block, inside the
        // allocation.
        let gpage = unsafe { block_raw.cast::<u8>().add(bsize - psize) };
        if gpage.addr().is_multiple_of(psize) {
            // SAFETY: the guard page is mapped, and part of the allocation.
            return unsafe { os::unprotect::<P>(gpage, psize) };
        }
        true
    }

    /// The allocation, ready to be freed: its guard page, if it has one,
    /// writable again. Returns `None` if unguarding failed so the block stays
    /// quarantined rather than handing a protected page back to the free list.
    #[inline]
    fn prepare_free<P: Pal>(self) -> Option<ValidatedFree<'a>> {
        if !self.unguard::<P>() {
            return None;
        }
        // SAFETY: unguarded just above.
        Some(unsafe { ValidatedFree::new_unchecked(self.live_block()) })
    }

    /// The usable size of the allocation from this pointer on.
    #[inline(always)]
    pub fn usable_size(self) -> UsableSize {
        let size = self.live_block().usable_size();
        let adjust = self.offset().0;
        if adjust == 0 {
            return size;
        }
        alloc_debug_assert!(adjust <= size.get());
        UsableSize::new(size.get().saturating_sub(adjust))
    }
}

/// # Safety
/// The allocator page map must be initialized and remain stable against teardown. In debug or
/// secure configurations, `user` may contain any nonnull address; any returned page registration,
/// backing, and allocation-area metadata must remain live and stable through the returned
/// `PagePtr`'s use. In unchecked configurations, `user` must instead belong to a live allocator
/// allocation whose published page-map entry, page metadata, and backing remain live and stable
/// through the returned `PagePtr`'s use.
unsafe fn lookup_pointer_page<P: Pal>(user: UserPtr) -> Option<PagePtr> {
    let p = user.as_ptr();
    if DEBUG_MODE || cfg!(feature = "secure") {
        // SAFETY: the allocator page map is initialized and stable against teardown. The registered
        // lookup accepts an arbitrary nonnull address and returns a live page registration, if any;
        // that page's backing and area metadata remain readable while containment is checked.
        let page = unsafe { page_map::lookup_registered::<P, _>(p) }?;
        let contains = unsafe {
            page.as_live()
                .area()
                .is_some_and(|area| area.contains(user.as_ptr()))
        };
        contains.then_some(page)
    } else {
        // SAFETY: unchecked configurations require `user` to belong to a live allocator allocation;
        // its page-map entry and page metadata remain published and stable through the returned use.
        unsafe { page_map::lookup::<P, _>(p) }
    }
}

/// Common validation prologue shared by [`free_generic_local`] and [`free_generic_remote`].
///
/// # Safety
/// As for those entry points: `page` and `p` are a live allocation and its
/// page, which the caller is freeing.
#[inline(always)]
unsafe fn validate_generic_free<'a, P: Pal>(
    page: *mut Page,
    p: *mut c_void,
) -> Option<ValidatedFree<'a>> {
    alloc_debug_assert!(!p.is_null() && !page.is_null());
    // SAFETY: the caller's contract; both pointers are non-null.
    let live = unsafe {
        LivePtr::new_unchecked(
            PagePtr::new_unchecked(page),
            UserPtr::new_unchecked(p.cast::<u8>()),
        )
    };
    live.locate_for_free().prepare_free::<P>()
}

/// # Safety
/// `page` and `p` must be nonnull and identify the same live allocation, with `p` at its block start
/// unless the page's supported interior-pointer geometry says otherwise. The page must be owned by
/// the current thread, and its registration, backing, geometry, keys, guard metadata, local free
/// lists, full-queue state, and accounting must remain valid and exclusively mutable through this
/// terminal free. The operation must not race free/realloc, teardown, backing release, or owner
/// relink. Registered callbacks and opaque arguments must remain valid for synchronous invocation,
/// exclude incompatible reentry, and must not unwind.
#[cold]
#[inline(never)]
// `raw::libc_unix` names this function as an assembly operand in fast-malloc builds.
pub unsafe fn free_generic_local<P: Pal>(page: *mut Page, p: *mut c_void) {
    // SAFETY: forwarded from this function's contract.
    let Some(validated) = (unsafe { validate_generic_free::<P>(page, p) }) else {
        return;
    };

    // SAFETY: the assembly selects this entry only after classifying `page`
    // as the current thread's.
    let page_wrapper = unsafe { LocalPage::new_unchecked(validated.page().ptr()) };

    // SAFETY: the block is the validated one of this page.
    unsafe {
        page_wrapper.free_block::<P>(validated.into_block(), LocalFreeMode::TrackAndCheckFull)
    };
}

/// # Safety
/// `page` and `p` must be nonnull and identify the same live allocation, with `p` at its block start
/// unless the page's supported interior-pointer geometry says otherwise. The page must be foreign to
/// the current thread, and its registration, backing, geometry, keys, guard metadata, owner word,
/// remote-free links, and accounting must remain valid through this terminal publication. The
/// operation must not race free/realloc, teardown, backing release, or non-protocol owner mutation;
/// concurrent remote publication is permitted only through allocator atomics. Registered callbacks
/// and opaque arguments must remain synchronously valid, exclude incompatible reentry, and not unwind.
#[cold]
#[inline(never)]
// `raw::libc_unix` names this function as an assembly operand in fast-malloc builds.
pub unsafe fn free_generic_remote<P: Pal>(page: *mut Page, p: *mut c_void) {
    // SAFETY: forwarded from this function's contract.
    let Some(validated) = (unsafe { validate_generic_free::<P>(page, p) }) else {
        return;
    };

    // SAFETY: the assembly selects this entry only after classifying `page`
    // as another thread's or abandoned.
    let page_wrapper = unsafe { ForeignPage::new_unchecked(validated.page().ptr()) };

    // SAFETY: the block is the validated one of this page, and the entry
    // point's contract covers a reclaim into this thread's heap.
    unsafe { page_wrapper.free_block::<P>(validated.into_block()) };
}

/// # Safety
///
/// `p` may be null. In configurations without registered pointer validation, a
/// nonnull `p` must point into a live allocation returned by this allocator. If
/// lookup resolves `p` to a page, that page's registration, backing, initialized
/// block geometry, and guard metadata must remain live and stable while it is
/// classified; `p` must not be concurrently freed or reallocated. Page-map
/// teardown or backing release must not race this operation;
/// protocol atomic remote-free publication remains permitted. `msg` must point
/// to a live NUL-terminated UTF-8 diagnostic string whenever an error path can use it.
/// Registered diagnostic callbacks and their opaque arguments must remain valid
/// for synchronous invocation, must not incompatibly reenter pointer validation,
/// and must not unwind.
pub(crate) unsafe fn validate_pointer<'a, P: Pal>(
    p: *mut c_void,
    msg: &'static str,
) -> PointerLookup<'a> {
    if p.is_null() {
        return PointerLookup::Null;
    }
    // SAFETY: the null case returned above; `UserPtr` adds no dereference or
    // allocation-liveness claim beyond recording this nonnull address.
    let user_ptr = unsafe { UserPtr::new_unchecked(p.cast::<u8>()) };

    // SAFETY: the allocator page map is initialized and stable against
    // teardown. In unchecked configurations the caller supplies a live
    // allocator pointer; registered configurations validate arbitrary input.
    let registered_page = unsafe { lookup_pointer_page::<P>(user_ptr) };

    let Some(page_ptr) = registered_page else {
        if DEBUG_MODE || cfg!(feature = "secure") {
            error_message::<P>(
                DiagnosticError::InvalidInput,
                format_args!("{msg}: invalid pointer: {p:p}\n"),
            );
        }
        return PointerLookup::Invalid;
    };

    if (DEBUG_MODE || cfg!(feature = "secure"))
        && !p.addr().is_multiple_of(INTPTR_SIZE)
        && !unsafe { page_ptr.as_live().has_interior_pointers() }
        && !options::guarded_precise()
    {
        error_message::<P>(
            DiagnosticError::InvalidInput,
            format_args!("{msg}: invalid (unaligned) pointer: {p:p}\n"),
        );
        return PointerLookup::Invalid;
    }

    // SAFETY: the lookup found the page `user_ptr` is in, and the caller's
    // contract makes it a live allocation of the caller's.
    let live = unsafe { LivePtr::new_unchecked(page_ptr, user_ptr) };
    PointerLookup::Valid(live.locate(false, false))
}

impl<'a> PointerLookup<'a> {
    /// A valid pointer's allocation, ready to be freed.
    #[inline(always)]
    fn prepare_free<P: Pal>(self) -> Option<ValidatedFree<'a>> {
        let PointerLookup::Valid(located) = self else {
            return None;
        };
        located.prepare_free::<P>()
    }
}

impl ValidatedFree<'_> {
    /// Free the allocation, routed by who owns its page now.
    ///
    /// # Safety
    /// The calling thread must not be inside another allocator operation: the
    /// free may change a page of this thread's heap.
    #[inline(always)]
    unsafe fn free<P: Pal>(self) {
        // SAFETY: the primitive returns the executing thread id, and the validated page's owner word
        // remains live and protocol-stable while it is loaded and classified exactly once.
        let route = unsafe {
            let current_tid = thread_id::<P>();
            self.page().ptr().snapshot_free_route(current_tid)
        };

        match route {
            FreeRouteSnapshot::LocalFast(local_page) => {
                // SAFETY: the route snapshot proves current-thread ownership; the caller supplies
                // exclusive local free-list/accounting mutation and stable allocation metadata.
                unsafe { local_page.free_block::<P>(self.into_block(), LocalFreeMode::TrackOnly) };
            }
            // SAFETY: `route` was sampled from `self.page` in the same stable owner epoch, and the
            // caller supplies the matching local-exclusive or remote-atomic mutation obligations.
            route => unsafe { self.free_slow::<P>(route) },
        }
    }

    /// [`Self::free`] for the routes other than a plain local free.
    ///
    /// # Safety
    /// As for [`Self::free`], and `route` must be the snapshot just taken
    /// from this allocation's page.
    #[cold]
    #[inline(never)]
    unsafe fn free_slow<P: Pal>(self, route: FreeRouteSnapshot<'_>) {
        let block = self.into_block();
        // `self` was produced by `validate_pointer`, which already derived the
        // interior-corrected block and resolved guard state. Route the typed witness
        // directly to the block free functions instead of re-deriving from the raw
        // pointer via `free_generic_local`/`free_generic_remote` (which would also
        // double-call `unguard_block` on guarded blocks).
        match route {
            FreeRouteSnapshot::LocalFast(local_page) => {
                // SAFETY: this matching route proves current-thread ownership, and the caller supplies
                // exclusive local free-list/accounting mutation for the validated block.
                unsafe { local_page.free_block::<P>(block, LocalFreeMode::TrackOnly) };
            }
            FreeRouteSnapshot::LocalSlow(local_page) => {
                // Local page with flags set (e.g. in the full queue): check for unfull.
                // SAFETY: this matching route proves current-thread ownership, and the caller supplies
                // exclusive local free-list, full-queue, and accounting mutation.
                unsafe { local_page.free_block::<P>(block, LocalFreeMode::TrackAndCheckFull) };
            }
            FreeRouteSnapshot::ForeignPlain(foreign_page)
            | FreeRouteSnapshot::ForeignSlow(foreign_page) => {
                // Remote (plain or with flags): push onto the owning thread's free list.
                // The flag distinction collapses here because validation already resolved
                // the block; `ForeignPage::free_block` does not branch on page flags.
                // SAFETY: the matching foreign route and caller contract keep the page live while the
                // block is published through its atomic remote-free protocol.
                unsafe { foreign_page.free_block::<P>(block) };
            }
            FreeRouteSnapshot::Abandoned(abandoned_page) => {
                // Negative control for the trace replay: free one block of an abandoned page as if
                // this thread owned it (on a page with other live blocks, so nothing else runs).
                #[cfg(rimalloc_model_trace_mutant = "abandoned-local-free")]
                {
                    let local =
                        unsafe { LocalPage::new_unchecked(abandoned_page.page_ref().ptr()) };
                    if local.held().used().get() > 2 && crate::allocator::model_trace::mutate_once()
                    {
                        unsafe { local.free_block::<P>(block, LocalFreeMode::TrackOnly) };
                        return;
                    }
                }
                // SAFETY: the matching abandoned route keeps the page/arena ownership epoch live while
                // the block is published and any protocol reclamation is attempted.
                unsafe { abandoned_page.remote_free_page().free_block::<P>(block) };
            }
            FreeRouteSnapshot::AbandonedMapped(abandoned_page) => {
                // SAFETY: the matching mapped-abandoned route keeps page-map/backing ownership live
                // while the block is published and any protocol reclamation is attempted.
                unsafe { abandoned_page.remote_free_page().free_block::<P>(block) };
            }
        }
    }
}

/// Lock-free, non-blocking free attempt that never takes an allocator lock,
/// never invokes platform memory callbacks, never retires a page, and never
/// claims an abandoned page.
///
/// Succeeds (`true`) only for:
/// - a `LocalFast` page whose `used > 1` (non-guarded, valid padding/no
///   double-free), or
/// - a foreign page whose `xthread_free` already has `OWNED_BIT == 1` via a
///   single strong CAS (skipped when `TRACK_ENABLED` or if read-only padding
///   validation fails, so a failed CAS never leaves partial tracking or
///   unreported corruption).
///
/// Returns `false` if the block could not be freed atomically; the caller must
/// still pass `ptr` to [`free`] later, and word 0 of the block may have been
/// modified by an uncommitted foreign push attempt.
///
/// # Safety
/// `ptr` must point to a live non-ZST allocation returned by this allocator
/// that is not concurrently freed or reallocated. The calling context must
/// hold exclusive access to its own thread/CPU heap (no concurrent re-entry
/// onto the same thread context).
#[inline]
pub unsafe fn try_free_atomic<P: Pal>(ptr: core::ptr::NonNull<u8>) -> bool {
    let p = ptr.as_ptr().cast::<c_void>();
    // SAFETY: Acquire lookup tolerates any address with zero locks or OS calls.
    let Some(page_ptr) = (unsafe { page_map::lookup_registered::<P, _>(p) }) else {
        return false;
    };
    // SAFETY: caller proves `ptr` is a live allocation in `page_ptr`.
    let page_ref = unsafe { page_ptr.as_live() };
    // Never touch guarded pages (`unguard` calls `os::unprotect`).
    if GUARDED_MODE && page_ref.has_interior_pointers() {
        return false;
    }
    if !p.addr().is_multiple_of(INTPTR_SIZE) && !page_ref.has_interior_pointers() {
        return false;
    }
    // SAFETY: `ptr` is non-null and lies in `page_ptr`.
    let located = unsafe { LivePtr::new_unchecked(page_ptr, UserPtr::new_unchecked(ptr.as_ptr())) }
        .locate(SECURE_MODE, false);
    if located.is_guarded() {
        return false;
    }
    let block = located.block();

    // SAFETY: `page_ptr` is live and `thread_id::<P>()` returns the current context's ID.
    let route = unsafe { page_ptr.snapshot_free_route(thread_id::<P>()) };
    match route {
        FreeRouteSnapshot::LocalFast(local_page) => {
            let held = local_page.held();
            if held.used().get() <= 1 {
                return false;
            }
            let live = located.live_block();
            if !live.verify_padding_ok() || held.is_probable_double_free(live) {
                return false;
            }
            live.account_and_track_free_unchecked_padding::<P>();
            if !TRACK_ENABLED && DEBUG_MODE {
                let block_size = held.block_size().get();
                // SAFETY: the block belongs to this owner and is being freed.
                unsafe {
                    pal::memset_fast::<P>(
                        block.as_ptr().cast::<u8>(),
                        DEBUG_FREED_BYTE,
                        block_size,
                    );
                }
            }
            // SAFETY: `block` is a validated block of `local_page`, and
            // `used > 1` guarantees pushing it cannot empty the page.
            let (used, _local) =
                unsafe { local_page.push_free_block(FreeBlock::new_unchecked(block)) };
            alloc_debug_assert!(used.get() > 0);
            true
        }
        FreeRouteSnapshot::ForeignPlain(foreign_page)
        | FreeRouteSnapshot::ForeignSlow(foreign_page) => {
            if TRACK_ENABLED || !located.live_block().verify_padding_ok() {
                return false;
            }
            // Capture sizes before the CAS: once published, the owner may free the page.
            let (usable, block_size) = (page_ref.usable_block_size(), page_ref.block_size());
            // SAFETY: `block` is a live block of `foreign_page`; single strong
            // CAS only publishes when `OWNED_BIT == 1` (never claims).
            let pushed = unsafe { foreign_page.try_push_remote_free_owned_once(block) };
            if pushed {
                record_free_stat_sizes::<P>(usable, block_size);
            }
            pushed
        }
        FreeRouteSnapshot::LocalSlow(_)
        | FreeRouteSnapshot::Abandoned(_)
        | FreeRouteSnapshot::AbandonedMapped(_) => false,
    }
}

#[inline(always)]
fn free_fast_path_enabled() -> bool {
    !cfg!(debug_assertions) && !DEBUG_MODE && !SECURE_MODE && !GUARDED_MODE && !PADDING_ENABLED
}

#[inline(always)]
/// # Safety
/// When the fast-path configuration is enabled, nonnull `p` must be the block start of a live,
/// unguarded, unpadded allocator allocation. Its registered page, backing, initialized geometry,
/// owner word, keys, free lists, and accounting must remain valid through classification and free,
/// without concurrent free/realloc, teardown, backing release, or non-protocol owner mutation.
/// Current-thread local state must be exclusively mutable; foreign publication may occur only via
/// allocator atomics. Registered callbacks and opaque arguments must be synchronously valid, exclude
/// incompatible reentry, and must not unwind.
unsafe fn free_fast_try<P: Pal>(p: *mut c_void) -> bool {
    if !free_fast_path_enabled() {
        return false;
    }

    // SAFETY: the caller supplies a live allocator pointer, so the page map publishes its page.
    let Some(page_ptr) = (unsafe { page_map::lookup::<P, _>(p) }) else {
        return false;
    };
    // SAFETY: forwarded from this function's contract for the page just looked up.
    unsafe { free_fast_page::<P>(p, page_ptr) };
    true
}

#[inline(always)]
/// # Safety
/// Same contract as `free_fast_try` in its enabled configuration, with `page_ptr` the registered
/// page that contains `p`.
unsafe fn free_fast_page<P: Pal>(p: *mut c_void, page_ptr: PagePtr) {
    // SAFETY: the caller supplies one live block-start allocation and stable page-map/backing/owner
    // epoch. The release configuration excludes guarded, padded, and diagnostic pointer adjustment;
    // local mutation is exclusive and foreign publication uses the page's atomic protocol.
    unsafe {
        let current = thread_id::<P>();
        match page_ptr.snapshot_free_route(current) {
            FreeRouteSnapshot::LocalFast(local_page) => {
                let block = BlockForFree::from_block_start_unchecked(
                    page_ptr.as_live().start().block_at(p.addr()),
                );
                local_page.free_block::<P>(block, LocalFreeMode::TrackOnly);
            }
            FreeRouteSnapshot::ForeignPlain(foreign_page) => {
                let block = BlockForFree::from_block_start_unchecked(
                    page_ptr.as_live().start().block_at(p.addr()),
                );
                foreign_page.free_block::<P>(block);
            }
            // As C `free`: flagged pages take the generic paths with the page in hand. This
            // configuration has no guard, padding, or pointer checks to add to that validation.
            FreeRouteSnapshot::LocalSlow(_) => {
                free_generic_local::<P>(page_ptr.as_ptr(), p);
            }
            FreeRouteSnapshot::ForeignSlow(_)
            | FreeRouteSnapshot::Abandoned(_)
            | FreeRouteSnapshot::AbandonedMapped(_) => {
                free_generic_remote::<P>(page_ptr.as_ptr(), p);
            }
        }
    }
}

#[inline(never)]
/// # Safety
/// `p` may be null. Otherwise it must identify one live allocator allocation whose page-map entry,
/// backing, geometry, guard metadata, owner word, keys, free lists, and accounting remain valid until
/// terminal release, without concurrent free/realloc, teardown, backing release, or non-protocol
/// owner mutation. Local state must be exclusively mutable by the current thread; remote publication
/// may occur only through allocator atomics. Registered callbacks and opaque arguments must be
/// synchronously valid, exclude incompatible reentry, and must not unwind.
pub(crate) unsafe fn route_free<P: Pal>(p: *mut c_void) {
    // SAFETY: forwarded from this function's contract.
    unsafe { route_free_inline::<P>(p) }
}

/// [`route_free`]'s body, for an export that is the whole of `free`: inlined,
/// the export needs no jump and checks for null once.
///
/// # Safety
/// As for [`route_free`].
#[inline(always)]
pub unsafe fn route_free_inline<P: Pal>(p: *mut c_void) {
    crate::allocator::init::debug_assert_bound_pal::<P>();
    // The page map finds no page for null, as C's does, so null needs no test
    // here; it reaches `route_free_validated`, which returns. A map with an
    // address base has no location for null at all.
    if P::Memory::ADDRESS_BASE && p.is_null() {
        return;
    }
    // SAFETY: the caller supplies the live allocation/page/owner epoch required by the coherent
    // fast classification-and-free attempt.
    if unsafe { free_fast_try::<P>(p) } {
        return;
    }
    // SAFETY: forwarded from this function's contract.
    unsafe { route_free_validated::<P>(p, "free") };
}

/// Frees `p` when it lies in a page registered with this allocator and reports whether it did.
///
/// Unregistered pointers are left untouched, so callers that receive pointers from other
/// allocators (the macOS malloc zone) classify and free with one page-map lookup.
///
/// # Safety
/// `p` may be null or arbitrary. A pointer in a registered page must satisfy `route_free`.
pub unsafe fn free_if_owned<P: Pal>(p: *mut c_void) -> bool {
    // SAFETY: the registered lookup accepts arbitrary addresses.
    let Some(page) = (unsafe { page_map::lookup_registered::<P, _>(p) }) else {
        return false;
    };
    // SAFETY: a registered page holds only this allocator's blocks, so the caller's contract makes
    // `p` a live allocation of that page.
    unsafe {
        if free_fast_path_enabled() {
            free_fast_page::<P>(p, page);
        } else {
            route_free_validated::<P>(p, "free");
        }
    }
    true
}

/// Classify a pointer for the macOS malloc zone, returning `Some(usable_size)`
/// when `p` points to a valid allocation within the committed block range
/// (`0..capacity * block_size`) and not strictly inside a guard page, or `None`
/// for foreign pointers, page headers, or invalid offsets.
///
/// # Safety
/// `p` may be null or arbitrary, and registered pages must not be released
/// concurrently. A pointer into one of this allocator's blocks reads that
/// block's first word and padding trailer: if another thread frees or
/// reallocates that allocation at the same time, the reads race its writes,
/// as they do in mimalloc.
unsafe fn macos_classify_allocation<P: Pal>(p: *const c_void) -> Option<usize> {
    // SAFETY: the registered lookup accepts arbitrary addresses.
    let page = unsafe { page_map::lookup_registered::<P, _>(p) }?;
    // SAFETY: the caller keeps a registered page live; its capacity is read as
    // the C allocator does, possibly racing its owner.
    let (area, block_size, capacity) = unsafe {
        let live = page.as_live();
        (
            live.area()?,
            live.block_size().get(),
            page.as_held().capacity(),
        )
    };
    if !area.contains(p) {
        return None;
    }
    let capacity_bytes = (capacity.get() as usize).saturating_mul(block_size);
    let offset_in_page = p.addr() - area.start_address();
    if offset_in_page >= capacity_bytes {
        return None;
    }
    // SAFETY: `p` is in one of the page's handed-out blocks, so not null. For
    // an allocation the caller owns this is a `LivePtr`; for one being freed
    // or reallocated by another thread the two reads below race (above).
    let live =
        unsafe { LivePtr::new_unchecked(page, UserPtr::new_unchecked(p.cast::<u8>().cast_mut())) };
    let (block, usable) = live.block_and_usable_size();
    if !live.page().has_interior_pointers() && block.as_ptr().cast_const() != p.cast() {
        return None;
    }
    usable.map(UsableSize::get)
}

/// Returns the usable size of the allocation that starts at `p`, or 0 when `p` is not one.
///
/// Pages that hold over-aligned allocations accept any pointer inside a block, as
/// `usable_size` does. Blocks are not checked against the free lists.
///
/// # Safety
/// `p` may be null or arbitrary; registered pages must not be released concurrently.
pub unsafe fn allocation_size<P: Pal>(p: *const c_void) -> usize {
    // SAFETY: forwarded from this function's contract.
    unsafe { macos_classify_allocation::<P>(p).unwrap_or(0) }
}

/// Returns true when `p` identifies an owned allocation (including zero-usable-size
/// guarded allocations) within a registered page's committed capacity.
///
/// # Safety
/// `p` may be null or arbitrary; registered pages must not be released concurrently.
pub unsafe fn allocation_is_owned<P: Pal>(p: *const c_void) -> bool {
    // SAFETY: forwarded from this function's contract.
    unsafe { macos_classify_allocation::<P>(p).is_some() }
}

#[cold]
#[inline(never)]
/// # Safety
/// Same contract as `route_free` for a nonnull `p`.
unsafe fn route_free_validated<P: Pal>(p: *mut c_void, msg: &'static str) {
    // SAFETY: the caller supplies the live pointer, page-map/backing stability, diagnostic text, and
    // callback validity required to classify `p` without racing free/realloc or teardown.
    let lookup = unsafe { validate_pointer::<P>(p, msg) };
    let validated = lookup.prepare_free::<P>();
    if let Some(validated) = validated {
        // SAFETY: the caller supplies the allocation/owner epoch through the terminal local or
        // remote mutation.
        unsafe { validated.free::<P>() };
    }
}

/// Resolve a user pointer and return its remaining usable size.
///
/// # Safety
/// `p` may be null. In configurations without registered pointer validation, a
/// nonnull `p` must identify a live allocation returned by this allocator. If
/// lookup resolves `p` to a page, that page's registration, backing, initialized
/// geometry, padding, and guard metadata must remain live and stable, with no
/// concurrent free or realloc of `p`, page-map teardown, or backing release.
/// Protocol atomic remote-free publication remains permitted. `msg` must point
/// to a live NUL-terminated UTF-8 diagnostic string whenever validation can use
/// it. Registered diagnostic callbacks and their opaque arguments must remain
/// valid for synchronous invocation, must not incompatibly reenter pointer
/// validation, and must not unwind.
unsafe fn route_usable_size<P: Pal>(p: *const c_void, msg: &'static str) -> usize {
    crate::allocator::init::debug_assert_bound_pal::<P>();
    if p.is_null() {
        return 0;
    }
    if !DEBUG_MODE && !cfg!(feature = "secure") && !GUARDED_MODE {
        // Use `page_map::lookup_registered` so uninitialized page maps or dangling
        // ZST pointers return `0` safely rather than dereferencing a null
        // page-map/submap slot.
        let Some(page) = (unsafe { page_map::lookup_registered::<P, _>(p) }) else {
            return 0;
        };
        // SAFETY: the caller's contract: `p` is a live allocation of the
        // caller's, and the lookup found its page.
        let live = unsafe {
            LivePtr::new_unchecked(page, UserPtr::new_unchecked(p.cast::<u8>().cast_mut()))
        };
        return live.usable_size().get();
    }
    // SAFETY: the caller provides the conditional live-allocation and
    // diagnostic-string obligations required by pointer validation; page-map
    // and allocation metadata remain stable throughout this query.
    let lookup = unsafe { validate_pointer::<P>(p.cast_mut(), msg) };
    match lookup {
        PointerLookup::Valid(located) => located.usable_size().get(),
        _ => 0,
    }
}

/// # Safety
/// `p` must be null or a pointer previously returned by this allocator and not yet freed.
#[inline]
pub unsafe fn free<P: Pal>(p: *mut c_void) {
    unsafe {
        route_free::<P>(p);
    }
}

/// # Safety
/// `page` must be a live abandoned page whose ownership bit was just claimed by
/// the caller, and `mt_free` must be the non-null remote free-list head.
#[cold]
#[inline(never)]
pub unsafe fn try_collect_remote_free_list<P: Pal>(page: *mut Page, mt_free: *mut Block) {
    unsafe {
        alloc_debug_assert!(!page.is_null());
        alloc_debug_assert!(!mt_free.is_null());
        OwnedAbandonedPage::new_unchecked(PagePtr::new_unchecked(page))
            .collect_after_remote_free::<P>(PublishedRemoteHead::from_raw_compat(
                BlockPtr::new_unchecked(mt_free),
            ))
            .discard();
    }
}

impl LivePtr<'_> {
    /// The start of the block the pointer is in, and the usable bytes from the
    /// pointer to the end of its allocation (`None` if the pointer is past the
    /// usable end).
    #[inline]
    fn block_and_usable_size(&self) -> (BlockPtr, Option<UsableSize>) {
        let block = self.block_start();
        let user = self.user();
        // SAFETY: the block's first word is part of the live allocation.
        let guarded = unsafe { block.is_guarded(user) };
        // SAFETY: `block` starts the allocation the pointer is in.
        let size = unsafe { LiveBlock::new_unchecked(self.page(), block, guarded) }.usable_size();
        let usable = user
            .as_ptr()
            .addr()
            .checked_sub(block.as_ptr().addr())
            .and_then(|adjust| size.checked_sub(adjust).ok());
        (block, usable)
    }

    /// The usable bytes from the pointer to the end of its allocation.
    #[inline]
    pub fn usable_size(self) -> UsableSize {
        if !self.page().has_interior_pointers() {
            // SAFETY: on a page without interior pointers a live allocation
            // starts at its block, and is not guarded (a guarded allocation
            // sets its page's interior-pointer flag).
            let block = unsafe {
                LiveBlock::new_unchecked(
                    self.page(),
                    BlockPtr::from_non_null(self.user().as_non_null().cast()),
                    false,
                )
            };
            return block.usable_size();
        }
        match self.block_and_usable_size().1 {
            Some(usable) => usable,
            None => {
                alloc_debug_assert!(false);
                UsableSize::new(0)
            }
        }
    }
}

impl AllocatedBlock {
    /// Resolve the exact user-visible usable byte capacity of a newly allocated or
    /// reallocated block, avoiding a redundant page-map lookup when neither
    /// padding nor guard pages alter the core block usable size.
    ///
    /// # Safety
    /// `self` must identify a live allocation just returned by this allocator.
    #[inline]
    pub(crate) unsafe fn resolve_usable<P: Pal>(self) -> usize {
        if !PADDING_ENABLED && !GUARDED_MODE && self.usable != 0 {
            self.usable
        } else {
            unsafe { usable_size::<P>(self.as_c_void()) }
        }
    }
}

/// # Safety
/// `p` must be null or a pointer previously returned by this allocator.
pub unsafe fn usable_size<P: Pal>(p: *const c_void) -> usize {
    unsafe { route_usable_size::<P>(p, "usable_size") }
}

/// # Safety
/// `p` must be null or a pointer previously returned by this allocator and not yet freed.
#[inline]
pub unsafe fn free_size<P: Pal>(p: *mut c_void, size: usize) {
    unsafe {
        if DEBUG_MODE {
            let available = route_usable_size::<P>(p, "free_size");
            alloc_debug_assert!(p.is_null() || size <= available || available == 0);
        }
        free::<P>(p);
    }
}

/// # Safety
/// `p` must be null or a pointer previously returned by this allocator with the given alignment.
#[inline]
pub unsafe fn free_size_aligned<P: Pal>(p: *mut c_void, size: usize, alignment: usize) {
    unsafe {
        alloc_debug_assert!(
            alignment.is_power_of_two() && (p.is_null() || p.addr().is_multiple_of(alignment))
        );
        free_size::<P>(p, size);
    }
}

/// # Safety
/// `p` must be null or a pointer previously returned by this allocator with the given alignment.
pub unsafe fn free_aligned<P: Pal>(p: *mut c_void, alignment: usize) {
    unsafe {
        alloc_debug_assert!(
            alignment.is_power_of_two() && (p.is_null() || p.addr().is_multiple_of(alignment))
        );
        free::<P>(p);
    }
}
