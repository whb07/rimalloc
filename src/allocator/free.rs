//! Mechanical translation of the early `src/free.c` free-path helpers.

mod abandoned;
mod padding;
#[cfg(test)]
mod tests;

use core::ffi::c_void;
use core::ptr;

use crate::allocator::arena::{
    _mi_arenas_page_free_internal, _mi_arenas_page_try_reabandon_to_mapped_arena,
    _mi_arenas_page_unabandon_internal,
};
use crate::allocator::options::{_mi_error_message_fmt, OptionId, option_is_enabled};
use crate::allocator::page::{
    _mi_page_retire_internal, _mi_page_unfull_internal, _mi_theap_page_reclaim,
    MI_MEDIUM_MAX_OBJ_SIZE, mi_bin_from_usable, mi_page_is_abandoned,
};
use crate::allocator::tracking::mi_track_free_size;
use crate::types::MI_INTPTR_SIZE;
use crate::types::DiagnosticError;
use crate::allocator::os::_mi_os_page_size_typed;
use crate::allocator::page::{mi_block_ptr_is_guarded, mi_page_all_free, mi_page_block_size, mi_page_has_interior_pointers, mi_page_is_abandoned_mapped, mi_page_is_full, mi_page_is_mostly_used, mi_page_is_owned, mi_page_is_singleton, mi_page_queue, mi_page_start, mi_page_thread_free, mi_page_usable_block_size};
use crate::allocator::page_map::{_mi_ptr_page, _mi_safe_ptr_page_registered};
use crate::allocator::thread_heap::mi_theap_is_initialized;
use crate::internal::{MI_DEBUG, MI_GUARDED, MI_SECURE, MI_TRACK_ENABLED};
use crate::types::{MI_LARGE_MAX_OBJ_SIZE, MI_MIB};
use crate::types::freelist_wrappers::{mi_block_nextx, mi_is_in_same_page, mi_page_keys};
use crate::pal;
use crate::allocator::init::{_mi_page_associated_theap_peek, _mi_theap_default, _mi_thread_is_initialized};
use crate::types::{Block, MI_DEBUG_FREED, MI_ENCODE_FREELIST, MI_PADDING, Page, ThreadHeap};

use abandoned::collect_after_remote_free;
pub(crate) use padding::_mi_padding_shrink;
use padding::{DecodedPadding, mi_check_padding, mi_page_decode_padding};

/// # Safety
/// - Pointer validity: `page` must be non-null and point to live initialized
///   page metadata; `list` must be null or point to a readable, well-formed,
///   terminating encoded list of aligned blocks from that page.
/// - Lifetime: `page` and the list head/links must remain live and stable for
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
unsafe fn mi_list_contains(
    page: *const Page,
    list: *const Block,
    elem: *const Block,
) -> bool {
    unsafe { crate::types::freelist_wrappers::EncodedBlockIter::new(page, list) }
        .any(|block| ptr::eq(elem, block))
}

/// # Safety
/// - Pointer validity: `page` must be a live initialized page and `user` must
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
unsafe fn mi_page_ptr_unalign_typed(
    page: crate::types::PagePtr,
    user: crate::types::UserPtr,
) -> crate::types::BlockPtr {
    let start = unsafe { mi_page_start(page.as_ptr()) };
    let user_addr = user.as_ptr().addr();
    let diff = user_addr.wrapping_sub(start.addr());
    let block_size = unsafe { mi_page_block_size(page.as_ptr()) };
    let adjust = if block_size.is_power_of_two() {
        diff & (block_size - 1)
    } else {
        diff % block_size
    };
    let block_addr = user_addr.wrapping_sub(adjust);
    let block_raw = if start.is_null() {
        user.as_ptr().with_addr(block_addr).cast::<Block>()
    } else {
        start.with_addr(block_addr).cast::<Block>()
    };
    unsafe { crate::types::BlockPtr::new_unchecked(block_raw) }
}

/// # Safety
/// - Pointer validity: `page` must be non-null live initialized page metadata;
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
unsafe fn mi_check_is_double_freex(page: *const Page, block: *const Block) -> bool {
    let page_ptr = unsafe { crate::types::PagePtr::new_unchecked(page.cast_mut()) };
    let in_free = unsafe { mi_list_contains(page, page_ptr.free().as_raw(), block) };
    let in_local_free = unsafe { mi_list_contains(page, page_ptr.local_free().as_raw(), block) };
    let thread_free = unsafe { mi_page_thread_free(page) };
    let in_thread_free = unsafe { mi_list_contains(page, thread_free, block) };
    if in_free || in_local_free || in_thread_free {
        let block_size = unsafe { mi_page_block_size(page) };
        // `block`/`block_size` are validated for the diagnostic; the
        // registered error callback is synchronous, non-unwinding, and does
        // not incompatibly reenter page/list mutation.
        _mi_error_message_fmt(
            DiagnosticError::Recoverable,
            format_args!("double free detected of block {block:p} with size {block_size}\n"),
        );
        return true;
    }
    false
}

/// # Safety
/// `page` must identify live initialized page metadata (pointer validity, lifetime, initialization)
/// and `block` must identify a readable, aligned block location in that page (pointer validity,
/// aliasing, initialization); the block may already be free. The page backing,
/// initialized encoded-list keys, and local free-list heads and links must remain readable and
/// stable for the call (lifetime, aliasing, ownership, threading). The caller must locally own the
/// page or hold its abandoned-page claim. Concurrent protocol remote-free publication may update
/// the remote head only after initializing each readable link and must not relink an
/// already-published node. Any registered diagnostic callback must not unwind.
unsafe fn mi_check_is_double_free(page: *const Page, block: *const Block) -> bool {
    if !MI_ENCODE_FREELIST || (!crate::internal::MI_SECURE && !MI_DEBUG) {
        return false;
    }

    let keys = unsafe { mi_page_keys(page) };
    let n = unsafe { mi_block_nextx(page, block, &keys) };
    let aligned = ((n as usize) & (MI_INTPTR_SIZE - 1)) == 0;
    if !aligned {
        return false;
    }
    let same_page = if n.is_null() {
        true
    } else {
        unsafe { mi_is_in_same_page(block.cast::<c_void>(), n.cast::<c_void>()) }
    };
    if !same_page {
        return false;
    }
    unsafe { mi_check_is_double_freex(page, block) }
}

