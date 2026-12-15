//! Guarded allocation path with trailing OS guard page placement.

use core::ffi::c_void;
use core::mem::size_of;
use core::ptr;

use crate::allocator::init::_mi_theap_default;
use crate::allocator::options::{_mi_error_message_fmt, OptionId, option_is_enabled};
use crate::allocator::os::_mi_os_page_size_typed;
use crate::allocator::page::{
    _mi_malloc_generic_typed, _mi_theap_or_default_typed, MI_MAX_ALLOC_SIZE, mi_page_block_size,
    mi_page_set_has_interior_pointers,
};
use crate::allocator::page_map::_mi_ptr_page;
use crate::allocator::thread_heap::mi_theap_is_initialized;
use crate::allocator::tracking::{mi_track_align, mi_track_malloc, mi_track_mem_defined};
use crate::internal::{_mi_align_up, _mi_is_aligned, MI_GUARDED};
use crate::types::{
    AllocatedBlock, Block, DiagnosticError, MI_MAX_ALIGN_SIZE, MI_PADDING_SIZE, MI_STAT,
    ThreadHeap, UserPtr,
};

use super::_mi_theap_malloc_zero;
use crate::allocator::free::mi_free;

/// # Safety
/// `block` must identify a live exclusively owned allocated block. When guarded allocation is
/// enabled, it must be the block start in a live initialized page whose block size contains the
/// object size, block header, and trailing OS guard page, with those sizes' additions representable.
/// Its guarded block tag must already be initialized. The page/block backing, page geometry, MemId,
/// and OS page-size configuration must remain stable through the operation; the caller must
/// exclusively own non-atomic page metadata mutation. The derived offset
/// `block_size - os_page_size - obj_size` must exceed one block header and be at most
/// `MI_PAGE_MAX_OVERALLOC_ALIGN`. The prospective guard range must be the aligned, live trailing
/// page within that backing and be suitable for the OS protection primitive when the memory is not
/// pinned. Registered diagnostic callbacks used by protection failure reporting must remain valid
/// for synchronous invocation, must not retain transient formatting state or reenter operations
/// that mutate this block, page, or heap, and must not unwind. This call consumes the guarded-block
/// transition: on an internal size-geometry failure it frees the block exactly once and returns
/// `None`; otherwise the returned user pointer lies within the block and the caller retains
/// allocation ownership.
unsafe fn mi_block_ptr_set_guarded(
    block: crate::types::GuardedBlock,
    obj_size: crate::types::UsableSize,
) -> Option<UserPtr> {
    let block = block.block().as_ptr();
    let obj_size = obj_size.get();
    if !MI_GUARDED {
        let _ = obj_size;
        // SAFETY: the consumed guarded-block witness carries a nonnull block pointer, which is the
        // unchanged user address when guarded allocation support is disabled.
        return Some(unsafe { UserPtr::new_unchecked(block.cast()) });
    }
    // SAFETY: the caller keeps this nonnull block's page metadata live and
    // stable while its page identity is derived.
    let page = unsafe { _mi_ptr_page(block.cast()) };
    // SAFETY: this guarded allocation exclusively owns non-atomic page metadata
    // and publishes the interior-pointer state before geometry validation.
    unsafe {
        mi_page_set_has_interior_pointers(crate::types::PagePtr::new_unchecked(page), true);
    }
    // SAFETY: the caller keeps the page's initialized block-size metadata live
    // and stable through this operation.
    let block_size = unsafe { mi_page_block_size(page) };
    // SAFETY: allocator initialization keeps this nonzero OS-page configuration
    // frozen and readable for the guarded allocation operation.
    let os_page_size = _mi_os_page_size_typed().get();
    crate::internal::mi_assert_internal!(
        block_size >= obj_size + os_page_size + size_of::<Block>()
    );
    if block_size < obj_size + os_page_size + size_of::<Block>() {
        // SAFETY: failed geometry consumes this unpublished guarded block by
        // its sole terminal free, with no later block or page access.
        unsafe { mi_free(block.cast()) };
        return None;
    }

    // SAFETY: validated geometry keeps this guard-page offset inside the live
    // block backing and representable.
    let guard_page = unsafe { block.cast::<u8>().add(block_size - os_page_size) };
    crate::internal::mi_assert_internal!(_mi_is_aligned(block.cast(), os_page_size));
    crate::internal::mi_assert_internal!(_mi_is_aligned(guard_page.cast(), os_page_size));
    // SAFETY: the initialized MemId remains stable. Its pinned read deliberately
    // precedes the repeated alignment read, preserving the original short circuit.
    if !unsafe { (*page).memid.is_pinned() } && _mi_is_aligned(guard_page.cast(), os_page_size) {
        // SAFETY: the validated trailing guard page is live, aligned, and
        // suitable for the synchronous OS protection primitive when unpinned.
        let ok = unsafe { crate::allocator::os::_mi_os_protect(guard_page.cast(), os_page_size) };
        if !ok {
            crate::allocator::options::_mi_warning_message_fmt(format_args!(
                "failed to set a guard page behind an object (object {block:p} of size {block_size})\n"
            ));
        }
    } else {
        crate::allocator::options::_mi_warning_message_fmt(format_args!(
            "unable to set a guard page behind an object due to pinned memory (large OS pages?) (object {block:p} of size {block_size})\n"
        ));
    }

    let mut offset = block_size - os_page_size - obj_size;
    crate::internal::mi_assert_internal!(offset > size_of::<Block>());
    crate::internal::mi_assert_internal!(offset <= crate::types::MI_PAGE_MAX_OVERALLOC_ALIGN);
    if offset > crate::types::MI_PAGE_MAX_OVERALLOC_ALIGN {
        offset = crate::types::MI_PAGE_MAX_OVERALLOC_ALIGN;
    }
    // SAFETY: the validated bounded offset derives a nonnull in-block user
    // address. The equivalent guard-relative address stays in the same backing;
    // tracking finishes before the user pointer is published.
    unsafe {
        let p = block.cast::<u8>().add(offset).cast::<c_void>();
        crate::internal::mi_assert_internal!(p.cast::<u8>() == guard_page.sub(obj_size));
        mi_track_align(block.cast(), p, offset, obj_size);
        mi_track_mem_defined(block.cast(), size_of::<Block>());
        Some(UserPtr::new_unchecked(p))
    }
}

