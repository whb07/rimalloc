//! Deallocation fast/slow routing, pointer validation, and usable-size queries.

mod abandoned;
mod padding;
pub(crate) mod validation;

pub(crate) use validation::FreeBlock;
pub(crate) use validation::{
    BlockForFree, BlockOffset, GuardedBlock, PointerLocation, PointerLookup, PoppedBlock,
    ValidatedFree,
};
#[cfg(test)]
mod tests;

use core::ffi::c_void;

#[cfg(any(debug_assertions, rimalloc_c_malloc_fast))]
use crate::allocator::block::Block;
use crate::allocator::block::block_next_with_keys;
use crate::allocator::config::INTPTR_SIZE;
use crate::allocator::config::{DEBUG_FREED_BYTE, ENCODE_FREELIST, PADDING_ENABLED};
use crate::allocator::config::{LARGE_MAX_OBJ_SIZE, MIB};
use crate::allocator::init::default_theap;
use crate::allocator::options::{OptionId, error_message};
use crate::allocator::os::os_page_size_typed;
use crate::allocator::page::Page;
use crate::allocator::page::bin_from_usable;
use crate::allocator::page_map::{lookup_page, lookup_registered_page};
use crate::allocator::scalar::DiagnosticError;
use crate::allocator::tracking::{track_free_size, track_mem_noaccess};
use crate::internal::{DEBUG_MODE, GUARDED_MODE, SECURE_MODE, TRACK_ENABLED, alloc_debug_assert};
use crate::pal;

use padding::DecodedPadding;

impl crate::allocator::page::PagePtr {
    /// # Safety
    /// - Pointer validity: `self` must be non-null and point to live initialized
    ///   page metadata; `list` must be null or point to a readable, well-formed,
    ///   terminating encoded list of aligned blocks from that page.
    /// - Lifetime: `self` and the list head/links must remain live and stable for
    ///   the traversal, or be a protocol-safe remote snapshot whose published links
    ///   remain readable and are not relinked during the call.
    /// - Aliasing: shared read-only access to page keys and list links is
    ///   permitted; no mutable alias may race the traversal.
    /// - Initialization: page keys and the encoded list must be initialized and
    ///   well-formed (terminating, same-page).
    /// - Ownership: caller retains ownership of page and list storage.
    /// - Threading: concurrent local mutation is excluded; only protocol-safe
    ///   remote-list publication of initialized links is permitted.
    /// - Unwind: must not unwind; `elem` is used only for pointer comparison and
    ///   need not be dereferenceable.
    unsafe fn free_list_contains(
        self,
        list: Option<crate::allocator::block::BlockPtr>,
        elem: crate::allocator::block::BlockPtr,
    ) -> bool {
        unsafe { crate::allocator::block::EncodedBlockIter::new(self, list) }
            .any(|block| block == elem)
    }

    /// # Safety
    /// - Pointer validity: `self` must be a live initialized page and `user` must
    ///   point into that page's backing allocation area.
    /// - Lifetime: page backing, start, and block-size metadata must remain live and
    ///   readable and stable through the call.
    /// - Aliasing: shared read-only access to page geometry is permitted; no
    ///   mutable alias may race the address-to-block calculation.
    /// - Initialization: page start and block size must be initialized and the
    ///   allocation area must contain `user`; block size must partition the page
    ///   geometry so the derived block start is non-null and no later than `user`.
    /// - Ownership: caller retains ownership of page and user storage.
    /// - Threading: concurrent free/realloc or page teardown must not race.
    /// - Unwind: must not unwind.
    #[inline(never)]
    unsafe fn block_start_for(
        self,
        user: crate::allocator::ptr::UserPtr,
    ) -> crate::allocator::block::BlockPtr {
        let start = unsafe { self.start() };
        let user_addr = user.as_ptr().addr();
        let diff = user_addr.wrapping_sub(start.as_ptr().addr());
        let block_size = unsafe { self.block_size().get() };
        let adjust = if block_size.is_power_of_two() {
            diff & (block_size - 1)
        } else {
            diff % block_size
        };
        // SAFETY: the block start is a page block, so its address is nonzero.
        unsafe { start.block_at(user_addr.wrapping_sub(adjust)) }
    }