/// Return the usable size of one validated block, excluding padding or its
/// trailing guard page as applicable.
///
/// # Safety
/// `page` must identify live initialized page metadata with stable block-size
/// and usable-size fields (pointer validity, lifetime, initialization). When padding is enabled and
/// `is_guarded` is false, `block` must be the aligned start of a live block in `page` (pointer
/// validity, aliasing); its initialized padding trailer and the page keys used by its canary must
/// remain readable and stable (lifetime, aliasing, ownership, threading), with no concurrent free,
/// realloc, or user write to that trailer. When `is_guarded` is true, it must truthfully classify
/// the block and the page's block size must cover its trailing OS guard page; allocator OS-page
/// configuration must be initialized and stable. The page registration, metadata, and backing must
/// not be concurrently torn down or released. No unwind is expected.
pub(crate) unsafe fn mi_page_usable_size_of_typed(
    page: *const Page,
    block: *const Block,
    is_guarded: bool,
) -> crate::types::UsableSize {
    if is_guarded {
        let bsize = unsafe { mi_page_block_size(page) };
        let os_page_size = _mi_os_page_size_typed().get();
        return crate::types::UsableSize::new(bsize)
            .checked_sub(os_page_size)
            .unwrap_or_else(|_| crate::types::UsableSize::new(0));
    }
    if !MI_PADDING {
        let _ = block;
        return unsafe { mi_page_usable_block_size(page) };
    }

    let decoded = unsafe { mi_page_decode_padding(page, block) };
    crate::internal::mi_assert_internal!(decoded.is_ok());
    if let Ok(DecodedPadding { block_size, delta }) = decoded {
        crate::internal::mi_assert_internal!(delta <= block_size);
        crate::types::UsableSize::new(block_size)
            .checked_sub(delta)
            .unwrap_or_else(|_| crate::types::UsableSize::new(0))
    } else {
        crate::types::UsableSize::new(0)
    }
}

/// # Safety
/// `page` must be nonnull and identify the live owning page (pointer validity, lifetime,
/// initialization, ownership) and `block` must be the aligned start of a live block in that page
/// (pointer validity, aliasing, initialization, threading) that remains stable for the query. When
/// `is_guarded` is true it must truthfully classify the block. No concurrent free/realloc or
/// teardown may race, and no unwind is expected.
unsafe fn mi_page_usable_size_of(
    page: *const Page,
    block: *const Block,
    is_guarded: bool,
) -> usize {
    unsafe { mi_page_usable_size_of_typed(page, block, is_guarded).get() }
}

/// # Safety
/// `page` must be nonnull and identify the live owning page of the freed block (pointer validity,
/// lifetime, initialization, ownership). `block` must be the start of that live block (pointer
/// validity, aliasing) but is otherwise ignored on non-stat builds. The page's usable-size and
/// block-size metadata must remain readable and stable (aliasing, threading), and the current
/// thread's heap stats must be live and exclusively mutable (ownership, threading). No unwind is
/// expected from stats helpers.
unsafe fn mi_stat_free(page: *const Page, block: *const Block) {
    let _ = block;
    if !crate::types::MI_STAT {
        return;
    }

    let theap: *mut ThreadHeap = unsafe { _mi_theap_default() };
    let initialized = unsafe { mi_theap_is_initialized(theap) };
    if !initialized {
        return;
    }

    let bsize = unsafe { mi_page_usable_block_size(page) };
    if bsize.get() <= MI_LARGE_MAX_OBJ_SIZE {
        unsafe { (*theap).stats.malloc_normal.decrease(bsize.get()) };
        if crate::types::MI_STAT {
            let bin = mi_bin_from_usable(bsize);
            unsafe { (*theap).stats.malloc_bins[bin.as_usize()].decrease(1) };
        }
    } else {
        let page_block_size = unsafe { mi_page_block_size(page) };
        unsafe { (*theap).stats.malloc_huge.decrease(page_block_size) };
    }
}

/// # Safety
/// `page_wrapper` must identify a live page owned by the current thread and `block_wrapper` must
/// identify one allocated block from that page, already validated and not concurrently freed or
/// reallocated (pointer validity, lifetime, initialization, aliasing, ownership, threading). The
/// page registration, backing, geometry, keys, padding and guard metadata must remain live and
/// stable through the call. The caller must have exclusive access to the block link, local free
/// list, used count, retirement state, owning normal/full queue, and current-thread stats;
/// protocol remote publication may occur only through allocator atomics. When `mode` requests full
/// handling, the page's full-queue membership must match its flag. Tracking, diagnostic, arena, and
/// purge callbacks and opaque arguments must remain valid for synchronous invocation, exclude
/// incompatible reentry that mutates this page or heap, and must not unwind.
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

unsafe fn mi_free_block_local(
    page_wrapper: crate::types::LocalPage,
    block_wrapper: crate::types::BlockForFree,
    mode: LocalFreeMode,
) {
    let page = page_wrapper.page().as_ptr();
    let block = block_wrapper.block().as_ptr();
    let was_guarded = block_wrapper.is_guarded();
    let check_full = mode.check_full();

    let is_double_free = unsafe { mi_check_is_double_free(page, block) };
    if is_double_free {
        return;
    }
    if !was_guarded {
        unsafe { mi_check_padding(page, block) };
    }
    unsafe { mi_stat_free(page, block) };
    let usable = unsafe { mi_page_usable_size_of(page, block, was_guarded) };
    unsafe { mi_track_free_size(block.cast::<c_void>(), usable) };
    if MI_DEBUG && !MI_TRACK_ENABLED && !was_guarded {
        let block_size = unsafe { mi_page_block_size(page) };
        unsafe {
            crate::pal::memset_fast(block.cast::<u8>(), MI_DEBUG_FREED, block_size);
        }
    }

    // SAFETY: after validation/accounting, the caller still exclusively owns this page's block
    // link, local list, used count, retirement state, and queue membership. This publication
    // pushes the block onto the local free list with stable page keys encoding.
    let (used, local_page) = unsafe { page_wrapper.push_free_block(block_wrapper.into_free_block()) };
    if used.get() == 0 {
        if unsafe { crate::allocator::page::mi_page_is_in_full(page) } {
            let full_page = unsafe { local_page.into_full_after_classification() };
            let Ok(all_free) = full_page.try_mark_all_free() else {
                crate::internal::mi_assert_internal!(false);
                return;
            };
            unsafe {
                let pq = crate::allocator::page::mi_page_queue_of(page);
                let full_queue = crate::types::FullPageQueue::new_unchecked(
                    crate::types::PageQueuePtr::new_unchecked(pq),
                );
                let _ = crate::allocator::page::_mi_page_free_full_internal(all_free, full_queue);
            }
        } else if unsafe { crate::allocator::page::mi_page_retire_expire(page).is_none() } {
            let active = unsafe { local_page.into_active_after_classification() };
            let Ok(all_free) = active.try_mark_all_free() else {
                crate::internal::mi_assert_internal!(false);
                return;
            };
            unsafe { _mi_page_retire_internal(all_free) };
        }
    } else if check_full {
        let is_full = unsafe { crate::allocator::page::mi_page_is_in_full(page) };
        if is_full {
            let full_page = unsafe { local_page.into_full_after_classification() };
            let _ = unsafe { _mi_page_unfull_internal(full_page) };
        }
    }
}