/// # Safety
/// `theap` may be null only where the supported lazy/default heap protocol accepts it; otherwise
/// it must identify a live initialized current-thread heap with exclusive mutation of its local
/// TLD, caches, page queues, free lists, and statistics. Protocol atomic remote-free publication
/// is permitted; heap teardown or non-protocol mutation must not race this operation. Allocator
/// initialization must have frozen the OS page-size configuration and keep option storage live;
/// concurrent protocol option updates are permitted and the sampled guarded-precision value
/// governs this call. The selected heap/statistics association must remain stable. Any allocator
/// or diagnostic callbacks invoked synchronously during allocation or failure reporting, together
/// with their opaque arguments, must remain valid, must not retain transient formatting state or
/// reenter incompatible mutation of the allocation, page, or selected heap, and must not unwind.
///
/// Oversized or failed requests return null without publishing an allocation. On success the
/// returned pointer identifies `size` usable bytes, zeroed exactly when `zero` is true, within a
/// live allocator allocation. Protection is attempted for a suitable unpinned trailing page; an
/// `_mi_os_protect` failure is reported but the allocation remains valid. If guarded user-pointer
/// initialization rejects the backing geometry, that helper frees the unpublished backing exactly
/// once before this call returns null.
pub(crate) unsafe fn _mi_theap_malloc_guarded(
    theap: *mut ThreadHeap,
    size: usize,
    zero: bool,
) -> Option<AllocatedBlock> {
    if !MI_GUARDED {
        // SAFETY: the caller supplies the supported raw current-thread heap lifecycle; the
        // disabled guarded path delegates unchanged size/zero policy.
        return unsafe { _mi_theap_malloc_zero(theap, size, zero) };
    }
    if size >= MI_MAX_ALLOC_SIZE - MI_PADDING_SIZE {
        _mi_error_message_fmt(
            DiagnosticError::Overflow,
            format_args!("(guarded) allocation request is too large ({size} bytes)\n"),
        );
        return None;
    }

    // SAFETY: allocator initialization keeps this nonzero OS-page configuration
    // frozen and readable for guarded allocation.
    let os_page_size = _mi_os_page_size_typed().get();
    let precise = option_is_enabled(OptionId::GuardedPrecise);
    let obj_size = if precise {
        size
    } else {
        _mi_align_up(size, MI_MAX_ALIGN_SIZE)
    };
    let bsize = _mi_align_up(
        _mi_align_up(obj_size, MI_MAX_ALIGN_SIZE) + size_of::<Block>(),
        MI_MAX_ALIGN_SIZE,
    );
    let req_size = _mi_align_up(bsize + os_page_size, os_page_size);
    // SAFETY: the size rejection above bounds every alignment addition, so this
    // padded request contains its header, object, and trailing guard page.
    let layout = unsafe {
        crate::types::LayoutRequest::from_padded_unchecked(
            crate::types::PaddedSize::new_unchecked(req_size),
            crate::types::Zeroed::No,
        )
    };
    // SAFETY: the raw heap satisfies the supported lazy/default or live
    // current-thread protocol while the resolver localizes it.
    let theap_typed = unsafe { _mi_theap_or_default_typed(theap) }?;
    // SAFETY: successful localization proves exclusive local allocation state;
    // allocation failure publishes no guarded block.
    let allocated = unsafe {
        _mi_malloc_generic_typed(
            theap_typed,
            layout,
            crate::types::MallocGenericFlags::new(crate::types::Zeroed::No, None),
        )
    }?;
    let block = allocated.as_c_void().cast::<Block>();
    // SAFETY: the nonnull unpublished generic block is the sole guarded-block
    // transition input; its tag must be initialized before guarded setup.
    let block_ptr = unsafe { crate::types::BlockPtr::new_unchecked(block) };
    // SAFETY: exclusive ownership permits this guarded tag publication.
    unsafe { crate::types::BlockTag::write_guarded_to(block_ptr) };
    // SAFETY: guarded request construction and allocator size-class bounds
    // establish the helper's geometry contract; it consumes and frees once on
    // rejection, or returns the in-block user address on success.
    let user = unsafe {
        mi_block_ptr_set_guarded(
            crate::types::GuardedBlock::after_guarded_detection(block_ptr),
            crate::types::UsableSize::new(obj_size),
        )
    }?;
    let p = user.as_ptr();
    if zero {
        // SAFETY: successful guarded setup yields `obj_size` writable user
        // bytes before publication.
        unsafe { crate::pal::memset_fast(p.cast::<u8>(), 0, obj_size) };
    }
    // SAFETY: tracking observes the live initialized guarded allocation before
    // it is published to the caller.
    unsafe { mi_track_malloc(p, obj_size, zero) };
    // SAFETY: the caller-provided raw heap is either initialized or a supported
    // default/lazy value while the initialized-state probe is evaluated.
    let stats_theap = unsafe {
        if mi_theap_is_initialized(theap) {
            theap
        } else {
            _mi_theap_default()
        }
    };
    // SAFETY: allocator lifecycle keeps the selected default heap live; this
    // current-thread epoch exclusively updates its guarded/requested statistics.
    if unsafe { mi_theap_is_initialized(stats_theap) } {
        unsafe { (*stats_theap).stats.malloc_guarded_count.increase(1) };
        if MI_STAT {
            unsafe {
                // `_mi_page_malloc_zero_typed` only accounts `malloc_requested`
                // for non-huge blocks (`bsize <= MI_LARGE_MAX_OBJ_SIZE`), and
                // records `req_size - MI_PADDING_SIZE`. Mirror that condition
                // so guarded allocations never drift `malloc_requested` negative.
                if allocated.usable <= crate::types::MI_LARGE_MAX_OBJ_SIZE {
                    (*stats_theap)
                        .stats
                        .malloc_requested
                        .adjust_decrease(req_size - MI_PADDING_SIZE);
                }
                (*stats_theap).stats.malloc_requested.increase(size);
            }
        }
    }
    // Guarded blocks defer exact usable capacity to `resolve_usable` / `mi_usable_size`.
    Some(AllocatedBlock::new(
        unsafe { ptr::NonNull::new_unchecked(p.cast::<u8>()) },
        0,
    ))
}