    /// # Safety
    /// - Pointer validity: `self` must be non-null live initialized page metadata;
    ///   `block` must be a readable aligned block location in that page.
    /// - Lifetime: page backing, initialized keys, local lists, and any remote
    ///   snapshot must remain live and stable for the call; the block may already
    ///   be free but must remain comparable.
    /// - Aliasing: shared read-only access to keys/lists is permitted; no mutable
    ///   alias may race the traversal.
    /// - Initialization: page keys and local lists must be initialized and
    ///   well-formed; remote snapshot must contain initialized readable links not
    ///   relinked after publication.
    /// - Ownership: caller must locally own the page or hold its abandoned-page
    ///   claim; caller retains ownership.
    /// - Threading: concurrent local mutation is excluded; only protocol atomic
    ///   remote publication of initialized links is permitted.
    /// - Unwind: diagnostic callback must not unwind.
    unsafe fn scan_lists_for_double_free(self, block: crate::allocator::block::BlockPtr) -> bool {
        let in_free = unsafe { self.free_list_contains(self.free().head(), block) };
        let in_local_free = unsafe { self.free_list_contains(self.local_free().head(), block) };
        let thread_free =
            crate::allocator::block::BlockPtr::new(unsafe { self.thread_free_head() });
        let in_thread_free = unsafe { self.free_list_contains(thread_free, block) };
        if in_free || in_local_free || in_thread_free {
            let block_size = unsafe { self.block_size().get() };
            // `block`/`block_size` are validated for the diagnostic; the
            // registered error callback is synchronous, non-unwinding, and does
            // not incompatibly reenter page/list mutation.
            error_message(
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

    /// # Safety
    /// `self` must identify live initialized page metadata (pointer validity, lifetime, initialization)
    /// and `block` must identify a readable, aligned block location in that page (pointer validity,
    /// aliasing, initialization); the block may already be free. The page backing,
    /// initialized encoded-list keys, and local free-list heads and links must remain readable and
    /// stable for the call (lifetime, aliasing, ownership, threading). The caller must locally own the
    /// page or hold its abandoned-page claim. Concurrent protocol remote-free publication may update
    /// the remote head only after initializing each readable link and must not relink an
    /// already-published node. Any registered diagnostic callback must not unwind.
    unsafe fn check_double_free(self, block: crate::allocator::block::BlockPtr) -> bool {
        if !ENCODE_FREELIST || (!crate::internal::SECURE_MODE && !DEBUG_MODE) {
            return false;
        }

        let keys = unsafe { self.keys() };
        let n = unsafe { block_next_with_keys(self, block, keys) };
        if !n.addr().is_multiple_of(INTPTR_SIZE) {
            return false;
        }
        let same_page = if n.is_null() {
            true
        } else {
            unsafe { self.area().is_some_and(|area| area.contains(n)) }
        };
        if !same_page {
            return false;
        }
        unsafe { self.scan_lists_for_double_free(block) }
    }

    /// Return the usable size of one validated block, excluding padding or its
    /// trailing guard page as applicable.
    ///
    /// # Safety
    /// `self` must identify live initialized page metadata with stable block-size
    /// and usable-size fields (pointer validity, lifetime, initialization). When padding is enabled and
    /// `is_guarded` is false, `block` must be the aligned start of a live block in `self` (pointer
    /// validity, aliasing); its initialized padding trailer and the page keys used by its canary must
    /// remain readable and stable (lifetime, aliasing, ownership, threading), with no concurrent free,
    /// realloc, or user write to that trailer. When `is_guarded` is true, it must truthfully classify
    /// the block and the page's block size must cover its trailing OS guard page; allocator OS-page
    /// configuration must be initialized and stable. The page registration, metadata, and backing must
    /// not be concurrently torn down or released. No unwind is expected.
    pub(crate) unsafe fn usable_size_of(
        self,
        block: crate::allocator::block::BlockPtr,
        is_guarded: bool,
    ) -> crate::allocator::scalar::UsableSize {
        if is_guarded {
            let bsize = unsafe { self.block_size().get() };
            let os_page_size = os_page_size_typed().get();
            return crate::allocator::scalar::UsableSize::new(bsize)
                .checked_sub(os_page_size)
                .unwrap_or_else(|_| crate::allocator::scalar::UsableSize::new(0));
        }
        if !PADDING_ENABLED {
            return unsafe { self.usable_block_size() };
        }

        let decoded = unsafe { self.decode_padding(block) };
        alloc_debug_assert!(decoded.is_ok());
        if let Ok(DecodedPadding { block_size, delta }) = decoded {
            alloc_debug_assert!(delta <= block_size);
            crate::allocator::scalar::UsableSize::new(block_size)
                .checked_sub(delta)
                .unwrap_or_else(|_| crate::allocator::scalar::UsableSize::new(0))
        } else {
            crate::allocator::scalar::UsableSize::new(0)
        }
    }

    /// # Safety
    /// `self` must identify the live owning page of the freed block (pointer validity,
    /// lifetime, initialization, ownership). The page's usable-size and
    /// block-size metadata must remain readable and stable (aliasing, threading), and the current
    /// thread's heap stats must be live and exclusively mutable (ownership, threading). No unwind is
    /// expected from stats helpers.
    unsafe fn record_free_stat(self) {
        if !crate::allocator::config::STATS_ENABLED {
            return;
        }

        let theap = unsafe { default_theap() };
        if !unsafe { theap.is_initialized() } {
            return;
        }

        let bsize = unsafe { self.usable_block_size() };
        if bsize.get() <= LARGE_MAX_OBJ_SIZE {
            unsafe { (*theap.stats()).malloc_normal.decrease(bsize.get()) };
            let bin = bin_from_usable(bsize);
            unsafe { (*theap.stats()).malloc_bins[bin.as_usize()].decrease(1) };
        } else {
            let page_block_size = unsafe { self.block_size().get() };
            unsafe { (*theap.stats()).malloc_huge.decrease(page_block_size) };
        }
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

impl crate::allocator::page::LocalPage {
    /// Handle a locally owned page whose last allocated block was just freed.
    ///
    /// Outlined cold so `LocalPage::free_block` stays tiny and inlines into
    /// `route_free` without spilling callee-saved registers.
    ///
    /// # Safety
    /// Same ownership, queue, retirement, and callback obligations as
    /// `LocalPage::free_block` for a locally owned page whose `used` count just
    /// reached zero.
    #[cold]
    #[inline(never)]
    unsafe fn free_block_empty(self) {
        let page_ptr = self.page();
        if unsafe { page_ptr.is_in_full() } {
            let full_page = unsafe { self.into_full_after_classification() };
            let Ok(all_free) = full_page.try_mark_all_free() else {
                alloc_debug_assert!(false);
                return;
            };
            unsafe {
                let pq = page_ptr.queue();
                let full_queue = crate::allocator::page::FullPageQueue::new_unchecked(pq);
                let _ = all_free.free_from_full(full_queue);
            }
        } else if unsafe { page_ptr.retire_expire().is_none() } {
            let active = unsafe { self.into_active_after_classification() };
            let Ok(all_free) = active.try_mark_all_free() else {
                alloc_debug_assert!(false);
                return;
            };
            unsafe { all_free.retire() };
        }
    }

    /// # Safety
    /// `self` must identify a live page owned by the current thread and `block_wrapper` must
    /// identify one allocated block from that page, already validated and not concurrently freed or
    /// reallocated (pointer validity, lifetime, initialization, aliasing, ownership, threading). The
    /// page registration, backing, geometry, keys, padding and guard metadata must remain live and
    /// stable through the call. The caller must have exclusive access to the block link, local free
    /// list, used count, retirement state, owning normal/full queue, and current-thread stats;
    /// protocol remote publication may occur only through allocator atomics. When `mode` requests full
    /// handling, the page's full-queue membership must match its flag. Tracking, diagnostic, arena, and
    /// purge callbacks and opaque arguments must remain valid for synchronous invocation, exclude
    /// incompatible reentry that mutates this page or heap, and must not unwind.
    #[inline(always)]
    unsafe fn free_block(
        self,
        block_wrapper: crate::allocator::free::BlockForFree,
        mode: LocalFreeMode,
    ) {
        let page_ptr = self.page();
        let block_ptr = block_wrapper.block();
        let block = block_ptr.as_ptr();
        let was_guarded = block_wrapper.is_guarded();
        let check_full = mode.check_full();

        let is_double_free = unsafe { page_ptr.check_double_free(block_ptr) };
        if is_double_free {
            return;
        }
        if !was_guarded {
            unsafe { page_ptr.check_padding(block_ptr) };
        }
        unsafe { page_ptr.record_free_stat() };
        if TRACK_ENABLED {
            let usable = unsafe { page_ptr.usable_size_of(block_ptr, was_guarded).get() };
            let poison_size = unsafe { page_ptr.block_size().get() };
            unsafe {
                track_free_size(block, usable);
                track_mem_noaccess(block, poison_size);
            }
        } else if DEBUG_MODE && !was_guarded {
            let block_size = unsafe { page_ptr.block_size().get() };
            unsafe {
                crate::pal::memset_fast(block.cast::<u8>(), DEBUG_FREED_BYTE, block_size);
            }
        }

        // SAFETY: after validation/accounting, the caller still exclusively owns this page's block
        // link, local list, used count, retirement state, and queue membership. This publication
        // pushes the block onto the local free list with stable page keys encoding.
        let (used, local_page) = unsafe { self.push_free_block(block_wrapper.into_free_block()) };
        if used.get() == 0 {
            unsafe { local_page.free_block_empty() };
        } else if check_full {
            let is_full = unsafe { page_ptr.is_in_full() };
            if is_full {
                let full_page = unsafe { local_page.into_full_after_classification() };
                let _ = unsafe { full_page.move_from_full_queue() };
            }
        }
    }
}

impl crate::allocator::page::ForeignPage {
    /// # Safety
    /// `self` must identify a live page not owned by the current thread and `block_wrapper` must
    /// identify one allocated block from that page, already validated and not concurrently freed or
    /// reallocated. The page registration, backing, geometry, keys, guard metadata, atomic owner word,
    /// and atomic remote-free word must remain live through publication. The caller must exclusively own
    /// the block link while it is encoded and published; concurrent owner changes and other remote frees
    /// are permitted only through allocator atomics. If publication observes an abandoned owner, the
    /// page's abandoned/arena metadata and backing must remain valid through collection. Current-thread
    /// stats access and tracking must follow allocator protocol. Tracking, diagnostic, arena, and purge
    /// callbacks and opaque arguments must remain valid for synchronous invocation, exclude incompatible
    /// reentry that mutates this block or page, and must not unwind.
    #[inline]
    pub(crate) unsafe fn free_block(self, block_wrapper: crate::allocator::free::BlockForFree) {
        let page_ptr = self.page();
        let bp = block_wrapper.block();
        let block = bp.as_ptr();
        let was_guarded = block_wrapper.is_guarded();

        if !was_guarded {
            unsafe { page_ptr.check_padding(bp) };
        }
        unsafe { page_ptr.record_free_stat() };
        if TRACK_ENABLED {
            let usable = unsafe { page_ptr.usable_size_of(bp, was_guarded).get() };
            let poison_size = unsafe { page_ptr.block_size().get() };
            unsafe {
                track_free_size(block, usable);
                track_mem_noaccess(block, poison_size);
            }
        } else if DEBUG_MODE && !was_guarded {
            let usable = unsafe { page_ptr.usable_size_of(bp, false).get() };
            let dbgsize = usable.min(MIB);
            unsafe {
                crate::pal::memset_fast(block.cast::<u8>(), DEBUG_FREED_BYTE, dbgsize);
            }
        }

        match unsafe { self.push_remote_free(bp) } {
            crate::allocator::page::RemoteFreeTransition::Published => {}
            crate::allocator::page::RemoteFreeTransition::ClaimedAbandoned {
                page: owned,
                head,
            } => {
                alloc_debug_assert!(unsafe { page_ptr.is_abandoned() });
                unsafe { owned.collect_after_remote_free(head).discard() };
            }
        }
    }
}

impl crate::allocator::page::PagePtr {
    /// # Safety
    /// `self`, `block`, and `p` must identify the same live guarded allocation (pointer validity,
    /// lifetime, aliasing, initialization, ownership, threading). The page's backing, start, block size,
    /// interior-pointer geometry, `MemId`, and guard tag must remain readable and stable through the
    /// permission transition; the block must not be pinned or concurrently freed, reused, unmapped, or
    /// torn down. The OS page size and protection dispatch must be initialized and stable, the derived
    /// guard page must be aligned and mapped for unprotection, and warning callbacks and opaque
    /// arguments must remain valid for synchronous, non-unwinding reporting and must not incompatibly
    /// reenter this page/guard/OS-protection transition.
    unsafe fn unguard_block(
        self,
        block: crate::allocator::free::GuardedBlock,
        _p: crate::allocator::ptr::UserPtr,
    ) {
        if !GUARDED_MODE {
            return;
        }

        let block_raw = block.block().as_ptr();
        #[cfg(debug_assertions)]
        // SAFETY: the validated guarded block and live page keep block tags and interior-pointer flags
        // readable.
        unsafe {
            let p_raw = _p.as_ptr();
            alloc_debug_assert!(block.block().is_guarded(_p));
            alloc_debug_assert!(self.has_interior_pointers());
            alloc_debug_assert!(
                p_raw.offset_from(block_raw.cast::<u8>()) >= core::mem::size_of::<Block>() as isize
            );
            alloc_debug_assert!(crate::allocator::block::BlockTag::is_guarded(block.block()));
        }

        let bsize = unsafe { self.block_size().get() };
        let psize = os_page_size_typed().get();
        alloc_debug_assert!(bsize > psize);
        if unsafe { self.memid().is_pinned() } {
            return;
        }

        let gpage = unsafe { block_raw.cast::<u8>().add(bsize - psize) };
        if gpage.addr().is_multiple_of(psize) {
            unsafe { crate::allocator::os::os_unprotect(gpage, psize) };
        }
    }

    // The fast-malloc assembly reaches this through the generic free shims below.
    /// # Safety
    /// `self` must identify live registered page metadata and `user` must identify a live user pointer
    /// within one block of that page. Page start/block-size/interior/guard metadata and backing must
    /// remain readable and stable through the returned lookup's use, without concurrent free, realloc,
    /// page-map teardown, or backing release. When block-start validation is enabled by the build, `user`
    /// must be the exact block start unless the page permits interior pointers.
    pub(crate) unsafe fn validate_block(
        self,
        user: crate::allocator::ptr::UserPtr,
    ) -> crate::allocator::free::PointerLookup {
        // SAFETY: the caller couples `user` to this live page and keeps its complete block geometry,
        // backing, and guard/interior metadata stable for the coherent location calculation.
        let location = unsafe { self.locate_pointer(user, SECURE_MODE, true) };

        crate::allocator::free::PointerLookup::Valid {
            user,
            page: self,
            location,
        }
    }

    /// # Safety
    /// `self` and `user` must identify the same live allocation. The page's backing, start, block size,
    /// interior-pointer policy, and guard metadata must remain readable and stable through the call,
    /// without concurrent free, realloc, page-map teardown, or backing release. When unalignment is
    /// requested or supported, the allocation area must contain `user`, its nonzero block size must
    /// partition the page geometry, and the derived block start must be nonnull and no later than
    /// `user`. When `assert_block_start` is set, a page without interior pointers must have `user` at
    /// its exact block start.
    unsafe fn locate_pointer(
        self,
        user: crate::allocator::ptr::UserPtr,
        force_unalign: bool,
        assert_block_start: bool,
    ) -> crate::allocator::free::PointerLocation {
        // SAFETY: the caller couples the live user allocation to this page and keeps its complete block,
        // interior-pointer, backing, and guard geometry stable for this coherent classification epoch.
        unsafe {
            let user_raw = user.as_ptr();
            let has_interior = self.has_interior_pointers();

            let block = if has_interior || force_unalign {
                self.block_start_for(user)
            } else {
                self.start().block_at(user_raw.addr())
            };
            if assert_block_start && !has_interior {
                alloc_debug_assert!(self.block_start_for(user).as_ptr() == user_raw.cast());
            }

            let offset = crate::allocator::free::BlockOffset(
                (user_raw as usize) - (block.as_ptr() as usize),
            );
            if GUARDED_MODE && block.is_guarded(user) {
                crate::allocator::free::PointerLocation::Guarded {
                    block: crate::allocator::free::GuardedBlock::after_guarded_detection(block),
                    offset,
                }
            } else {
                crate::allocator::free::PointerLocation::Interior { block, offset }
            }
        }
    }
}

/// # Safety
/// The allocator page map must be initialized and remain stable against teardown. In debug or
/// secure configurations, `user` may contain any nonnull address; any returned page registration,
/// backing, and allocation-area metadata must remain live and stable through the returned
/// `PagePtr`'s use. In unchecked configurations, `user` must instead belong to a live allocator
/// allocation whose published page-map entry, page metadata, and backing remain live and stable
/// through the returned `PagePtr`'s use.
unsafe fn lookup_pointer_page(
    user: crate::allocator::ptr::UserPtr,
) -> Option<crate::allocator::page::PagePtr> {
    let p = user.as_ptr();
    if DEBUG_MODE || cfg!(feature = "secure") {
        // SAFETY: the allocator page map is initialized and stable against teardown. The registered
        // lookup accepts an arbitrary nonnull address and returns a live page registration, if any;
        // that page's backing and area metadata remain readable while containment is checked.
        let page = unsafe { lookup_registered_page(p) }?;
        let contains = unsafe { page.area().is_some_and(|area| area.contains(user.as_ptr())) };
        contains.then_some(page)
    } else {
        // SAFETY: unchecked configurations require `user` to belong to a live allocator allocation;
        // its page-map entry and page metadata remain published and stable through the returned use.
        unsafe { lookup_page(p) }
    }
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
pub(crate) unsafe fn free_generic_local(page: *mut Page, p: *mut c_void) {
    alloc_debug_assert!(!p.is_null() && !page.is_null());
    // SAFETY: the assembly caller supplies nonnull page/user addresses for the same live allocation;
    // these constructors record identity without dereferencing either pointer.
    let (page, user) = unsafe {
        (
            crate::allocator::page::PagePtr::new_unchecked(page),
            crate::allocator::ptr::UserPtr::new_unchecked(p.cast::<u8>()),
        )
    };
    // SAFETY: the caller keeps this allocation's page geometry, backing, and guard metadata live and
    // stable while validation derives the exact block and prepares any guard transition.
    let validated = unsafe { page.validate_block(user).prepare_free() };
    let Some(validated) = validated else {
        return;
    };

    // Validation completes before local ownership is classified from the assembly-selected entry.
    // SAFETY: this local assembly operand is selected only after the fast caller classifies `page`
    // as current-thread owned; that owner state remains stable through the terminal local mutation.
    let page_wrapper = unsafe { crate::allocator::page::LocalPage::new_unchecked(validated.page) };

    // SAFETY: the caller supplies exclusive local page/free-list/full-queue/accounting access; the
    // validated block belongs to this page and callbacks cannot incompatibly reenter or unwind.
    unsafe { page_wrapper.free_block(validated.block, LocalFreeMode::TrackAndCheckFull) };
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
pub(crate) unsafe fn free_generic_remote(page: *mut Page, p: *mut c_void) {
    alloc_debug_assert!(!p.is_null() && !page.is_null());
    // SAFETY: the assembly caller supplies nonnull page/user addresses for the same live allocation;
    // these constructors record identity without dereferencing either pointer.
    let (page, user) = unsafe {
        (
            crate::allocator::page::PagePtr::new_unchecked(page),
            crate::allocator::ptr::UserPtr::new_unchecked(p.cast::<u8>()),
        )
    };
    // SAFETY: the caller keeps this allocation's page geometry, backing, and guard metadata live and
    // stable while validation derives the exact block and prepares any guard transition.
    let validated = unsafe { page.validate_block(user).prepare_free() };
    let Some(validated) = validated else {
        return;
    };

    // Validation completes before foreign ownership is classified from the assembly-selected entry.
    // SAFETY: this remote assembly operand is selected only after the fast caller classifies `page`
    // as foreign; that owner state remains protocol-stable through atomic publication.
    let page_wrapper =
        unsafe { crate::allocator::page::ForeignPage::new_unchecked(validated.page) };

    // SAFETY: the validated block belongs to this live foreign page, whose atomic remote-free word
    // is the sole publication path; callbacks cannot incompatibly reenter or unwind.
    unsafe { page_wrapper.free_block(validated.block) };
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
pub(crate) unsafe fn validate_pointer(
    p: *mut c_void,
    msg: &'static str,
) -> crate::allocator::free::PointerLookup {
    use crate::allocator::free::PointerLookup;
    use crate::allocator::ptr::UserPtr;
    if p.is_null() {
        return PointerLookup::Null;
    }
    // SAFETY: the null case returned above; `UserPtr` adds no dereference or
    // allocation-liveness claim beyond recording this nonnull address.
    let user_ptr = unsafe { UserPtr::new_unchecked(p.cast::<u8>()) };

    // SAFETY: the allocator page map is initialized and stable against
    // teardown. In unchecked configurations the caller supplies a live
    // allocator pointer; registered configurations validate arbitrary input.
    let registered_page = unsafe { lookup_pointer_page(user_ptr) };

    let Some(page_ptr) = registered_page else {
        if DEBUG_MODE || cfg!(feature = "secure") {
            error_message(
                DiagnosticError::InvalidInput,
                format_args!("{msg}: invalid pointer: {p:p}\n"),
            );
        }
        return PointerLookup::Invalid;
    };

    if (DEBUG_MODE || cfg!(feature = "secure"))
        && !p.addr().is_multiple_of(INTPTR_SIZE)
        && !unsafe { page_ptr.has_interior_pointers() }
        && !OptionId::GuardedPrecise.is_enabled()
    {
        error_message(
            DiagnosticError::InvalidInput,
            format_args!("{msg}: invalid (unaligned) pointer: {p:p}\n"),
        );
        return PointerLookup::Invalid;
    }

    // SAFETY: successful lookup couples `user_ptr` to this live registered
    // page. Its initialized block geometry and guard metadata remain readable
    // and stable while the exact block and interior offset are classified.
    let location = unsafe { page_ptr.locate_pointer(user_ptr, false, false) };

    PointerLookup::Valid {
        user: user_ptr,
        page: page_ptr,
        location,
    }
}

impl crate::allocator::free::PointerLookup {
    #[inline(always)]
    /// # Safety
    /// A valid `self` must still identify the same live registered allocation, page backing, block,
    /// and guard metadata produced by pointer validation. They must remain stable against concurrent
    /// free, realloc, page-map teardown, or backing release through the returned witness's use. For a
    /// guarded block, its protection geometry and initialized OS protection dispatch must remain valid
    /// for synchronous unprotection. Warning callbacks and opaque arguments used by an unprotect
    /// failure must remain valid, exclude incompatible reentry, and must not unwind.
    unsafe fn prepare_free(self) -> Option<crate::allocator::free::ValidatedFree> {
        let crate::allocator::free::PointerLookup::Valid {
            user,
            page,
            location,
        } = self
        else {
            return None;
        };
        let block = match location {
            crate::allocator::free::PointerLocation::Interior { block, .. } => {
                // SAFETY: `PointerLookup::Valid` proved `block` is a live block start.
                unsafe { crate::allocator::free::BlockForFree::new(block, false) }
            }
            crate::allocator::free::PointerLocation::Guarded { block, .. } => {
                let block_ptr = block.block();
                if GUARDED_MODE {
                    // SAFETY: `PointerLocation::Guarded` carries the guarded-block witness
                    // produced by `locate_pointer`, and the caller keeps page, block, and
                    // guard geometry live and stable.
                    unsafe { page.unguard_block(block, user) };
                }
                // SAFETY: `block_ptr` is the validated guarded block start just unguarded above.
                unsafe { crate::allocator::free::BlockForFree::new(block_ptr, true) }
            }
        };
        Some(crate::allocator::free::ValidatedFree { page, block })
    }
}

impl crate::allocator::free::ValidatedFree {
    #[inline(always)]
    /// # Safety
    /// `self` must identify one live allocator allocation whose page registration, backing, block
    /// geometry, owner metadata, keys, free lists, and accounting remain valid through this terminal
    /// free. It must not race another free/realloc, page-map teardown, backing release, or non-protocol
    /// owner mutation. Local state must be exclusively mutable by the current thread; remote publication
    /// may occur only through the allocator atomics. Registered callbacks and opaque arguments
    /// must be valid for synchronous invocation, exclude incompatible reentry, and must not unwind.
    unsafe fn free(self) {
        // SAFETY: the primitive returns the executing thread id, and the validated page's owner word
        // remains live and protocol-stable while it is loaded and classified exactly once.
        let route = unsafe {
            let current_tid = pal::thread_id();
            self.page.snapshot_free_route(current_tid)
        };

        match route {
            crate::allocator::page::FreeRouteSnapshot::LocalFast(local_page) => {
                // SAFETY: the route snapshot proves current-thread ownership; the caller supplies
                // exclusive local free-list/accounting mutation and stable allocation metadata.
                unsafe { local_page.free_block(self.block, LocalFreeMode::TrackOnly) };
            }
            // SAFETY: `route` was sampled from `self.page` in the same stable owner epoch, and the
            // caller supplies the matching local-exclusive or remote-atomic mutation obligations.
            route => unsafe { self.free_slow(route) },
        }
    }

    #[cold]
    #[inline(never)]
    /// # Safety
    /// `self` must identify one live validated allocation, and `route` must be the still-current owner
    /// snapshot taken from that same page. Page registration, backing, geometry, keys, free lists, and
    /// accounting must remain valid until the selected terminal mutation. Local routes require exclusive
    /// current-thread mutation; foreign and abandoned routes permit only protocol atomic publication.
    /// The operation must not race another free/realloc, teardown, backing release, or owner relink.
    /// Registered callbacks and opaque arguments must be synchronously valid, exclude incompatible
    /// reentry, and must not unwind.
    pub(crate) unsafe fn free_slow(self, route: crate::allocator::page::FreeRouteSnapshot) {
        let block = self.block;
        // `self` was produced by `validate_pointer`, which already derived the
        // interior-corrected block and resolved guard state. Route the typed witness
        // directly to the block free functions instead of re-deriving from the raw
        // pointer via `free_generic_local`/`free_generic_remote` (which would also
        // double-call `unguard_block` on guarded blocks).
        match route {
            crate::allocator::page::FreeRouteSnapshot::LocalFast(local_page) => {
                // SAFETY: this matching route proves current-thread ownership, and the caller supplies
                // exclusive local free-list/accounting mutation for the validated block.
                unsafe { local_page.free_block(block, LocalFreeMode::TrackOnly) };
            }
            crate::allocator::page::FreeRouteSnapshot::LocalSlow(local_page) => {
                // Local page with flags set (e.g. in the full queue): check for unfull.
                // SAFETY: this matching route proves current-thread ownership, and the caller supplies
                // exclusive local free-list, full-queue, and accounting mutation.
                unsafe { local_page.free_block(block, LocalFreeMode::TrackAndCheckFull) };
            }
            crate::allocator::page::FreeRouteSnapshot::ForeignPlain(foreign_page)
            | crate::allocator::page::FreeRouteSnapshot::ForeignSlow(foreign_page) => {
                // Remote (plain or with flags): push onto the owning thread's free list.
                // The flag distinction collapses here because validation already resolved
                // the block; `ForeignPage::free_block` does not branch on page flags.
                // SAFETY: the matching foreign route and caller contract keep the page live while the
                // block is published through its atomic remote-free protocol.
                unsafe { foreign_page.free_block(block) };
            }
            crate::allocator::page::FreeRouteSnapshot::Abandoned(abandoned_page) => {
                // SAFETY: the matching abandoned route keeps the page/arena ownership epoch live while
                // the block is published and any protocol reclamation is attempted.
                unsafe { abandoned_page.remote_free_page().free_block(block) };
            }
            crate::allocator::page::FreeRouteSnapshot::AbandonedMapped(abandoned_page) => {
                // SAFETY: the matching mapped-abandoned route keeps page-map/backing ownership live
                // while the block is published and any protocol reclamation is attempted.
                unsafe { abandoned_page.remote_free_page().free_block(block) };
            }
        }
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
unsafe fn free_fast_try(p: *mut c_void) -> bool {
    if !free_fast_path_enabled() {
        return false;
    }

    // SAFETY: the caller supplies a live allocator pointer, so the page map publishes its page.
    let Some(page_ptr) = (unsafe { lookup_page(p) }) else {
        return false;
    };
    // SAFETY: forwarded from this function's contract for the page just looked up.
    unsafe { free_fast_page(p, page_ptr) };
    true
}

#[inline(always)]
/// # Safety
/// Same contract as `free_fast_try` in its enabled configuration, with `page_ptr` the registered
/// page that contains `p`.
unsafe fn free_fast_page(p: *mut c_void, page_ptr: crate::allocator::page::PagePtr) {
    // SAFETY: the caller supplies one live block-start allocation and stable page-map/backing/owner
    // epoch. The release configuration excludes guarded, padded, and diagnostic pointer adjustment;
    // local mutation is exclusive and foreign publication uses the page's atomic protocol.
    unsafe {
        let current = pal::thread_id();
        match page_ptr.snapshot_free_route(current) {
            crate::allocator::page::FreeRouteSnapshot::LocalFast(local_page) => {
                let block = crate::allocator::free::BlockForFree::from_block_start_unchecked(
                    page_ptr.start().block_at(p.addr()),
                );
                local_page.free_block(block, LocalFreeMode::TrackOnly);
            }
            crate::allocator::page::FreeRouteSnapshot::ForeignPlain(foreign_page) => {
                let block = crate::allocator::free::BlockForFree::from_block_start_unchecked(
                    page_ptr.start().block_at(p.addr()),
                );
                foreign_page.free_block(block);
            }
            // As C `free`: flagged pages take the generic paths with the page in hand. This
            // configuration has no guard, padding, or pointer checks to add to that validation.
            crate::allocator::page::FreeRouteSnapshot::LocalSlow(_) => {
                free_generic_local(page_ptr.as_ptr(), p);
            }
            crate::allocator::page::FreeRouteSnapshot::ForeignSlow(_)
            | crate::allocator::page::FreeRouteSnapshot::Abandoned(_)
            | crate::allocator::page::FreeRouteSnapshot::AbandonedMapped(_) => {
                free_generic_remote(page_ptr.as_ptr(), p);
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
pub(crate) unsafe fn route_free(p: *mut c_void) {
    if p.is_null() {
        return;
    }
    // SAFETY: the caller supplies the live allocation/page/owner epoch required by the coherent
    // fast classification-and-free attempt.
    if unsafe { free_fast_try(p) } {
        return;
    }
    // SAFETY: forwarded from this function's contract.
    unsafe { route_free_validated(p, "free") };
}

/// Frees `p` when it lies in a page registered with this allocator and reports whether it did.
///
/// Unregistered pointers are left untouched, so callers that receive pointers from other
/// allocators (the macOS malloc zone) classify and free with one page-map lookup.
///
/// # Safety
/// `p` may be null or arbitrary. A pointer in a registered page must satisfy `route_free`.
#[cfg(rimalloc_osx_interpose)]
pub(crate) unsafe fn free_if_owned(p: *mut c_void) -> bool {
    // SAFETY: the registered lookup accepts arbitrary addresses.
    let Some(page) = (unsafe { lookup_registered_page(p) }) else {
        return false;
    };
    // SAFETY: a registered page holds only this allocator's blocks, so the caller's contract makes
    // `p` a live allocation of that page.
    unsafe {
        if free_fast_path_enabled() {
            free_fast_page(p, page);
        } else {
            route_free_validated(p, "free");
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
/// `p` may be null or arbitrary; registered pages must not be released concurrently.
#[cfg(any(rimalloc_osx_interpose, all(test, not(miri))))]
unsafe fn macos_classify_allocation(p: *const c_void) -> Option<usize> {
    // SAFETY: the registered lookup accepts arbitrary addresses, and a registered page's
    // initialized geometry stays readable while the caller keeps it live.
    unsafe {
        let page = lookup_registered_page(p)?;
        let area = page.area()?;
        if !area.contains(p) {
            return None;
        }
        let block_size = page.block_size().get();
        let capacity_bytes = (page.capacity().get() as usize).saturating_mul(block_size);
        let offset_in_page = p.cast::<u8>().offset_from(area.start().as_ptr()) as usize;
        if offset_in_page >= capacity_bytes {
            return None;
        }
        let user = crate::allocator::ptr::UserPtr::new_unchecked(p.cast::<u8>().cast_mut());
        let block = page.block_start_for(user);
        if !page.has_interior_pointers() && block.as_ptr().cast_const() != p.cast() {
            return None;
        }
        page.block_usable_size_from_user(block, user)
            .map(crate::allocator::scalar::UsableSize::get)
    }
}

/// Returns the usable size of the allocation that starts at `p`, or 0 when `p` is not one.
///
/// Pages that hold over-aligned allocations accept any pointer inside a block, as
/// `usable_size` does. Blocks are not checked against the free lists.
///
/// # Safety
/// `p` may be null or arbitrary; registered pages must not be released concurrently.
#[cfg(rimalloc_osx_interpose)]
pub(crate) unsafe fn allocation_size(p: *const c_void) -> usize {
    // SAFETY: forwarded from this function's contract.
    unsafe { macos_classify_allocation(p).unwrap_or(0) }
}

/// Returns true when `p` identifies an owned allocation (including zero-usable-size
/// guarded allocations) within a registered page's committed capacity.
///
/// # Safety
/// `p` may be null or arbitrary; registered pages must not be released concurrently.
#[cfg(rimalloc_osx_interpose)]
pub(crate) unsafe fn allocation_is_owned(p: *const c_void) -> bool {
    // SAFETY: forwarded from this function's contract.
    unsafe { macos_classify_allocation(p).is_some() }
}

#[cold]
#[inline(never)]
/// # Safety
/// Same contract as `route_free` for a nonnull `p`.
unsafe fn route_free_validated(p: *mut c_void, msg: &'static str) {
    // SAFETY: the caller supplies the live pointer, page-map/backing stability, diagnostic text, and
    // callback validity required to classify `p` without racing free/realloc or teardown.
    let lookup = unsafe { validate_pointer(p, msg) };
    // SAFETY: successful validation remains live and stable through guarded unprotection and the
    // returned terminal-free witness; invalid/null lookup variants are not dereferenced.
    let validated = unsafe { lookup.prepare_free() };
    if let Some(validated) = validated {
        // SAFETY: the caller supplies the allocation/owner epoch through the terminal local or
        // remote mutation.
        unsafe { validated.free() };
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
unsafe fn route_usable_size(p: *const c_void, msg: &'static str) -> usize {
    if p.is_null() {
        return 0;
    }
    if !DEBUG_MODE && !cfg!(feature = "secure") && !GUARDED_MODE {
        // Use `lookup_registered_page` so uninitialized page maps or dangling
        // ZST pointers return `0` safely rather than dereferencing a null
        // page-map/submap slot.
        let Some(page) = (unsafe { lookup_registered_page(p) }) else {
            return 0;
        };
        let user =
            unsafe { crate::allocator::ptr::UserPtr::new_unchecked(p.cast::<u8>().cast_mut()) };
        // SAFETY: lookup couples `p` to this live page; its allocation geometry,
        // padding, guard metadata, and backing remain stable for the size query.
        return unsafe { page.usable_size_typed(user) }.get();
    }
    // SAFETY: the caller provides the conditional live-allocation and
    // diagnostic-string obligations required by pointer validation; page-map
    // and allocation metadata remain stable throughout this query.
    let lookup = unsafe { validate_pointer(p.cast_mut(), msg) };
    match lookup {
        crate::allocator::free::PointerLookup::Valid { page, location, .. } => {
            unsafe { page.usable_size_at(location) }.get()
        }
        _ => 0,
    }
}

/// # Safety
/// `p` must be null or a pointer previously returned by this allocator and not yet freed.
#[inline]
pub unsafe fn free(p: *mut c_void) {
    unsafe {
        route_free(p);
    }
}

#[cfg(rimalloc_c_malloc_fast)]
#[cold]
#[inline(never)]
pub(crate) unsafe fn try_collect_remote_free_list(page: *mut Page, mt_free: *mut Block) {
    unsafe {
        alloc_debug_assert!(!page.is_null());
        alloc_debug_assert!(!mt_free.is_null());
        crate::allocator::page::OwnedAbandonedPage::new_unchecked(
            crate::allocator::page::PagePtr::new_unchecked(page),
        )
        .collect_after_remote_free(
            crate::allocator::block::PublishedRemoteHead::from_raw_compat(
                crate::allocator::block::BlockPtr::new_unchecked(mt_free),
            ),
        )
        .discard();
    }
}

impl crate::allocator::page::PagePtr {
    /// Compute the remaining usable bytes from `user` inside `block` on `self`,
    /// returning `None` if `user` lies before `block` or past the block's usable end.
    ///
    /// # Safety
    /// `block` must be the live block start in `self` for `user`, with stable page
    /// block-size, guard, and padding metadata through the query.
    #[inline]
    unsafe fn block_usable_size_from_user(
        self,
        block: crate::allocator::block::BlockPtr,
        user: crate::allocator::ptr::UserPtr,
    ) -> Option<crate::allocator::scalar::UsableSize> {
        unsafe {
            let is_guarded = block.is_guarded(user);
            let size = self.usable_size_of(block, is_guarded);
            let adjust = user.as_ptr().offset_from(block.as_ptr().cast::<u8>());
            let adjust = usize::try_from(adjust).ok()?;
            size.checked_sub(adjust).ok()
        }
    }

    /// # Safety
    /// `self` must identify the live page containing the allocation address `user`. The page's
    /// backing, start, block-size, interior-pointer, guard, and usable-size metadata must remain readable
    /// and stable through the query, without concurrent free, realloc, page-map teardown, or backing
    /// release. The derived block must precede or equal `user` within the same live user allocation.
    unsafe fn usable_aligned_size_of(
        self,
        user: crate::allocator::ptr::UserPtr,
    ) -> crate::allocator::scalar::UsableSize {
        // SAFETY: the contract couples this nonnull user address to the live page and keeps its backing,
        // block, guard, and usable-size geometry stable for this direct aligned-size calculation.
        unsafe {
            let block = self.block_start_for(user);
            match self.block_usable_size_from_user(block, user) {
                Some(usable) => usable,
                None => {
                    alloc_debug_assert!(false);
                    crate::allocator::scalar::UsableSize::new(0)
                }
            }
        }
    }

    /// # Safety
    /// `self` and `location` must have been derived together under caller-proven stable allocation
    /// geometry. The page's backing, usable-size and padding metadata, and the located block and guard
    /// classification must remain live, readable, and stable through the query, without concurrent
    /// free, realloc, page-map teardown, or backing release. The recorded offset must not exceed the
    /// located block's usable size.
    #[inline(always)]
    pub(crate) unsafe fn usable_size_at(
        self,
        location: crate::allocator::free::PointerLocation,
    ) -> crate::allocator::scalar::UsableSize {
        unsafe {
            let size = self.usable_size_of(location.block(), location.is_guarded());
            let adjust = location.offset().0;
            if adjust == 0 {
                return size;
            }
            alloc_debug_assert!(adjust <= size.get());
            size.checked_sub(adjust)
                .unwrap_or_else(|_| crate::allocator::scalar::UsableSize::new(0))
        }
    }

    /// # Safety
    ///
    /// `self` must be the live page containing the allocation identified by `user`,
    /// which must have been returned by this allocator, not yet freed, and remain
    /// valid for this operation. Its geometry, padding, and allocation metadata
    /// must remain stable for the call, with no concurrent free or reallocation of
    /// `user`.
    pub(crate) unsafe fn usable_size_typed(
        self,
        user: crate::allocator::ptr::UserPtr,
    ) -> crate::allocator::scalar::UsableSize {
        unsafe {
            if !self.has_interior_pointers() {
                let block =
                    crate::allocator::block::BlockPtr::from_non_null(user.as_non_null().cast());
                self.usable_size_of(block, false)
            } else {
                self.usable_aligned_size_of(user)
            }
        }
    }
}

impl crate::allocator::layout::AllocatedBlock {
    /// Resolve the exact user-visible usable byte capacity of a newly allocated or
    /// reallocated block, avoiding a redundant page-map lookup when neither
    /// padding nor guard pages alter the core block usable size.
    ///
    /// # Safety
    /// `self` must identify a live allocation just returned by this allocator.
    #[inline]
    pub(crate) unsafe fn resolve_usable(self) -> usize {
        if !crate::allocator::config::PADDING_ENABLED && !GUARDED_MODE && self.usable != 0 {
            self.usable
        } else {
            unsafe { usable_size(self.as_c_void()) }
        }
    }
}

/// # Safety
/// `p` must be null or a pointer previously returned by this allocator.
pub(crate) unsafe fn usable_size(p: *const c_void) -> usize {
    unsafe { route_usable_size(p, "usable_size") }
}

/// # Safety
/// `p` must be null or a pointer previously returned by this allocator and not yet freed.
#[inline]
pub(crate) unsafe fn free_size(p: *mut c_void, size: usize) {
    unsafe {
        if DEBUG_MODE {
            let available = route_usable_size(p, "free_size");
            alloc_debug_assert!(p.is_null() || size <= available || available == 0);
        }
        free(p);
    }
}

/// # Safety
/// `p` must be null or a pointer previously returned by this allocator with the given alignment.
#[inline]
pub(crate) unsafe fn free_size_aligned(p: *mut c_void, size: usize, alignment: usize) {
    unsafe {
        alloc_debug_assert!(
            alignment.is_power_of_two() && (p.is_null() || (p as usize).is_multiple_of(alignment))
        );
        free_size(p, size);
    }
}

/// # Safety
/// `p` must be null or a pointer previously returned by this allocator with the given alignment.
#[cfg(rimalloc_export_cxx_aliases)]
pub(crate) unsafe fn free_aligned(p: *mut c_void, alignment: usize) {
    unsafe {
        alloc_debug_assert!(
            alignment.is_power_of_two() && (p.is_null() || (p as usize).is_multiple_of(alignment))
        );
        free(p);
    }
}