/// # Safety
/// `page_wrapper` must identify a live page not owned by the current thread and `block_wrapper` must
/// identify one allocated block from that page, already validated and not concurrently freed or
/// reallocated. The page registration, backing, geometry, keys, guard metadata, atomic owner word,
/// and atomic remote-free word must remain live through publication. The caller must exclusively own
/// the block link while it is encoded and published; concurrent owner changes and other remote frees
/// are permitted only through allocator atomics. If publication observes an abandoned owner, the
/// page's abandoned/arena metadata and backing must remain valid through collection. Current-thread
/// stats access and tracking must follow allocator protocol. Tracking, diagnostic, arena, and purge
/// callbacks and opaque arguments must remain valid for synchronous invocation, exclude incompatible
/// reentry that mutates this block or page, and must not unwind.
pub(crate) unsafe fn mi_free_block_mt(
    page_wrapper: crate::types::ForeignPage,
    block_wrapper: crate::types::BlockForFree,
) {
    let page_ptr = page_wrapper.page();
    let page = page_ptr.as_ptr();
    let bp = block_wrapper.block();
    let block = bp.as_ptr();
    let was_guarded = block_wrapper.is_guarded();

    unsafe { mi_stat_free(page, block) };
    let usable = unsafe { mi_page_usable_size_of_typed(page, block, was_guarded).get() };
    unsafe { mi_track_free_size(block.cast::<c_void>(), usable) };

    if MI_DEBUG && !MI_TRACK_ENABLED && !was_guarded {
        let dbgsize = usable.min(MI_MIB);
        unsafe {
            crate::pal::memset_fast(block.cast::<u8>(), MI_DEBUG_FREED, dbgsize);
        }
    }

    match unsafe { page_wrapper.push_remote_free(bp) } {
        crate::types::RemoteFreeTransition::Published => {}
        crate::types::RemoteFreeTransition::ClaimedAbandoned { page: owned, head } => {
            crate::internal::mi_assert_internal!(unsafe { mi_page_is_abandoned(page) });
            unsafe { collect_after_remote_free(owned, head).discard() };
        }
    }
}

/// # Safety
/// `page`, `block`, and `p` must identify the same live guarded allocation (pointer validity,
/// lifetime, aliasing, initialization, ownership, threading). The page's backing, start, block size,
/// interior-pointer geometry, `MemId`, and guard tag must remain readable and stable through the
/// permission transition; the block must not be pinned or concurrently freed, reused, unmapped, or
/// torn down. The OS page size and protection dispatch must be initialized and stable, the derived
/// guard page must be aligned and mapped for unprotection, and warning callbacks and opaque
/// arguments must remain valid for synchronous, non-unwinding reporting and must not incompatibly
/// reenter this page/guard/OS-protection transition.
unsafe fn mi_block_unguard(
    page: crate::types::PagePtr,
    block: crate::types::GuardedBlock,
    p: crate::types::UserPtr,
) {
    if !MI_GUARDED {
        return;
    }

    let page_raw = page.as_ptr();
    let block_raw = block.block().as_ptr();
    let p_raw = p.as_ptr();
    crate::internal::mi_assert_internal!(unsafe { mi_block_ptr_is_guarded(block_raw, p_raw) });
    crate::internal::mi_assert_internal!(unsafe { mi_page_has_interior_pointers(page_raw) });
    crate::internal::mi_assert_internal!(unsafe {
        p_raw.cast::<u8>().offset_from(block_raw.cast::<u8>())
            >= core::mem::size_of::<Block>() as isize
    });
    crate::internal::mi_assert_internal!(unsafe {
        crate::types::BlockTag::is_guarded_raw(block_raw)
    });

    let bsize = unsafe { mi_page_block_size(page_raw) };
    let psize = _mi_os_page_size_typed().get();
    crate::internal::mi_assert_internal!(bsize > psize);
    crate::internal::mi_assert_internal!(unsafe { !(*page_raw).memid.is_pinned() });

    let gpage = unsafe { block_raw.cast::<u8>().add(bsize - psize).cast::<c_void>() };
    crate::internal::mi_assert_internal!((gpage as usize).is_multiple_of(psize));
    unsafe { crate::allocator::os::_mi_os_unprotect(gpage, psize) };
}

/// # Safety
/// `page`, `block`, and `p` must describe the same live allocation. The page's backing, geometry,
/// guard metadata, `MemId`, and protection state must remain stable through detection and any
/// synchronous unprotection; the allocation must not be concurrently freed, reused, unmapped, or
/// torn down. If guarded mode and the runtime tag both confirm a guarded block, the OS protection
/// dispatch and warning callback/opaque argument must be initialized, valid, and non-unwinding,
/// and must not incompatibly reenter this page/guard/OS-protection transition. When guarded mode
/// is disabled or the typed `was_guarded` flag is false, this function returns `false` without raw
/// page/block access; otherwise it may read the block link to confirm the runtime guard tag.
pub(crate) unsafe fn mi_block_check_unguard(
    page: crate::types::PagePtr,
    block: &crate::types::BlockForFree,
    p: crate::types::UserPtr,
) -> bool {
    let block_ptr = block.block();
    if !MI_GUARDED || !block.is_guarded() {
        return false;
    }

    // SAFETY: the caller's validated page/block/user epoch keeps the raw guard tag readable for
    // this exact runtime classification; the tag check may inspect the block link before failure.
    if !unsafe { mi_block_ptr_is_guarded(block_ptr.as_ptr(), p.as_ptr()) } {
        return false;
    }

    // SAFETY: the tag-confirmed guarded witness and caller contract authorize the synchronous OS
    // unprotection transition; the worker returns true regardless of the primitive's bool result.
    unsafe {
        mi_block_unguard(
            page,
            crate::types::GuardedBlock::after_guarded_detection(block_ptr),
            p,
        );
    }
    true
}

// The fast-malloc assembly reaches this through the generic free shims below.
/// # Safety
/// `page` must identify live registered page metadata and `user` must identify a live user pointer
/// within one block of that page. Page start/block-size/interior/guard metadata and backing must
/// remain readable and stable through the returned lookup's use, without concurrent free, realloc,
/// page-map teardown, or backing release. When block-start validation is enabled by the build, `user`
/// must be the exact block start unless the page permits interior pointers.
pub(crate) unsafe fn mi_validate_block_from_ptr(
    page: crate::types::PagePtr,
    user: crate::types::UserPtr,
) -> crate::types::PointerLookup {
    // SAFETY: the caller couples `user` to this live page and keeps its complete block geometry,
    // backing, and guard/interior metadata stable for the coherent location calculation.
    let location = unsafe { mi_pointer_location(page, user, MI_SECURE, true) };

    crate::types::PointerLookup::valid(user, page, location)
}

/// # Safety
/// The allocator page map must be initialized and remain stable against teardown. In debug or
/// secure configurations, `user` may contain any nonnull address; any returned page registration,
/// backing, and allocation-area metadata must remain live and stable through the returned
/// `PagePtr`'s use. In unchecked configurations, `user` must instead belong to a live allocator
/// allocation whose published page-map entry, page metadata, and backing remain live and stable
/// through the returned `PagePtr`'s use.
unsafe fn mi_lookup_pointer_page(
    user: crate::types::UserPtr,
) -> Option<crate::types::PagePtr> {
    let p = user.as_ptr();
    if MI_DEBUG || cfg!(feature = "secure") {
        // SAFETY: the allocator page map is initialized and stable against teardown. The registered
        // lookup accepts an arbitrary nonnull address and returns a live page registration, if any;
        // that page's backing and area metadata remain readable while containment is checked.
        let page = unsafe { _mi_safe_ptr_page_registered(p) }?;
        let contains = unsafe { page.area().is_some_and(|area| area.contains(user.as_ptr())) };
        contains.then_some(page)
    } else {
        // SAFETY: unchecked configurations require `user` to belong to a live allocator allocation;
        // its page-map entry and page metadata remain published and stable through the returned use.
        crate::types::PagePtr::new(unsafe { _mi_ptr_page(p) })
    }
}

/// # Safety
/// `page` and `user` must identify the same live allocation. The page's backing, start, block size,
/// interior-pointer policy, and guard metadata must remain readable and stable through the call,
/// without concurrent free, realloc, page-map teardown, or backing release. When unalignment is
/// requested or supported, the allocation area must contain `user`, its nonzero block size must
/// partition the page geometry, and the derived block start must be nonnull and no later than
/// `user`. When `assert_block_start` is set, a page without interior pointers must have `user` at
/// its exact block start.
unsafe fn mi_pointer_location(
    page: crate::types::PagePtr,
    user: crate::types::UserPtr,
    force_unalign: bool,
    assert_block_start: bool,
) -> crate::types::PointerLocation {
    // SAFETY: the caller couples the live user allocation to this page and keeps its complete block,
    // interior-pointer, backing, and guard geometry stable for this coherent classification epoch.
    unsafe {
        let page_raw = page.as_ptr();
        let user_raw = user.as_ptr();

        let block = if mi_page_has_interior_pointers(page_raw) || force_unalign {
            mi_page_ptr_unalign_typed(page, user)
        } else {
            let start = mi_page_start(page_raw);
            let block_raw = if start.is_null() {
                user_raw.cast::<Block>()
            } else {
                start.with_addr(user_raw.addr()).cast::<Block>()
            };
            crate::types::BlockPtr::new_unchecked(block_raw)
        };
        if assert_block_start && !mi_page_has_interior_pointers(page_raw) {
            crate::internal::mi_assert!(
                mi_page_ptr_unalign_typed(page, user).as_ptr() == user_raw.cast()
            );
        }

        let offset =
            crate::types::BlockOffset((user_raw as usize) - (block.as_ptr() as usize));
        if MI_GUARDED && mi_block_ptr_is_guarded(block.as_ptr(), user_raw) {
            crate::types::PointerLocation::Guarded {
                block: crate::types::GuardedBlock::after_guarded_detection(block),
                offset,
            }
        } else if offset.0 != 0 {
            crate::types::PointerLocation::Interior { block, offset }
        } else {
            crate::types::PointerLocation::BlockStart(block)
        }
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
pub(crate) unsafe fn mi_free_generic_local(page: *mut Page, p: *mut c_void) {
    crate::internal::mi_assert_internal!(!p.is_null() && !page.is_null());
    // SAFETY: the assembly caller supplies nonnull page/user addresses for the same live allocation;
    // these constructors record identity without dereferencing either pointer.
    let (page, user) = unsafe {
        (
            crate::types::PagePtr::new_unchecked(page),
            crate::types::UserPtr::new_unchecked(p),
        )
    };
    // SAFETY: the caller keeps this allocation's page geometry, backing, and guard metadata live and
    // stable while validation derives the exact block and prepares any guard transition.
    let validated = unsafe { mi_prepare_validated_free(mi_validate_block_from_ptr(page, user)) };
    let Some(validated) = validated else {
        return;
    };

    // Validation completes before local ownership is classified from the assembly-selected entry.
    // SAFETY: this local assembly operand is selected only after the fast caller classifies `page`
    // as current-thread owned; that owner state remains stable through the terminal local mutation.
    let page_wrapper = unsafe { crate::types::LocalPage::new_unchecked(validated.page) };

    // SAFETY: the caller supplies exclusive local page/free-list/full-queue/accounting access; the
    // validated block belongs to this page and callbacks cannot incompatibly reenter or unwind.
    unsafe {
        mi_free_block_local(
            page_wrapper,
            validated.block,
            LocalFreeMode::TrackAndCheckFull,
        )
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
pub(crate) unsafe fn mi_free_generic_mt(page: *mut Page, p: *mut c_void) {
    crate::internal::mi_assert_internal!(!p.is_null() && !page.is_null());
    // SAFETY: the assembly caller supplies nonnull page/user addresses for the same live allocation;
    // these constructors record identity without dereferencing either pointer.
    let (page, user) = unsafe {
        (
            crate::types::PagePtr::new_unchecked(page),
            crate::types::UserPtr::new_unchecked(p),
        )
    };
    // SAFETY: the caller keeps this allocation's page geometry, backing, and guard metadata live and
    // stable while validation derives the exact block and prepares any guard transition.
    let validated = unsafe { mi_prepare_validated_free(mi_validate_block_from_ptr(page, user)) };
    let Some(validated) = validated else {
        return;
    };

    // Validation completes before foreign ownership is classified from the assembly-selected entry.
    // SAFETY: this remote assembly operand is selected only after the fast caller classifies `page`
    // as foreign; that owner state remains protocol-stable through atomic publication.
    let page_wrapper = unsafe { crate::types::ForeignPage::new_unchecked(validated.page) };

    // SAFETY: the validated block belongs to this live foreign page, whose atomic remote-free word
    // is the sole publication path; callbacks cannot incompatibly reenter or unwind.
    unsafe { mi_free_block_mt(page_wrapper, validated.block) };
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
pub(crate) unsafe fn mi_validate_pointer(
    p: *mut c_void,
    msg: &'static str,
) -> crate::types::PointerLookup {
    use crate::types::{PointerLookup, UserPtr};
    if p.is_null() {
        return PointerLookup::Null;
    }
    // SAFETY: the null case returned above; `UserPtr` adds no dereference or
    // allocation-liveness claim beyond recording this nonnull address.
    let user_ptr = unsafe { UserPtr::new_unchecked(p) };

    if (MI_DEBUG || cfg!(feature = "secure"))
        && ((p as usize) & (MI_INTPTR_SIZE - 1)) != 0
        && !option_is_enabled(OptionId::GuardedPrecise)
    {
        _mi_error_message_fmt(
            DiagnosticError::InvalidInput,
            format_args!("{msg}: invalid (unaligned) pointer: {p:p}\n"),
        );
        return PointerLookup::Invalid;
    }

    // SAFETY: the allocator page map is initialized and stable against
    // teardown. In unchecked configurations the caller supplies a live
    // allocator pointer; registered configurations validate arbitrary input.
    let registered_page = unsafe { mi_lookup_pointer_page(user_ptr) };

    let Some(page_ptr) = registered_page else {
        if MI_DEBUG || cfg!(feature = "secure") {
            _mi_error_message_fmt(
                DiagnosticError::InvalidInput,
                format_args!("{msg}: invalid pointer: {p:p}\n"),
            );
        }
        return PointerLookup::Invalid;
    };

    // SAFETY: successful lookup couples `user_ptr` to this live registered
    // page. Its initialized block geometry and guard metadata remain readable
    // and stable while the exact block and interior offset are classified.
    let location = unsafe { mi_pointer_location(page_ptr, user_ptr, false, false) };

    PointerLookup::valid(user_ptr, page_ptr, location)
}

#[inline(always)]
/// # Safety
/// A valid `lookup` must still identify the same live registered allocation, page backing, block,
/// and guard metadata produced by pointer validation. They must remain stable against concurrent
/// free, realloc, page-map teardown, or backing release through the returned witness's use. For a
/// guarded block, its protection geometry and initialized OS protection dispatch must remain valid
/// for synchronous unprotection. Warning callbacks and opaque arguments used by an unprotect
/// failure must remain valid, exclude incompatible reentry, and must not unwind.
unsafe fn mi_prepare_validated_free(
    lookup: crate::types::PointerLookup,
) -> Option<crate::types::ValidatedFree> {
    let validated = lookup.prepare_free()?;
    if validated.block.was_guarded() == crate::types::WasGuarded::Yes {
        // SAFETY: the caller keeps the validated page, block, user pointer, backing, and guard
        // geometry live and stable for this synchronous unprotection transition.
        unsafe { mi_block_check_unguard(validated.page, &validated.block, validated.user) };
    }
    Some(validated)
}

#[inline(always)]
/// # Safety
/// `validated` must identify one live allocator allocation whose page registration, backing, block
/// geometry, owner metadata, keys, free lists, and accounting remain valid through this terminal
/// free. It must not race another free/realloc, page-map teardown, backing release, or non-protocol
/// owner mutation. Local state must be exclusively mutable by the current thread; remote publication
/// may occur only through the allocator atomics. Registered callbacks and opaque arguments
/// must be valid for synchronous invocation, exclude incompatible reentry, and must not unwind.
unsafe fn mi_free_validated(validated: crate::types::ValidatedFree) {
    let _ = validated.user;
    // SAFETY: the primitive returns the executing thread id, and the validated page's owner word
    // remains live and protocol-stable while it is loaded and classified exactly once.
    let route = unsafe {
        let current_tid = pal::thread_id();
        validated.page.snapshot_free_route(current_tid)
    };

    match route {
        crate::types::FreeRouteSnapshot::LocalFast(local_page) => {
            // SAFETY: the route snapshot proves current-thread ownership; the caller supplies
            // exclusive local free-list/accounting mutation and stable allocation metadata.
            unsafe { mi_free_block_local(local_page, validated.block, LocalFreeMode::TrackOnly) };
        }
        // SAFETY: `route` was sampled from `validated.page` in the same stable owner epoch, and the
        // caller supplies the matching local-exclusive or remote-atomic mutation obligations.
        route => unsafe { mi_free_ex_slow(validated, route) },
    }
}

#[inline(always)]
fn mi_free_fast_path_enabled() -> bool {
    !cfg!(debug_assertions)
        && !MI_DEBUG
        && !MI_SECURE
        && !MI_GUARDED
        && !MI_PADDING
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
unsafe fn mi_free_fast_try(p: *mut c_void) -> bool {
    if !mi_free_fast_path_enabled() {
        return false;
    }

    // SAFETY: the caller supplies a live allocator pointer, so the page map publishes its page.
    let Some(page_ptr) = crate::types::PagePtr::new(unsafe { _mi_ptr_page(p) }) else {
        return false;
    };
    // SAFETY: forwarded from this function's contract for the page just looked up.
    unsafe { mi_free_fast_page(p, page_ptr) };
    true
}

#[inline(always)]
/// # Safety
/// Same contract as `mi_free_fast_try` in its enabled configuration, with `page_ptr` the registered
/// page that contains `p`.
unsafe fn mi_free_fast_page(p: *mut c_void, page_ptr: crate::types::PagePtr) {
    // SAFETY: the caller supplies one live block-start allocation and stable page-map/backing/owner
    // epoch. The release configuration excludes guarded, padded, and diagnostic pointer adjustment;
    // local mutation is exclusive and foreign publication uses the page's atomic protocol.
    unsafe {
        let current = pal::thread_id();
        let start = mi_page_start(page_ptr.as_ptr());
        let block_raw = if start.is_null() {
            p.cast::<Block>()
        } else {
            start.with_addr(p.addr()).cast::<Block>()
        };
        let block = crate::types::BlockForFree::from_block_start_unchecked(
            crate::types::BlockPtr::new_unchecked(block_raw),
        );

        match page_ptr.snapshot_free_route(current) {
            crate::types::FreeRouteSnapshot::LocalFast(local_page) => {
                mi_free_block_local(local_page, block, LocalFreeMode::TrackOnly);
            }
            crate::types::FreeRouteSnapshot::ForeignPlain(foreign_page) => {
                mi_free_block_mt(foreign_page, block);
            }
            // As C `mi_free`: flagged pages take the generic paths with the page in hand. This
            // configuration has no guard, padding, or pointer checks to add to that validation.
            crate::types::FreeRouteSnapshot::LocalSlow(_) => {
                mi_free_generic_local(page_ptr.as_ptr(), p);
            }
            crate::types::FreeRouteSnapshot::ForeignSlow(_)
            | crate::types::FreeRouteSnapshot::Abandoned(_)
            | crate::types::FreeRouteSnapshot::AbandonedMapped(_) => {
                mi_free_generic_mt(page_ptr.as_ptr(), p);
            }
        }
    }
}

#[cold]
#[inline(never)]
/// # Safety
/// `parts` must identify one live validated allocation, and `route` must be the still-current owner
/// snapshot taken from that same page. Page registration, backing, geometry, keys, free lists, and
/// accounting must remain valid until the selected terminal mutation. Local routes require exclusive
/// current-thread mutation; foreign and abandoned routes permit only protocol atomic publication.
/// The operation must not race another free/realloc, teardown, backing release, or owner relink.
/// Registered callbacks and opaque arguments must be synchronously valid, exclude incompatible
/// reentry, and must not unwind.
pub(crate) unsafe fn mi_free_ex_slow(
    validated: crate::types::ValidatedFree,
    route: crate::types::FreeRouteSnapshot,
) {
    let block = validated.block;
    // `validated` was produced by `mi_validate_pointer`, which already derived the
    // interior-corrected block and resolved guard state. Route the typed witness
    // directly to the block free functions instead of re-deriving from the raw
    // pointer via `mi_free_generic_local`/`mi_free_generic_mt` (which would also
    // double-call `mi_block_check_unguard` on guarded blocks).
    match route {
        crate::types::FreeRouteSnapshot::LocalFast(local_page) => {
            // SAFETY: this matching route proves current-thread ownership, and the caller supplies
            // exclusive local free-list/accounting mutation for the validated block.
            unsafe { mi_free_block_local(local_page, block, LocalFreeMode::TrackOnly) };
        }
        crate::types::FreeRouteSnapshot::LocalSlow(local_page) => {
            // Local page with flags set (e.g. in the full queue): check for unfull.
            // SAFETY: this matching route proves current-thread ownership, and the caller supplies
            // exclusive local free-list, full-queue, and accounting mutation.
            unsafe { mi_free_block_local(local_page, block, LocalFreeMode::TrackAndCheckFull) };
        }
        crate::types::FreeRouteSnapshot::ForeignPlain(foreign_page)
        | crate::types::FreeRouteSnapshot::ForeignSlow(foreign_page) => {
            // Remote (plain or with flags): push onto the owning thread's free list.
            // The flag distinction collapses here because validation already resolved
            // the block; `mi_free_block_mt` does not branch on page flags.
            // SAFETY: the matching foreign route and caller contract keep the page live while the
            // block is published through its atomic remote-free protocol.
            unsafe { mi_free_block_mt(foreign_page, block) };
        }
        crate::types::FreeRouteSnapshot::Abandoned(abandoned_page) => {
            // SAFETY: the matching abandoned route keeps the page/arena ownership epoch live while
            // the block is published and any protocol reclamation is attempted.
            unsafe { mi_free_block_mt(abandoned_page.remote_free_page(), block) };
        }
        crate::types::FreeRouteSnapshot::AbandonedMapped(abandoned_page) => {
            // SAFETY: the matching mapped-abandoned route keeps page-map/backing ownership live
            // while the block is published and any protocol reclamation is attempted.
            unsafe { mi_free_block_mt(abandoned_page.remote_free_page(), block) };
        }
    }
}

#[inline(never)]
/// # Safety
/// `p` may be null. Otherwise it must identify one live allocator allocation whose page-map entry,
/// backing, geometry, guard metadata, owner word, keys, free lists, and accounting remain valid until
/// terminal release, without concurrent free/realloc, teardown, backing release, or non-protocol
/// owner mutation. Local state must be exclusively mutable by the current thread; remote publication
/// may occur only through allocator atomics. `msg` must be live NUL-terminated diagnostic text when
/// validation can use it. Registered callbacks and opaque arguments must be synchronously valid, exclude incompatible
/// reentry, and must not unwind.
pub(crate) unsafe fn mi_route_free(p: *mut c_void, msg: &'static str) {
    if p.is_null() {
        return;
    }
    // SAFETY: the caller supplies the live allocation/page/owner epoch required by the coherent
    // fast classification-and-free attempt.
    if unsafe { mi_free_fast_try(p) } {
        return;
    }
    // SAFETY: forwarded from this function's contract.
    unsafe { mi_route_free_validated(p, msg) };
}

/// Frees `p` when it lies in a page registered with this allocator and reports whether it did.
///
/// Unregistered pointers are left untouched, so callers that receive pointers from other
/// allocators (the macOS malloc zone) classify and free with one page-map lookup.
///
/// # Safety
/// `p` may be null or arbitrary. A pointer in a registered page must satisfy `mi_route_free`.
#[cfg(mi_osx_interpose)]
pub(crate) unsafe fn mi_free_if_owned(p: *mut c_void) -> bool {
    // SAFETY: the registered lookup accepts arbitrary addresses.
    let Some(page) = (unsafe { _mi_safe_ptr_page_registered(p) }) else {
        return false;
    };
    // SAFETY: a registered page holds only this allocator's blocks, so the caller's contract makes
    // `p` a live allocation of that page.
    unsafe {
        if mi_free_fast_path_enabled() {
            mi_free_fast_page(p, page);
        } else {
            mi_route_free_validated(p, "free");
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
#[cfg(any(mi_osx_interpose, all(test, not(miri))))]
unsafe fn mi_macos_classify_allocation(p: *const c_void) -> Option<usize> {
    // SAFETY: the registered lookup accepts arbitrary addresses, and a registered page's
    // initialized geometry stays readable while the caller keeps it live.
    unsafe {
        let page = _mi_safe_ptr_page_registered(p)?;
        let area = page.area()?;
        if !area.contains(p) {
            return None;
        }
        let block_size = mi_page_block_size(page.as_ptr());
        let capacity_bytes = (page.capacity().get() as usize).saturating_mul(block_size);
        let offset_in_page = p.cast::<u8>().offset_from(area.start().as_ptr()) as usize;
        if offset_in_page >= capacity_bytes {
            return None;
        }
        let user = crate::types::UserPtr::new_unchecked(p.cast_mut());
        let block = mi_page_ptr_unalign_typed(page, user);
        if !mi_page_has_interior_pointers(page.as_ptr()) && block.as_ptr().cast_const() != p.cast()
        {
            return None;
        }
        let is_guarded = mi_block_ptr_is_guarded(block.as_ptr(), user.as_ptr());
        let size = mi_page_usable_size_of_typed(page.as_ptr(), block.as_ptr(), is_guarded);
        let adjust = user
            .as_ptr()
            .cast::<u8>()
            .offset_from(block.as_ptr().cast::<u8>()) as usize;
        if adjust > size.get() {
            return None;
        }
        Some(size.get() - adjust)
    }
}

/// Returns the usable size of the allocation that starts at `p`, or 0 when `p` is not one.
///
/// Pages that hold over-aligned allocations accept any pointer inside a block, as
/// `mi_usable_size` does. Blocks are not checked against the free lists.
///
/// # Safety
/// `p` may be null or arbitrary; registered pages must not be released concurrently.
#[cfg(mi_osx_interpose)]
pub(crate) unsafe fn mi_allocation_size(p: *const c_void) -> usize {
    // SAFETY: forwarded from this function's contract.
    unsafe { mi_macos_classify_allocation(p).unwrap_or(0) }
}

/// Returns true when `p` identifies an owned allocation (including zero-usable-size
/// guarded allocations) within a registered page's committed capacity.
///
/// # Safety
/// `p` may be null or arbitrary; registered pages must not be released concurrently.
#[cfg(mi_osx_interpose)]
pub(crate) unsafe fn mi_allocation_is_owned(p: *const c_void) -> bool {
    // SAFETY: forwarded from this function's contract.
    unsafe { mi_macos_classify_allocation(p).is_some() }
}

/// # Safety
/// Same contract as `mi_route_free` for a nonnull `p`.
unsafe fn mi_route_free_validated(p: *mut c_void, msg: &'static str) {
    // SAFETY: the caller supplies the live pointer, page-map/backing stability, diagnostic text, and
    // callback validity required to classify `p` without racing free/realloc or teardown.
    let lookup = unsafe { mi_validate_pointer(p, msg) };
    // SAFETY: successful validation remains live and stable through guarded unprotection and the
    // returned terminal-free witness; invalid/null lookup variants are not dereferenced.
    let validated = unsafe { mi_prepare_validated_free(lookup) };
    if let Some(validated) = validated {
        // SAFETY: the caller supplies the allocation/owner epoch through the terminal local or
        // remote mutation.
        unsafe { mi_free_validated(validated) };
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
unsafe fn mi_route_usable_size(p: *const c_void, msg: &'static str) -> usize {
    if p.is_null() {
        return 0;
    }
    if !MI_DEBUG && !cfg!(feature = "secure") && !MI_GUARDED {
        // Use `_mi_checked_ptr_page` so uninitialized page maps or dangling
        // ZST pointers return `0` safely rather than dereferencing a null
        // page-map/submap slot.
        let page = unsafe { crate::allocator::page_map::_mi_checked_ptr_page(p) };
        if page.is_null() {
            return 0;
        }
        // SAFETY: lookup couples `p` to this live page; its allocation geometry,
        // padding, guard metadata, and backing remain stable for the size query.
        return unsafe { _mi_usable_size_typed(p, page) }.get();
    }
    // SAFETY: the caller provides the conditional live-allocation and
    // diagnostic-string obligations required by pointer validation; page-map
    // and allocation metadata remain stable throughout this query.
    let lookup = unsafe { mi_validate_pointer(p.cast_mut(), msg) };
    match lookup {
        crate::types::PointerLookup::Valid(valid) => {
            let (_, page, location) = valid.into_parts();
            unsafe { mi_usable_size_from_validated_location(page, location) }.get()
        }
        _ => 0,
    }
}

/// # Safety
/// `p` must be null or a pointer previously returned by this allocator and not yet freed.
#[inline]
pub unsafe fn mi_free(p: *mut c_void) {
    unsafe {
        mi_route_free(p, "mi_free");
    }
}

#[cfg(mi_c_malloc_fast)]
#[cold]
#[inline(never)]
pub(crate) unsafe fn mi_free_try_collect_mt(
    page: *mut Page,
    mt_free: *mut Block,
) {
    unsafe {
        crate::internal::mi_assert_internal!(!page.is_null());
        crate::internal::mi_assert_internal!(!mt_free.is_null());
        collect_after_remote_free(
            crate::types::OwnedAbandonedPage::new_unchecked(
                crate::types::PagePtr::new_unchecked(page),
            ),
            crate::types::PublishedRemoteHead::from_raw_compat(
                crate::types::BlockPtr::new_unchecked(mt_free),
            ),
        )
        .discard();
    }
}

/// # Safety
/// `page` must identify the live page containing the nonnull allocation address `p`. The page's
/// backing, start, block-size, interior-pointer, guard, and usable-size metadata must remain readable
/// and stable through the query, without concurrent free, realloc, page-map teardown, or backing
/// release. The derived block must precede or equal `p` within the same live user allocation.
unsafe fn mi_page_usable_aligned_size_of_typed(
    page: *const Page,
    p: *const c_void,
) -> crate::types::UsableSize {
    // SAFETY: the contract couples this nonnull user address to the live page and keeps its backing,
    // block, guard, and usable-size geometry stable for this direct aligned-size calculation.
    unsafe {
        let page_ptr = crate::types::PagePtr::new_unchecked(page.cast_mut());
        let user = crate::types::UserPtr::new_unchecked(p.cast_mut());
        let block = mi_page_ptr_unalign_typed(page_ptr, user);
        let is_guarded = mi_block_ptr_is_guarded(block.as_ptr(), user.as_ptr());
        let size = mi_page_usable_size_of_typed(page, block.as_ptr(), is_guarded);
        let adjust = user
            .as_ptr()
            .cast::<u8>()
            .offset_from(block.as_ptr().cast::<u8>());
        crate::internal::mi_assert_internal!(adjust >= 0 && adjust as usize <= size.get());
        size.checked_sub(adjust as usize)
            .unwrap_or_else(|_| crate::types::UsableSize::new(0))
    }
}

/// # Safety
/// `page` and `location` must have been derived together under caller-proven stable allocation
/// geometry. The page's backing, usable-size and padding metadata, and the located block and guard
/// classification must remain live, readable, and stable through the query, without concurrent
/// free, realloc, page-map teardown, or backing release. The recorded offset must not exceed the
/// located block's usable size.
#[inline(always)]
pub(crate) unsafe fn mi_usable_size_from_validated_location(
    page: crate::types::PagePtr,
    location: crate::types::PointerLocation,
) -> crate::types::UsableSize {
    unsafe {
        let located = location.located_block();
        let was_guarded = located.was_guarded() == crate::types::WasGuarded::Yes;
        let size =
            mi_page_usable_size_of_typed(page.as_ptr(), located.block().as_ptr(), was_guarded);
        let adjust = located.offset().0;
        if adjust == 0 {
            return size;
        }
        crate::internal::mi_assert_internal!(adjust <= size.get());
        size.checked_sub(adjust)
            .unwrap_or_else(|_| crate::types::UsableSize::new(0))
    }
}

/// # Safety
///
/// `page` may be null, in which case this returns zero without accessing `p`.
/// Otherwise, `page` must be the live page containing the allocation identified
/// by `p`, which must have been returned by this allocator, not yet freed, and
/// remain valid for this operation. Its geometry, padding, and allocation
/// metadata must remain stable for the call, with no concurrent free or
/// reallocation of `p`.
pub(crate) unsafe fn _mi_usable_size_typed(
    p: *const c_void,
    page: *const Page,
) -> crate::types::UsableSize {
    unsafe {
        if page.is_null() {
            return crate::types::UsableSize::new(0);
        }
        if !mi_page_has_interior_pointers(page) {
            mi_page_usable_size_of_typed(page, p.cast(), false)
        } else {
            mi_page_usable_aligned_size_of_typed(page, p)
        }
    }
}

/// Resolve the exact user-visible usable byte capacity of a newly allocated or
/// reallocated pointer, avoiding a redundant page-map lookup when neither
/// padding nor guard pages alter the core block usable size.
///
/// # Safety
/// `p` must be a live non-null pointer just returned by this allocator, and
/// `core_usable` must be the block usable size reported by the core allocator
/// (or `0` if unavailable).
#[inline]
pub(crate) unsafe fn resolve_usable(p: *const c_void, core_usable: usize) -> usize {
    if !crate::types::MI_PADDING && !MI_GUARDED && core_usable != 0 {
        core_usable
    } else {
        unsafe { mi_usable_size(p) }
    }
}

/// # Safety
/// `p` must be null or a pointer previously returned by this allocator.
pub(crate) unsafe fn mi_usable_size(p: *const c_void) -> usize {
    unsafe { mi_route_usable_size(p, "mi_usable_size") }
}

/// # Safety
/// `p` must be null or a pointer previously returned by this allocator and not yet freed.
#[inline]
pub(crate) unsafe fn mi_free_size(p: *mut c_void, size: usize) {
    unsafe {
        let _ = size;
        if MI_DEBUG {
            let available = mi_route_usable_size(p, "mi_free_size");
            crate::internal::mi_assert!(p.is_null() || size <= available || available == 0);
        }
        mi_free(p);
    }
}

/// # Safety
/// `p` must be null or a pointer previously returned by this allocator with the given alignment.
#[inline]
pub(crate) unsafe fn mi_free_size_aligned(p: *mut c_void, size: usize, alignment: usize) {
    unsafe {
        crate::internal::mi_assert!(
            alignment.is_power_of_two()
                && (p.is_null() || (p as usize).is_multiple_of(alignment))
        );
        mi_free_size(p, size);
    }
}

/// # Safety
/// `p` must be null or a pointer previously returned by this allocator with the given alignment.
#[cfg(mi_export_cxx_aliases)]
pub(crate) unsafe fn mi_free_aligned(p: *mut c_void, alignment: usize) {
    unsafe {
        crate::internal::mi_assert!(
            alignment.is_power_of_two()
                && (p.is_null() || (p as usize).is_multiple_of(alignment))
        );
        mi_free(p);
    }
}
