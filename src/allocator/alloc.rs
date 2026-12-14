//! Core allocation / free paths + libc overrides

use core::ffi::{c_char, c_void};
use core::mem::size_of;
use core::ptr;

#[allow(unused_imports)]
use crate::allocator::free::_mi_usable_size_typed;
use crate::allocator::init::{_mi_theap_empty, _mi_theap_empty_wrong};
use crate::allocator::options::{_mi_error_message_fmt, mi_option_is_enabled, mi_option_t};
use crate::allocator::page::{
    _mi_malloc_generic_typed, _mi_theap_or_default_typed, MI_MAX_ALLOC_SIZE, mi_bin_from_usable,
    mi_good_size_typed,
};
use crate::allocator::tracking::{
    MI_TRACK_ENABLED, mi_track_align, mi_track_malloc, mi_track_mem_defined, mi_track_mem_undefined,
};
use crate::core_types::{BorrowedHeap, Errno, ThreadHeapLocal, ThreadHeapPtr, UserPtr};
use crate::internal::{
    __mi_stat_adjust_decrease, __mi_stat_counter_increase, __mi_stat_increase, _mi_align_up,
    _mi_is_aligned, _mi_memcpy, _mi_memzero_aligned, _mi_os_page_size_typed,
    _mi_ptr_page, _mi_theap_get_free_small_page_typed, _mi_theap_heap, _mi_thread_id, MI_GUARDED,
    MI_LARGE_MAX_OBJ_SIZE, mi_likely, mi_page_block_size, mi_page_heap, mi_page_keys,
    mi_page_set_has_interior_pointers, mi_page_slice_start, mi_page_start,
    mi_page_usable_block_size, mi_theap_is_initialized, mi_theap_malloc_use_guarded, mi_unlikely,
};
use crate::allocator::free::mi_free;
use crate::allocator::init::{_mi_heap_theap, _mi_theap_default, MI_THEAP_INITASNULL};
use crate::types::{
    MI_DEBUG_UNINIT, MI_MAX_ALIGN_SIZE, MI_PADDING, MI_PADDING_CHECK, MI_PADDING_SIZE,
    MI_SMALL_SIZE_MAX, MI_STAT, mi_block_t, mi_heap_t, mi_theap_t,
};

pub(crate) mod cxx_new;
pub(crate) mod public_malloc;
pub(crate) mod string_path;
// Every test here drives a child process through Unix APIs.
#[cfg(all(test, unix))]
mod tests;
pub(crate) mod zeroed;
#[allow(unused_imports)]
pub use cxx_new::{mi_new, mi_new_aligned, mi_new_aligned_nothrow, mi_new_nothrow};
#[allow(unused_imports)]
pub(crate) use cxx_new::{mi_theap_alloc_new, mi_theap_try_new};
#[allow(unused_imports)]
pub use public_malloc::{mi_heap_malloc, mi_malloc, mi_theap_malloc};
#[allow(unused_imports)]
pub use string_path::{mi_heap_realpath, mi_realpath, mi_theap_realpath};
#[allow(unused_imports)]
pub use string_path::{mi_heap_strdup, mi_heap_strndup, mi_strdup, mi_strndup};
#[allow(unused_imports)]
pub use zeroed::{mi_calloc, mi_heap_zalloc, mi_zalloc};

/// # Safety
/// `local_theap` must be the live current-thread heap that owns `available`; its
/// local queues, free list, direct cache, and statistics must be exclusively
/// mutable for this operation, while protocol atomic remote-free publication is
/// allowed. `available` must describe a live initialized page whose free-list
/// head, keys, and `free_is_zero` state are valid. `padded` must be the logical
/// requested size plus exactly `MI_PADDING_SIZE`, and fit that page's block size.
/// The popped block's full usable range and padding tail must be writable within
/// the live page backing. If nonnull, `usable` must be aligned and uniquely
/// writable for one `usize` throughout the call.
pub(crate) unsafe fn _mi_page_malloc_zero_typed(
    local_theap: ThreadHeapLocal,
    available: crate::core_types::AvailablePage,
    padded: crate::core_types::PaddedSize,
    zeroed: crate::core_types::Zeroed,
    usable: *mut usize,
) -> *mut c_void {
    let theap = local_theap.ptr().as_ptr();
    let page_ptr = available.page();
    let page = page_ptr.as_ptr();
    let size = padded.get();
    // SAFETY: `available` witnesses initialized live page metadata, including
    // its block-size field, for the duration of this allocation.
    let block_size = unsafe { page_ptr.block_size_raw() };
    if block_size != 0 {
        crate::internal::mi_assert_internal!(
            // SAFETY: the caller keeps the available page metadata live and
            // readable for this assertion-only block-size check.
            unsafe { crate::internal::mi_page_block_size(page) } >= size
        );
        crate::internal::mi_assert_internal!(_mi_is_aligned(
            // SAFETY: the caller keeps the page metadata and backing live for
            // this assertion-only slice-start projection.
            unsafe { mi_page_slice_start(page) }.cast(),
            crate::allocator::page::MI_OS_PAGE_SIZE
        ));
        crate::internal::mi_assert_internal!(
            // SAFETY: the caller keeps the page metadata and backing live for
            // these assertion-only start and page-map projections.
            unsafe { _mi_ptr_page(mi_page_start(page).cast()) == page }
        );
    }

    // SAFETY: `available` witnesses a nonempty initialized free list whose
    // head remains readable until the single pop below.
    let block = unsafe { page_ptr.free().as_raw() };
    crate::internal::mi_assert_internal!(
        !block.is_null()
            &&
            // SAFETY: the nonnull free-list head belongs to this live page;
            // this assertion-only lookup verifies the caller-provided witness.
            unsafe { _mi_ptr_page(block.cast()) == page }
    );
    // SAFETY: the caller supplies a valid optional output slot and keeps the
    // page metadata readable; this write intentionally precedes the pop.
    unsafe {
        crate::core_types::UsableOut::new(usable).write_if_present(mi_page_usable_block_size(page));
    }

    let (allocated, _) = available.pop_free_block();
    let block = allocated.into_ptr().as_ptr();
    // SAFETY: the pop retained exclusive local-page mutation rights, so the
    // updated free-list head is initialized and readable here.
    let free = unsafe { page_ptr.free().as_raw() };
    crate::internal::mi_assert_internal!(
        free.is_null()
            ||
            // SAFETY: any remaining free-list head belongs to the same live
            // page; this assertion-only lookup verifies that invariant.
            unsafe { _mi_ptr_page(free.cast()) == page }
    );
    crate::internal::mi_assert_internal!(
        block_size < MI_MAX_ALIGN_SIZE || _mi_is_aligned(block.cast(), MI_MAX_ALIGN_SIZE)
    );

    if cfg!(debug_assertions)
        // SAFETY: the page's initialized zero-state metadata remains readable
        // after the local free-list pop.
        && unsafe { (*page).free_is_zero }
        && size > size_of::<mi_block_t>()
    {
        crate::internal::mi_assert_expensive!(
            // SAFETY: the popped block is live and readable for its fitting
            // padded size; this assertion deliberately skips the link word.
            unsafe {
                crate::internal::mi_mem_is_zero(block.add(1).cast(), size - size_of::<mi_block_t>())
            }
        );
    }

    // SAFETY: the page remains live with initialized block-size metadata.
    let usable_size = unsafe { mi_page_usable_block_size(page) };
    let bsize = usable_size.get();
    // SAFETY: the popped block is exclusively owned and writable for its full
    // usable range within the live page backing.
    unsafe { mi_track_mem_undefined(block.cast(), bsize) };

    if MI_STAT > 0 && bsize <= MI_LARGE_MAX_OBJ_SIZE {
        // SAFETY: `local_theap` grants exclusive current-thread access to its
        // live local statistics for this allocation.
        unsafe { __mi_stat_increase(ptr::addr_of_mut!((*theap).stats.malloc_normal), bsize) };
        if MI_STAT > 1 {
            // SAFETY: the same exclusive local-statistics access covers the
            // ordered count update.
            unsafe {
                __mi_stat_counter_increase(ptr::addr_of_mut!((*theap).stats.malloc_normal_count), 1)
            };
            let bin = mi_bin_from_usable(usable_size).as_usize();
            // SAFETY: `bin` is derived from the page's usable block size and
            // indexes the live heap's exclusively mutable statistics array.
            unsafe { __mi_stat_increase(ptr::addr_of_mut!((*theap).stats.malloc_bins[bin]), 1) };
            // SAFETY: the fitting padded size makes the requested-size
            // subtraction valid, and local statistics are exclusively mutable.
            unsafe {
                __mi_stat_increase(
                    ptr::addr_of_mut!((*theap).stats.malloc_requested),
                    size - MI_PADDING_SIZE,
                )
            };
        }
    }

    if zeroed == crate::core_types::Zeroed::No {
        // SAFETY: the popped block pointer is nonnull, aligned, and exclusively
        // writable, so its allocation tag may be initialized.
        unsafe {
            crate::core_types::BlockTag::write_aligned_to(
                crate::core_types::BlockPtr::new_unchecked(block),
            )
        };
        if cfg!(debug_assertions)
            && MI_TRACK_ENABLED == 0
            // SAFETY: the page remains live with initialized huge-page metadata.
            && !unsafe { crate::allocator::page::mi_page_is_huge(page) }
        {
            // SAFETY: the popped non-huge block is exclusively writable for
            // its full usable size, which remains within the live page backing;
            // tracking marked it undefined immediately above.
            unsafe {
                ptr::write_bytes(block.cast::<u8>(), MI_DEBUG_UNINIT, usable_size.get());
            }
        }
    // SAFETY: this deliberately performs the second ordered read of the live
    // page's initialized zero-state metadata after the nonzero policy branch.
    } else if !unsafe { (*page).free_is_zero } {
        // SAFETY: the popped block is aligned and exclusively writable for its
        // full usable size.
        unsafe { _mi_memzero_aligned(block.cast(), bsize) };
    } else {
        // SAFETY: the popped block pointer is nonnull, aligned, and exclusively
        // writable, so its allocation tag may be initialized.
        unsafe {
            crate::core_types::BlockTag::write_aligned_to(
                crate::core_types::BlockPtr::new_unchecked(block),
            )
        };
        // SAFETY: the zero-state metadata proves the exclusively owned usable
        // block range is initialized.
        unsafe { mi_track_mem_defined(block.cast(), bsize) };
    }

    if MI_PADDING != 0 {
        // SAFETY: the popped block is nonnull and aligned, and its usable-size
        // boundary is followed by writable padding metadata.
        let (block_ptr, padding) = unsafe {
            let block_ptr = crate::core_types::BlockPtr::new_unchecked(block);
            let padding = crate::core_types::PaddingPtr::from_block_usable(block_ptr, usable_size);
            (block_ptr, padding)
        };
        let padding_ptr = padding.as_ptr();
        let delta = (padding_ptr as usize).wrapping_sub(block as usize) - (size - MI_PADDING_SIZE);
        if cfg!(debug_assertions) {
            crate::internal::mi_assert_internal!(
                delta <= bsize && bsize >= (size - MI_PADDING_SIZE + delta)
            );
        }
        // SAFETY: the padding pointer addresses live writable metadata at the
        // end of the exclusively owned block.
        unsafe {
            mi_track_mem_defined(padding_ptr.cast(), crate::core_types::PaddingPtr::SIZE);
        }
        // SAFETY: the page remains live and its initialized key array is stable
        // throughout padding-canary construction.
        let keys = crate::core_types::PageKeys::from_raw(unsafe { mi_page_keys(page) });
        // SAFETY: the page/block witnesses refer to the same live allocation,
        // and the derived padding metadata remains exclusively writable.
        unsafe {
            padding.write(crate::core_types::Padding::new(
                crate::core_types::PaddingCanary::from_page_block_keys(
                    crate::core_types::PagePtr::new_unchecked(page),
                    block_ptr,
                    keys,
                ),
                crate::core_types::PaddingDelta::for_usable(delta, usable_size).unwrap_or_else(
                    || {
                        crate::internal::mi_assert_internal!(false);
                        crate::core_types::PaddingDelta::new_unchecked(delta as u32)
                    },
                ),
            ));
        }
        if MI_PADDING_CHECK != 0
            // SAFETY: the page remains live with initialized huge-page metadata.
            && !unsafe { crate::allocator::page::mi_page_is_huge(page) }
        {
            // SAFETY: `delta` was derived from the block and its padding
            // boundary, so the selected trailing bytes remain within the
            // exclusively writable non-huge block.
            unsafe {
                let fill = padding_ptr.cast::<u8>().sub(delta);
                let maxpad = delta.min(MI_MAX_ALIGN_SIZE);
                for i in 0..maxpad {
                    *fill.add(i) = crate::types::MI_DEBUG_PADDING;
                }
            }
        }
    }

    block.cast()
}

/// # Safety
/// `theap` must be a live current-thread heap whose TLD, page queues, and small
/// page metadata remain initialized for this allocation, or the empty or
/// wrong-thread sentinel: their direct pages are all empty and their zero guarded
/// sample rate is never written (debug builds assert this), so they miss into
/// `_mi_malloc_generic`, which initializes the thread or returns null. The caller
/// must hold exclusive current-thread mutation rights over its direct-page cache, local
/// page queues and free lists, guarded-sampling state, and local statistics;
/// protocol atomic remote-free publication is permitted. `size` must not exceed
/// `MI_SMALL_SIZE_MAX`. The page map, backing metadata, guarded configuration,
/// and allocator lifecycle must remain stable. Heap collection, deferred-free,
/// arena allocation/commit/purge/release, guarded protection, tracking, and
/// diagnostic callbacks plus their opaque arguments must remain valid for
/// synchronous invocation, must not incompatibly reenter this heap's local
/// allocation state, and must not unwind. If nonnull, `usable` must be aligned
/// and uniquely writable for one `usize` for the duration of the call and must
/// not overlap allocator metadata.
unsafe fn mi_theap_malloc_small_zero_typed(
    theap: ThreadHeapLocal,
    size: crate::core_types::RequestedSize,
    zeroed: crate::core_types::Zeroed,
    usable: *mut usize,
) -> *mut c_void {
    let local_theap = theap;
    let theap = local_theap.ptr().as_ptr();
    let mut size = size.get();
    crate::internal::mi_assert!(!theap.is_null());
    crate::internal::mi_assert!(size <= MI_SMALL_SIZE_MAX);
    if cfg!(debug_assertions) {
        // SAFETY: the caller keeps the current-thread heap and its TLD live and
        // stable; preserve the original thread-id read followed by the two
        // short-circuit owner-field reads.
        unsafe {
            let tid = _mi_thread_id();
            crate::internal::mi_assert!(
                (*(*theap).tld).thread_id == 0 || (*(*theap).tld).thread_id == tid
            );
        }
    }
    let requested_size = size;
    if mi_unlikely(size == 0) {
        size = crate::core_types::RequestedSize::MIN_ZERO_SIZE;
    }
    let zero = zeroed.as_bool();
    if crate::internal::MI_GUARDED != 0
        // SAFETY: the caller grants exclusive guarded-sampling mutation on the
        // live current-thread heap; the normalized small size is nonzero.
        && mi_unlikely(unsafe {
            mi_theap_malloc_use_guarded(
                local_theap,
                crate::core_types::EffectiveSize::new_unchecked(size),
            )
        })
    {
        // SAFETY: the caller keeps the heap, backing state, OS configuration,
        // and synchronous guarded allocation/protection callbacks valid; this
        // terminal branch preserves the original guarded allocation dispatch.
        return unsafe { _mi_theap_malloc_guarded(theap, size, zero) };
    }

    // Compute the padded size once via the typed `PaddedSize` boundary so both
    // the page lookup and the page-malloc use the same value, instead of
    // open-coding `size + MI_PADDING_SIZE` twice. Uses the branchless unchecked
    // path: `size <= MI_SMALL_SIZE_MAX` (≤ 1024, guarded upstream) and is
    // normalized to non-zero above, so the sum cannot overflow or yield zero.
    // The preceding bound and normalization establish the branchless padded
    // size calculation's representability and nonzero requirements.
    let padded = crate::core_types::RequestedSize::new(size).padded_unchecked();
    // SAFETY: the caller keeps the live current-thread heap's initialized direct
    // cache locally owned; `padded` derives from the bounded normalized request.
    let available = unsafe { _mi_theap_get_free_small_page_typed(local_theap, padded) };
    let p = if let Some(available) = available {
        // SAFETY: `available` came from this heap's direct cache for `padded`;
        // its page/free-list metadata and optional usable output remain valid
        // through this terminal fast allocation.
        unsafe { _mi_page_malloc_zero_typed(local_theap, available, padded, zeroed, usable) }
    } else {
        // SAFETY: `padded` was derived from the normalized logical request and
        // includes exactly the allocator padding size; the flag word carries the
        // zeroing policy and no huge alignment. The caller keeps the heap (or
        // sentinel), its queues, backing state, stats, and synchronous allocator
        // callbacks valid and locally exclusive.
        unsafe {
            crate::allocator::page::_mi_malloc_generic(
                theap,
                padded.get(),
                usize::from(zero),
                usable,
            )
        }
    };
    // SAFETY: either allocation arm returns null or a live allocation covering
    // the original request; the tracking backend remains valid and cannot
    // incompatibly reenter or unwind.
    unsafe { mi_track_malloc(p, requested_size, zero) };

    if cfg!(debug_assertions) && !p.is_null() && zero && requested_size != 0 {
        // SAFETY: the successful zeroing allocation remains live and readable
        // for its original requested size through this assertion-only probe.
        crate::internal::mi_assert_expensive!(unsafe {
            crate::internal::mi_mem_is_zero(p, requested_size)
        });
    }
    p
}

/// # Safety
/// `theap` must identify a live current-thread heap. The caller must have
/// exclusive mutation rights over its local TLD state, direct cache, page queues,
/// free lists, guarded-sampling state, and statistics; protocol atomic remote-free
/// publication is permitted. `layout` and `flags` must agree on zeroing, and any
/// nonzero huge alignment in `flags` must be valid for the request. The page map,
/// backing metadata, guarded configuration, and allocator lifecycle must remain
/// stable. Heap collection, deferred-free, arena allocation/commit/purge/release,
/// guarded protection, tracking, and diagnostic callbacks plus their opaque
/// arguments must remain valid for synchronous invocation, must not incompatibly
/// reenter this heap's local allocation state, and must not unwind. If nonnull,
/// `usable` must be aligned and uniquely writable for one `usize` throughout the
/// call and must not overlap allocator metadata.
unsafe fn mi_theap_malloc_generic(
    theap: ThreadHeapLocal,
    layout: crate::core_types::LayoutRequest,
    flags: crate::core_types::MallocGenericFlags,
    usable: *mut usize,
) -> *mut c_void {
    let raw_theap = theap.ptr().as_ptr();
    let size = layout.requested().get();
    let zero = flags.zeroed() == crate::core_types::Zeroed::Yes;
    // SAFETY: the caller keeps the current-thread heap and its TLD live and
    // stable; preserve the original short-circuit owner-field reads followed
    // by the thread-id query only when both stored-owner comparisons require it.
    unsafe {
        crate::internal::mi_assert!(
            (*(*raw_theap).tld).thread_id == 0 || (*(*raw_theap).tld).thread_id == _mi_thread_id()
        );
    }

    if MI_GUARDED != 0
        && flags.huge_alignment().get() == 0
        // SAFETY: the caller grants exclusive guarded-sampling mutation on the
        // live current-thread heap; `layout` supplies the validated effective size.
        && mi_unlikely(unsafe { mi_theap_malloc_use_guarded(theap, layout.effective()) })
    {
        // SAFETY: the caller keeps the heap, backing state, OS configuration,
        // and synchronous guarded allocation/protection callbacks valid; this
        // terminal branch preserves the original guarded allocation dispatch.
        return unsafe { _mi_theap_malloc_guarded(raw_theap, size, zero) };
    }

    // SAFETY: the caller keeps the current-thread heap's queues, backing state,
    // stats, and synchronous allocator callbacks valid and locally exclusive;
    // `layout` and `flags` satisfy the function contract and `usable` remains
    // valid at its optional write.
    let p = unsafe { _mi_malloc_generic_typed(theap.ptr(), layout, flags, usable) };
    // SAFETY: generic allocation returns null or a live allocation covering the
    // requested size; the tracking backend remains valid and cannot
    // incompatibly reenter or unwind.
    unsafe { mi_track_malloc(p, size, zero) };
    if cfg!(debug_assertions) && !p.is_null() && zero {
        // SAFETY: the successful zeroing allocation remains live and readable
        // for its requested size through this assertion-only probe.
        crate::internal::mi_assert_expensive!(unsafe { crate::internal::mi_mem_is_zero(p, size) });
    }
    p
}

#[inline(always)]
fn no_alignment() -> crate::core_types::MaybeAlignment {
    // SAFETY: zero is the defined sentinel for an ordinary allocation with no
    // requested optional alignment.
    unsafe { crate::core_types::MaybeAlignment::new_unchecked(0) }
}

fn maybe_alignment_or_report(alignment: usize) -> Option<crate::core_types::MaybeAlignment> {
    let Some(alignment) = crate::core_types::MaybeAlignment::new(alignment) else {
        _mi_error_message_fmt(
            Errno::EOVERFLOW,
            format_args!(
                "allocation alignment must be zero or a power-of-two (alignment {alignment})\n"
            ),
        );
        return None;
    };
    Some(alignment)
}

fn alignment_or_report(size: usize, alignment: usize) -> Option<crate::core_types::Alignment> {
    let Some(alignment) = crate::core_types::Alignment::new(alignment) else {
        if crate::internal::MI_DEBUG > 0 {
            _mi_error_message_fmt(
                Errno::EOVERFLOW,
                format_args!(
                    "aligned allocation requires the alignment to be a power-of-two (size {size}, alignment {alignment})\n"
                ),
            );
        }
        return None;
    };
    Some(alignment)
}

fn malloc_layout_or_report(size: usize, zero: bool) -> Option<crate::core_types::LayoutRequest> {
    let layout = match crate::core_types::Zeroed::from_bool(zero) {
        crate::core_types::Zeroed::No => crate::core_types::LayoutRequest::malloc(size),
        crate::core_types::Zeroed::Yes => crate::core_types::LayoutRequest::zalloc(size),
    };
    match layout {
        Ok(layout) => Some(layout),
        Err(_) => {
            _mi_error_message_fmt(
                Errno::EOVERFLOW,
                format_args!("allocation request is too large ({size} bytes)\n"),
            );
            None
        }
    }
}

/// `_mi_theap_malloc_zero` with C's small fast path inline: a small request on a nonnull
/// `theap` pops straight from the direct pages, and an uninitialized sentinel misses into the
/// generic path, which initializes the thread. Everything else takes the out-of-line call.
///
/// # Safety
/// Same contract as `_mi_theap_malloc_zero`.
#[inline(always)]
unsafe fn mi_theap_malloc_zero_fast(
    theap: *mut mi_theap_t,
    size: usize,
    zero: bool,
    usable: *mut usize,
) -> *mut c_void {
    if size <= MI_SMALL_SIZE_MAX
        && let Some(theap_ptr) = ThreadHeapPtr::new(theap)
    {
        // The only uninitialized heaps allowed here are the sentinels, which the small path
        // reads but never writes.
        crate::internal::mi_debug_assert!(
            // SAFETY: the contract keeps a nonnull `theap` readable for the probe.
            unsafe { mi_theap_is_initialized(theap) }
                || ptr::eq(theap, ptr::addr_of_mut!(_mi_theap_empty))
                || ptr::eq(theap, ptr::addr_of_mut!(_mi_theap_empty_wrong))
        );
        // SAFETY: a nonnull `theap` under this contract is a live current-thread heap or a
        // sentinel, which `mi_theap_malloc_small_zero_typed` accepts; the request is bounded.
        return unsafe {
            mi_theap_malloc_small_zero_typed(
                ThreadHeapLocal::new_unchecked(theap_ptr),
                crate::core_types::RequestedSize::new(size),
                crate::core_types::Zeroed::from_bool(zero),
                usable,
            )
        };
    }
    // SAFETY: forwarded from this function's contract.
    unsafe { _mi_theap_malloc_zero(theap, size, zero, usable) }
}

/// Lock-free, non-allocating fast-path allocation strictly from the calling
/// thread/CPU's already-populated local small-page direct cache.
///
/// Never acquires a lock, never invokes platform/OS memory hooks, and never
/// initializes a thread heap. Returns `None` if `layout.size() == 0`, if the
/// thread heap is not yet initialized, if `max(size, align) > MI_SMALL_SIZE_MAX`,
/// if the direct page free list for that size class is empty, or if the head
/// block does not satisfy `layout.align()`.
///
/// # Safety
/// The calling thread/CPU must have exclusive access to its local thread heap
/// (no concurrent re-entry onto the same thread context). Returned pointers
/// must be freed through this allocator.
#[inline]
pub(crate) unsafe fn try_alloc_local_fast(
    layout: core::alloc::Layout,
    zero: bool,
) -> Option<core::ptr::NonNull<u8>> {
    let size = layout.size();
    if size == 0 {
        return None;
    }
    let align = layout.align();
    let effective = size.max(align);
    if effective > MI_SMALL_SIZE_MAX {
        return None;
    }
    // SAFETY: non-initializing TLS peek of the current thread's default heap.
    // Uninitialized/empty/wrong sentinels point every `pages_free_direct` slot
    // at `_mi_page_empty` (`free == null`), so `_mi_theap_get_free_small_page_typed`
    // returns `None` without any atomic Acquire load.
    let theap = unsafe { crate::allocator::init::_mi_theap_default() };
    let theap_ptr = ThreadHeapPtr::new(theap)?;
    let padded_lookup = crate::core_types::RequestedSize::new(effective).padded_unchecked();
    // SAFETY: `theap_ptr` is either an initialized local thread heap or a static
    // empty sentinel whose `pages_free_direct` entries are only read here.
    let local_theap = unsafe { ThreadHeapLocal::new_unchecked(theap_ptr) };
    // SAFETY: direct cache lookup touches only this thread heap's local page
    // pointer and its local `free` head, never taking locks or calling OS hooks.
    let available = unsafe { _mi_theap_get_free_small_page_typed(local_theap, padded_lookup) }?;
    crate::internal::mi_debug_assert!(unsafe { mi_theap_is_initialized(theap) });
    // Verify alignment of the head free block (covers both `align > MI_MAX_ALIGN_SIZE`
    // naturally-aligned classes like `(64, 64)` and padded classes where bin size may
    // exceed a power of two).
    let free = unsafe { available.page().free_raw() };
    if (free as usize) & (align - 1) != 0 {
        return None;
    }
    let padded_req = crate::core_types::RequestedSize::new(size).padded_unchecked();
    // SAFETY: `available` witnesses a non-empty local free list with block size
    // `>= padded_lookup >= padded_req`, and the head block satisfies `align`.
    let p = unsafe {
        _mi_page_malloc_zero_typed(
            local_theap,
            available,
            padded_req,
            crate::core_types::Zeroed::from_bool(zero),
            ptr::null_mut(),
        )
    };
    // SAFETY: `p` is the live allocation just popped from the local free list.
    unsafe { mi_track_malloc(p, size, zero) };
    core::ptr::NonNull::new(p.cast::<u8>())
}

/// # Safety
/// `heap` must identify a live initialized heap owned by the current thread. Its
/// thread-heap association must remain stable without concurrent reassignment or
/// teardown for the returned local witness's use.
unsafe fn mi_heap_borrowed_theap_local(heap: BorrowedHeap) -> Option<ThreadHeapLocal> {
    // SAFETY: the caller keeps the heap and association live and current-thread
    // owned while the raw thread heap is resolved and classified.
    let theap = unsafe { _mi_heap_theap(heap.ptr().as_ptr()) };
    if ptr::eq(theap, ptr::addr_of_mut!(_mi_theap_empty_wrong)) {
        return None;
    }
    let theap = ThreadHeapPtr::new(theap)?;
    // SAFETY: `_mi_heap_theap` resolved this live current-thread association,
    // and the wrong-thread sentinel was rejected before constructing the local
    // witness. The caller keeps the association stable through its use.
    Some(unsafe { ThreadHeapLocal::new_unchecked(theap) })
}

/// # Safety
/// `theap` must be null, one of the allocator's static empty/wrong-thread
/// sentinels, or a live aligned allocator current-thread heap whose `heap`
/// pointer field is initialized and readable. Any nonnull input metadata must
/// remain live and readable through resolution. The process/TLS lifecycle must
/// permit current-thread initialization and default-heap lookup. After
/// successful resolution, the selected heap's local allocation state must be
/// exclusively mutable for this call; protocol atomic remote-free publication
/// is permitted.
/// Any initialization, deferred-free, collection, arena commit/purge, or error
/// callbacks and their opaque arguments reached synchronously must remain valid,
/// must not incompatibly reenter the selected heap's local allocation state,
/// and must not unwind. If nonnull, `usable` must be aligned and uniquely
/// writable for one `usize` throughout the call. `huge_alignment` may be
/// arbitrary and is validated before allocation; when a request is small
/// (`size <= MI_SMALL_SIZE_MAX`), it must be zero.
#[inline(always)]
pub(crate) unsafe extern "C" fn _mi_theap_malloc_zero_ex(
    theap: *mut mi_theap_t,
    size: usize,
    zero: bool,
    huge_alignment: usize,
    usable: *mut usize,
) -> *mut c_void {
    crate::internal::mi_assert!((huge_alignment & 1) == 0);
    let Some(huge_alignment) = maybe_alignment_or_report(huge_alignment) else {
        return ptr::null_mut();
    };
    let Some(layout) = malloc_layout_or_report(size, zero) else {
        return ptr::null_mut();
    };
    if !theap.is_null() || !MI_THEAP_INITASNULL {
        // SAFETY: the raw-boundary contract limits `theap` to resolver-accepted
        // states, keeps any nonnull metadata readable through its probe, and
        // permits current-thread initialization and default-heap lookup.
        let Some(theap) = (unsafe { _mi_theap_or_default_typed(theap) }) else {
            return ptr::null_mut();
        };
        // SAFETY: successful resolution supplies an initialized nonnull
        // current-thread heap. The caller keeps its local state exclusive, all
        // reached callbacks valid and non-unwinding, and `usable` writable
        // through this terminal allocation dispatch.
        unsafe {
            _mi_theap_malloc_zero_ex_typed(
                ThreadHeapLocal::new_unchecked(theap),
                layout,
                huge_alignment,
                usable,
            )
        }
    } else {
        let flags = crate::core_types::MallocGenericFlags::new(
            layout.zeroed(),
            crate::core_types::MaybeHugeAlignment::new(huge_alignment.get()),
        );
        // SAFETY: this branch proves the configured lazy-null resolver state;
        // the caller's process/TLS lifecycle permits current-thread
        // initialization and default-heap lookup.
        let Some(theap) = (unsafe { _mi_theap_or_default_typed(theap) }) else {
            return ptr::null_mut();
        };
        // SAFETY: successful lazy resolution supplies an initialized nonnull
        // current-thread heap. The validated layout and flags preserve the
        // requested zeroing/alignment policy; the caller keeps local state
        // exclusive, callbacks valid and non-unwinding, and `usable` writable.
        unsafe {
            mi_theap_malloc_generic(ThreadHeapLocal::new_unchecked(theap), layout, flags, usable)
        }
    }
}

/// # Safety
/// `theap` must identify a live current-thread heap. The caller must have
/// exclusive mutation rights over its local TLD state, direct cache, page queues,
/// free lists, statistics, and guarded-allocation sampling state; protocol atomic
/// remote-free publication is permitted. Page-map, arena, backing-memory,
/// allocator-configuration, and lifecycle state must remain initialized and
/// stable. Any synchronous collection, deferred-free, arena, guarded-allocation,
/// tracking, or diagnostic callbacks and opaque arguments reached by either
/// dispatch must remain valid, must not incompatibly reenter local heap state,
/// and must not unwind. For a small request `huge_alignment` must be zero; for a
/// generic request, any nonzero value must be a validated alignment for that
/// request. If nonnull, `usable` must be aligned and uniquely writable for one
/// `usize` throughout the call and must not overlap allocator metadata.
unsafe fn _mi_theap_malloc_zero_ex_typed(
    theap: ThreadHeapLocal,
    layout: crate::core_types::LayoutRequest,
    huge_alignment: crate::core_types::MaybeAlignment,
    usable: *mut usize,
) -> *mut c_void {
    let requested = layout.requested();
    let size = requested.get();
    if size <= MI_SMALL_SIZE_MAX {
        crate::internal::mi_assert_internal!(huge_alignment.get() == 0);
        // SAFETY: the function contract supplies the live current-thread heap,
        // exclusive local allocation epoch, and writable optional result slot.
        // The branch uses the caller-required ordinary small-allocation
        // alignment; the assertion is diagnostic only.
        unsafe { mi_theap_malloc_small_zero_typed(theap, requested, layout.zeroed(), usable) }
    } else {
        let flags = crate::core_types::MallocGenericFlags::new(
            layout.zeroed(),
            crate::core_types::MaybeHugeAlignment::new(huge_alignment.get()),
        );
        // SAFETY: the function contract supplies the live current-thread heap,
        // exclusive local allocation epoch, and writable optional result slot.
        // This branch preserves the validated generic alignment policy.
        unsafe { mi_theap_malloc_generic(theap, layout, flags, usable) }
    }
}

/// # Safety
/// `theap` must be null, one of the allocator's static empty/wrong-thread
/// sentinels, or a live aligned allocator current-thread heap whose `heap`
/// pointer field is initialized and readable. Any nonnull input metadata must
/// remain live and readable through resolution. The process/TLS lifecycle must
/// permit current-thread initialization and default-heap lookup. After
/// successful resolution, the selected heap's local TLD, direct cache, page
/// queues, free lists, statistics, and guarded-allocation sampling state must be
/// exclusively mutable for this call; protocol atomic remote-free publication is
/// permitted. Page-map, arena, backing-memory, allocator-configuration, and
/// lifecycle state must remain initialized and stable.
/// Any initialization, deferred-free, collection, arena, guarded-allocation,
/// tracking, or diagnostic callbacks and their opaque arguments reached
/// synchronously must remain valid, must not incompatibly reenter local heap
/// state, and must not unwind. If nonnull, `usable` must be aligned and uniquely
/// writable for one `usize` throughout the call and must not overlap allocator
/// metadata.
#[inline(never)]
pub(crate) unsafe extern "C" fn _mi_theap_malloc_zero(
    theap: *mut mi_theap_t,
    size: usize,
    zero: bool,
    usable: *mut usize,
) -> *mut c_void {
    if theap.is_null() && MI_THEAP_INITASNULL {
        // SAFETY: the raw-boundary contract permits the configured lazy-null
        // resolver state and keeps the optional result slot writable through
        // this terminal unaligned allocation dispatch.
        return unsafe { _mi_theap_malloc_zero_ex(theap, size, zero, 0, usable) };
    }
    let Some(layout) = malloc_layout_or_report(size, zero) else {
        return ptr::null_mut();
    };
    // SAFETY: the raw-boundary contract limits `theap` to resolver-accepted
    // states, keeps any nonnull metadata readable through its probe, and permits
    // current-thread initialization and default-heap lookup.
    let Some(theap) = (unsafe { _mi_theap_or_default_typed(theap) }) else {
        return ptr::null_mut();
    };
    // SAFETY: successful resolution supplies an initialized nonnull
    // current-thread heap. The caller keeps local state exclusive, callbacks
    // valid and non-unwinding, and `usable` writable through this terminal
    // unaligned allocation dispatch.
    unsafe { _mi_theap_malloc_zero_typed(ThreadHeapLocal::new_unchecked(theap), layout, usable) }
}

/// # Safety
/// `theap` must be a live current-thread heap with exclusive mutation rights
/// over its local allocation state; protocol atomic remote-free publication is
/// permitted. If nonnull, `usable` must be aligned and uniquely writable for one
/// `usize` throughout the call.
unsafe fn _mi_theap_malloc_zero_typed(
    theap: ThreadHeapLocal,
    layout: crate::core_types::LayoutRequest,
    usable: *mut usize,
) -> *mut c_void {
    // SAFETY: the caller keeps the local heap epoch exclusive and the optional
    // result slot writable; the zero alignment selects ordinary unaligned
    // small-or-generic allocation for the validated layout.
    unsafe { _mi_theap_malloc_zero_ex_typed(theap, layout, no_alignment(), usable) }
}

/// # Safety
/// `heap` must identify a live initialized heap owned by the current thread and
/// retain a stable association to its local thread heap. The caller must have
/// exclusive mutation rights over local allocation state during the call;
/// protocol atomic remote-free publication is permitted.
unsafe fn mi_heap_malloc_typed(
    heap: BorrowedHeap,
    layout: crate::core_types::LayoutRequest,
) -> *mut c_void {
    // SAFETY: the caller keeps the heap and its current-thread association live
    // and stable while the local thread-heap witness is projected.
    let Some(theap) = (unsafe { mi_heap_borrowed_theap_local(heap) }) else {
        return ptr::null_mut();
    };
    // SAFETY: the caller keeps the localized heap's allocation state exclusive,
    // stable, and callback-safe through this terminal allocation dispatch.
    unsafe { _mi_theap_malloc_zero_typed(theap, layout, ptr::null_mut()) }
}

fn product_size_or_report(
    count: crate::core_types::ItemCount,
    size: crate::core_types::RequestedSize,
) -> Option<crate::core_types::RequestedSize> {
    let count = count.get();
    let size = size.get();
    let total = if count == 1 {
        size
    } else if let Some(total) = count.checked_mul(size) {
        total
    } else {
        _mi_error_message_fmt(
            Errno::EOVERFLOW,
            format_args!("allocation request is too large ({count} * {size} bytes)\n"),
        );
        return None;
    };
    Some(crate::core_types::RequestedSize::new(total))
}

pub(crate) fn calloc_request_or_report(
    count: usize,
    size: usize,
) -> Option<crate::core_types::CallocRequest> {
    let count = crate::core_types::ItemCount::new(count);
    let size = crate::core_types::RequestedSize::new(size);
    let total = product_size_or_report(count, size)?;
    crate::core_types::CallocRequest::from_checked_total(total.get()).ok()
}

pub extern "C" fn mi_malloc_good_size(size: usize) -> usize {
    mi_good_size_typed(crate::core_types::RequestedSize::new(size)).get()
}

/// # Safety
/// `p` must be null or identify an allocation previously returned by this
/// allocator, not yet freed, and valid for this operation. Its page and
/// allocation metadata must remain stable for this call, with no concurrent
/// free or reallocation of `p`.
#[allow(dead_code)]
pub unsafe extern "C" fn mi_expand(p: *mut c_void, newsize: usize) -> *mut c_void {
    if MI_PADDING != 0 {
        let _ = p;
        let _ = newsize;
        return ptr::null_mut();
    }
    if p.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: the caller supplies a live compatible allocator allocation;
    // its stable metadata permits deriving the owning page from `p`.
    let page = unsafe { _mi_ptr_page(p) };
    if page.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: `page` was derived from this live allocation, and the caller
    // keeps their matching allocation metadata stable for the operation.
    let size = unsafe { _mi_usable_size_typed(p, page) };
    if newsize > size.get() {
        return ptr::null_mut();
    }
    p
}

/// # Safety
/// `p` must identify a live nonnull allocation returned by this allocator. Its
/// page-map registration, page and block metadata, and backing must remain
/// readable and stable, with no concurrent free, realloc, or teardown, for as
/// long as the returned witness is used. `msg` must point to a live
/// NUL-terminated UTF-8 diagnostic string for this call. Diagnostic callbacks and
/// their opaque arguments must remain valid, not unwind, and not incompatibly
/// reenter allocation state. The returned copyable witness does not extend any
/// of these lifetimes.
unsafe fn mi_realloc_old_allocation(
    p: *mut c_void,
    msg: *const c_char,
) -> Option<crate::core_types::OldAllocation> {
    // SAFETY: the caller keeps the nonnull allocation and its metadata stable;
    // `msg` remains a readable NUL-terminated diagnostic string while pointer
    // validation derives the matching page and block location.
    let lookup = unsafe { crate::allocator::free::mi_validate_pointer(p, msg) };
    let crate::core_types::PointerLookup::Valid(valid) = lookup else {
        return None;
    };
    let (user, page, location) = valid.into_parts();
    // SAFETY: `PointerLookup::Valid` proves `user` belongs to `page` and
    // supplies the block location derived by the validation boundary. The
    // caller keeps that geometry live and stable through the returned witness.
    unsafe {
        let usable = crate::allocator::free::mi_usable_size_from_validated_location(page, location);
        Some(crate::core_types::OldAllocation::from_validated_parts(
            user, usable, page,
        ))
    }
}

/// # Safety
/// `theap` may be null only where the supported lazy/default heap protocol accepts it; otherwise
/// it must resolve to a live initialized heap owned by the current thread, with exclusive local
/// allocation mutation and no concurrent teardown or non-protocol mutation. Protocol atomic
/// remote-free publication is permitted. `p` must be null or identify a live allocator allocation
/// whose page and block metadata remain stable, without concurrent free or realloc, until this
/// operation returns or consumes it. The internally constructed request does not extend those
/// lifetimes. Each nonnull `usable_pre` and `usable_post` must be aligned and writable for one
/// `usize` when accessed and must not overlap allocator metadata. They may mutually alias or point
/// within the old user allocation while that storage remains live at the access.
///
/// Invalid layout or request validation returns null without consuming an old allocation. Heap
/// localization or allocation failure also leaves it live. An in-place success returns the
/// still-live old allocation; a moved success frees the old allocation inside realloc and returns
/// the new allocation. Layout failure leaves both outputs untouched. Request-validation failure
/// clears only a nonnull `usable_pre`; after a valid request, heap-localization failure leaves both
/// outputs untouched. All output writes precede a moved-success release of old user storage.
pub(crate) unsafe extern "C" fn _mi_theap_realloc_zero(
    theap: *mut mi_theap_t,
    p: *mut c_void,
    newsize: usize,
    zero: bool,
    usable_pre: *mut usize,
    usable_post: *mut usize,
) -> *mut c_void {
    let Some(layout) = malloc_layout_or_report(newsize, zero) else {
        return ptr::null_mut();
    };
    // SAFETY: the caller keeps the optional old allocation metadata stable through disposition.
    // The optional pre-size output is writable for one usize at this validation access and does
    // not overlap allocator metadata.
    if let Some(req) = unsafe { mi_realloc_request_from_ptr(p, layout, usable_pre) } {
        // SAFETY: the raw heap satisfies the supported lazy/default or live current-thread
        // protocol, with exclusive local mutation. The request's old allocation remains live and
        // stable through dispatch, and both optional outputs are valid at each access before any
        // moved-success free.
        unsafe { mi_theap_realloc_request_raw(theap, req, usable_pre, usable_post) }
    } else {
        ptr::null_mut()
    }
}

/// # Safety
/// `theap` must identify a live current-thread heap whose local allocation state
/// is exclusively mutable for this call; protocol atomic remote-free publication
/// is permitted. If `old` is present, it must identify a live allocator
/// allocation whose page-map registration, page and block metadata, and backing
/// remain initialized and stable with no concurrent free, realloc, or teardown
/// until this call returns or frees it. The Copy witness does not extend those
/// lifetimes. Each nonnull usable-size
/// output must be valid, aligned, and uniquely writable for one `usize` when
/// accessed, and must not overlap allocator metadata. The outputs may alias
/// each other or lie within the live old allocation's user storage because every
/// output write occurs before a moved-success release of that storage. Any
/// synchronous allocation, deferred-free, collection, arena, guarded-allocation,
/// tracking, or diagnostic callbacks and their opaque arguments must remain
/// valid, must not incompatibly reenter local heap state, and must not unwind.
///
/// On allocation failure, an existing old allocation remains live. On in-place
/// success it remains the returned allocation. On moved success this call copies
/// the preserved prefix and frees the old allocation before returning the new one.
#[inline(always)]
unsafe fn mi_theap_realloc_validated_core(
    theap: ThreadHeapLocal,
    old: Option<crate::core_types::OldAllocation>,
    layout: crate::core_types::LayoutRequest,
    usable_pre: *mut usize,
    usable_post: *mut usize,
) -> *mut c_void {
    let p = old
        .map(|old| old.ptr().as_ptr())
        .unwrap_or(core::ptr::null_mut());
    let new_requested = layout.requested();
    let newsize = new_requested.get();

    let (page, size) = if let Some(old) = old {
        let page = old.page().as_ptr();
        let size = old.usable();
        if !usable_pre.is_null() {
            // SAFETY: the caller keeps the old page metadata live and stable,
            // and supplies uniquely writable output storage before any release.
            unsafe { *usable_pre = mi_page_usable_block_size(page).get() };
        }
        (page, size.get())
    } else {
        if !usable_pre.is_null() {
            // SAFETY: the caller supplies uniquely writable output storage;
            // there is no old allocation to inspect on this null-realloc path.
            unsafe { *usable_pre = 0 };
        }
        (ptr::null_mut(), 0usize)
    };

    if mi_unlikely(
        newsize <= size
            && newsize >= (size / 2)
            && newsize > 0
            // SAFETY: numeric checks above short-circuit before the old-page
            // and current-heap metadata reads; the caller keeps both stable.
            && unsafe { mi_page_heap(page) == _mi_theap_heap(theap.ptr().as_ptr()) },
    ) {
        crate::internal::mi_assert_internal!(!p.is_null());
        if !usable_post.is_null() {
            // SAFETY: an in-place result keeps the old page live, and the
            // caller supplies uniquely writable output storage before return.
            unsafe { *usable_post = mi_page_usable_block_size(page).get() };
        }
        return p;
    }

    // SAFETY: the caller keeps the current-thread heap's local allocation state
    // exclusive, `layout` is validated, and `usable_post` is valid when accessed.
    // When `layout.zeroed() == Zeroed::Yes`, `_mi_theap_malloc_zero_typed`
    // already yields a zeroed block (preserving OS demand-zeroing on fresh
    // `free_is_zero` pages and zeroing reused blocks once without a second pass).
    let newp = unsafe { _mi_theap_malloc_zero_typed(theap, layout, usable_post) };
    if mi_likely(!newp.is_null()) {
        let preserve =
            old.map(|old| crate::core_types::PreserveBytes::new(old.usable(), new_requested));
        if layout.zeroed() == crate::core_types::Zeroed::No && newsize == 0 {
            // SAFETY: `newp` is the newly allocated writable block.
            unsafe { *newp.cast::<u8>() = 0 };
        }
        if mi_likely(!p.is_null()) {
            let Some(preserve) = preserve else {
                crate::internal::mi_assert_internal!(false);
                return ptr::null_mut();
            };
            let copysize = preserve.get();
            // SAFETY: the caller keeps the old allocation readable and stable;
            // tracking is restored before the copy, which precedes this sole
            // terminal free with no later old-page access.
            unsafe {
                mi_track_mem_defined(p, copysize);
                _mi_memcpy(newp, p, copysize);
                mi_free(p);
            }
        }
    }
    newp
}

/// # Safety
/// A null `p` returns `Some(None)` without accessing `usable_pre`. Otherwise,
/// `p` must identify a live allocation returned by this allocator. Its page-map
/// registration, page and block metadata, and backing must remain readable and
/// stable, without concurrent free, realloc, or teardown, for as long as the
/// returned `OldAllocation` is used; copying that witness does not extend this
/// lifetime. `None` reports failed pointer validation after writing zero to a
/// nonnull `usable_pre`; `Some(Some(..))` reports a validated allocation without
/// writing it. If nonnull, `usable_pre` must be aligned and uniquely writable
/// for one `usize` when accessed and must not overlap allocator metadata. It
/// may point within the old user allocation if that storage is still live at the
/// access. Diagnostic callbacks and their opaque arguments must remain valid,
/// must not incompatibly reenter allocator state, and must not unwind.
unsafe fn mi_realloc_old_from_ptr(
    p: *mut c_void,
    usable_pre: *mut usize,
) -> Option<Option<crate::core_types::OldAllocation>> {
    let Some(_user) = crate::core_types::UserPtr::new(p) else {
        return Some(None);
    };
    // SAFETY: the caller keeps this nonnull allocator allocation and its
    // metadata stable through use of the returned witness; validation uses the
    // fixed valid UTF-8 diagnostic string.
    let old = unsafe { mi_realloc_old_allocation(p, c"mi_realloc".as_ptr()) };
    let Some(old) = old else {
        if !usable_pre.is_null() {
            // SAFETY: the caller supplies uniquely writable output storage at
            // this validation-failure access, disjoint from allocator metadata.
            unsafe { *usable_pre = 0 };
        }
        return None;
    };
    Some(Some(old))
}

/// # Safety
/// If `p` is nonnull, it must identify a live allocation returned by this allocator. Its page and
/// block metadata must remain stable, without concurrent free or realloc, for as long as the
/// returned request is used; the returned request does not extend this lifetime. If nonnull,
/// `usable_pre` must be aligned and writable for one `usize` when accessed and must not overlap
/// allocator metadata. It may point within the old user allocation if that storage is still live
/// at the access.
pub(crate) unsafe fn mi_realloc_request_from_ptr(
    p: *mut c_void,
    layout: crate::core_types::LayoutRequest,
    usable_pre: *mut usize,
) -> Option<crate::core_types::ReallocRequest> {
    // SAFETY: the caller supplies the allocator allocation lifetime and metadata stability needed
    // by the returned request, and any failure output is valid at its access.
    let old = unsafe { mi_realloc_old_from_ptr(p, usable_pre)? };
    match old {
        Some(old) => Some(crate::core_types::ReallocRequest::from_existing(
            old, layout,
        )),
        None => Some(crate::core_types::ReallocRequest::from_null(layout)),
    }
}

/// # Safety
/// `user` must identify a live allocation returned by this allocator. Its
/// page-map registration, page and block metadata, and backing must remain
/// readable and stable, without concurrent free, realloc, or teardown, for as
/// long as the returned request is used; the request does not extend this
/// lifetime. `None` reports failed pointer validation after writing zero to a
/// nonnull `usable_pre`; success leaves it untouched. If nonnull,
/// `usable_pre` must be aligned and uniquely writable for one `usize` when
/// accessed and must not overlap allocator metadata. It may point within the
/// user allocation if that storage is still live at the access. Diagnostic
/// callbacks and their opaque arguments must remain valid, must not
/// incompatibly reenter allocator state, and must not unwind.
pub(crate) unsafe fn mi_realloc_request_from_user(
    user: crate::core_types::UserPtr,
    layout: crate::core_types::LayoutRequest,
    usable_pre: *mut usize,
) -> Option<crate::core_types::ReallocRequest> {
    let p = user.as_ptr();
    // SAFETY: the caller keeps the typed nonnull user allocation and its
    // metadata live and stable through use of the returned request; validation
    // uses the fixed valid UTF-8 diagnostic string.
    let old = unsafe { mi_realloc_old_allocation(p, c"mi_realloc".as_ptr()) };
    let Some(old) = old else {
        if !usable_pre.is_null() {
            // SAFETY: the caller supplies uniquely writable output storage at
            // this validation-failure access, disjoint from allocator metadata.
            unsafe { *usable_pre = 0 };
        }
        return None;
    };
    Some(crate::core_types::ReallocRequest::from_existing(
        old, layout,
    ))
}

/// # Safety
/// `theap` must remain a live current-thread heap with exclusive mutation of its local allocation
/// state; protocol atomic remote-free publication is permitted. If `req` contains an old
/// allocation, it and its page and block metadata must remain live and stable, without concurrent
/// free or realloc, until this call returns or consumes it; the request does not extend those
/// lifetimes. Allocation failure
/// leaves the old allocation live, in-place success returns it, and moved success returns a new
/// allocation with the preserved prefix and tail state required by the request policy after
/// freeing the old.
unsafe fn mi_theap_realloc_typed(
    theap: ThreadHeapLocal,
    req: crate::core_types::ReallocRequest,
) -> *mut c_void {
    // SAFETY: the caller keeps the current-thread heap locally exclusive and any old allocation
    // metadata stable through the core disposition; the typed request carries its validated layout.
    unsafe {
        mi_theap_realloc_validated_core(
            theap,
            req.old(),
            req.new_layout(),
            ptr::null_mut(),
            ptr::null_mut(),
        )
    }
}

/// # Safety
/// `theap` may be null only where the supported lazy/default heap protocol accepts it; otherwise
/// it must resolve to a live initialized heap owned by the current thread, with exclusive local
/// allocation mutation and no concurrent teardown or non-protocol mutation. Protocol atomic
/// remote-free publication is permitted. `p` must be null or identify a live allocator allocation
/// whose page and block metadata remain stable, without concurrent free or realloc, until this
/// operation returns or consumes it. The temporary `OldAllocation` witness does not extend those
/// lifetimes. `layout.zeroed()` specifies whether newly added bytes must be zeroed.
///
/// Invalid pointer validation returns null without freeing `p`. Heap-localization or core
/// allocation failure after valid pointer classification leaves the old allocation live. A null
/// `p` requests a new allocation. An in-place success returns the still-live old allocation; a
/// moved success copies the preserved prefix, frees the old allocation, and returns the new one.
#[inline(always)]
pub(crate) unsafe fn mi_theap_realloc_layout(
    theap: *mut mi_theap_t,
    p: *mut c_void,
    layout: crate::core_types::LayoutRequest,
) -> *mut c_void {
    // SAFETY: the caller keeps the optional old allocator allocation and its metadata live and
    // stable through disposition; the null usable output requires no writable storage.
    let Some(old) = (unsafe { mi_realloc_old_from_ptr(p, ptr::null_mut()) }) else {
        return ptr::null_mut();
    };
    // SAFETY: the raw heap satisfies the supported lazy/default or live current-thread protocol.
    // Localization failure does not consume the already validated old allocation.
    let Some(theap) = (unsafe { _mi_theap_or_default_typed(theap) }) else {
        return ptr::null_mut();
    };
    // SAFETY: localization establishes a live current-thread heap whose local allocation state is
    // exclusively mutable. The optional old allocation remains live and stable through the core
    // disposition, and `layout.zeroed()` carries the typed zero-new-tail policy exactly.
    unsafe {
        mi_theap_realloc_validated_core(
            ThreadHeapLocal::new_unchecked(theap),
            old,
            layout,
            ptr::null_mut(),
            ptr::null_mut(),
        )
    }
}

/// # Safety
/// `theap` may be null only where the supported lazy/default heap protocol accepts it; otherwise
/// it must resolve to a live initialized current-thread heap with exclusive local allocation
/// mutation and no concurrent teardown or non-protocol mutation. Protocol atomic remote-free
/// publication is permitted. If `req` contains an old allocation, it and its page and block
/// metadata must remain live and stable, without concurrent free or realloc, until this call
/// returns or consumes it; the request does not extend those lifetimes. Each nonnull `usable_pre` and `usable_post` must be aligned and
/// writable for one `usize` when accessed and must not overlap allocator metadata. They may
/// mutually alias or point within live old user storage at the access. Heap-localization failure
/// leaves the old allocation and both outputs untouched. Allocation failure leaves the old
/// allocation live; in-place success returns it; moved success returns a new allocation with the
/// preserved prefix and tail state required by the request policy after freeing the old. All
/// output writes precede a moved-success release of old user storage.
pub(crate) unsafe fn mi_theap_realloc_request_raw(
    theap: *mut mi_theap_t,
    req: crate::core_types::ReallocRequest,
    usable_pre: *mut usize,
    usable_post: *mut usize,
) -> *mut c_void {
    // SAFETY: the raw heap satisfies the supported lazy/default or live current-thread protocol;
    // localization failure does not consume the request's old allocation or touch its outputs.
    let Some(theap) = (unsafe { _mi_theap_or_default_typed(theap) }) else {
        return ptr::null_mut();
    };
    // SAFETY: localization establishes the live current-thread heap witness and exclusive local
    // mutation. The request's old allocation remains stable through disposition, its layout is
    // validated, and both optional outputs are valid at access before any moved free.
    unsafe {
        mi_theap_realloc_validated_core(
            ThreadHeapLocal::new_unchecked(theap),
            req.old(),
            req.new_layout(),
            usable_pre,
            usable_post,
        )
    }
}

/// # Safety
/// `p` must be null or identify a live allocation returned by this allocator.
#[inline]
pub unsafe extern "C" fn mi_realloc(p: *mut c_void, newsize: usize) -> *mut c_void {
    if let Ok(layout) = crate::core_types::LayoutRequest::malloc(newsize) {
        unsafe { mi_theap_realloc_layout(_mi_theap_default(), p, layout) }
    } else {
        core::ptr::null_mut()
    }
}

/// # Safety
/// `p` must be null or identify a live allocation returned by this allocator.
#[inline]
pub unsafe extern "C" fn mi_rezalloc(p: *mut c_void, newsize: usize) -> *mut c_void {
    if let Ok(layout) = crate::core_types::LayoutRequest::zalloc(newsize) {
        unsafe { mi_theap_realloc_layout(_mi_theap_default(), p, layout) }
    } else {
        core::ptr::null_mut()
    }
}

/// # Safety
/// `p` must be null or identify a live allocation returned by this allocator.
#[allow(dead_code)]
pub unsafe extern "C" fn mi_recalloc(p: *mut c_void, count: usize, size: usize) -> *mut c_void {
    let Some(req) = calloc_request_or_report(count, size) else {
        return ptr::null_mut();
    };
    unsafe { mi_theap_realloc_layout(_mi_theap_default(), p, req.layout()) }
}

/// # Safety
/// Null `heap` returns null. If nonnull, `heap` must identify a live initialized
/// heap owned by the current thread. `p` must be null or a live allocation.
#[inline]
pub unsafe extern "C" fn mi_heap_realloc(
    heap: *mut mi_heap_t,
    p: *mut c_void,
    newsize: usize,
) -> *mut c_void {
    let Some(heap) = (unsafe { BorrowedHeap::from_allocation_raw(heap) }) else {
        return core::ptr::null_mut();
    };
    let Ok(layout) = crate::core_types::LayoutRequest::malloc(newsize) else {
        return core::ptr::null_mut();
    };
    let Some(req) = (unsafe { mi_realloc_request_from_ptr(p, layout, ptr::null_mut()) }) else {
        return core::ptr::null_mut();
    };
    let Some(theap) = (unsafe { mi_heap_borrowed_theap_local(heap) }) else {
        return core::ptr::null_mut();
    };
    unsafe { mi_theap_realloc_typed(theap, req) }
}

/// Internal fast-path allocation returning both pointer and block usable size
/// without a secondary page-map lookup.
///
/// # Safety
/// Caller must release any non-null pointer through this allocator.
#[inline]
pub(crate) unsafe fn alloc_with_usable(size: usize, zero: bool, usable: &mut usize) -> *mut c_void {
    unsafe { mi_theap_malloc_zero_fast(_mi_theap_default(), size, zero, usable) }
}

/// Internal isolated-heap fast-path allocation returning both pointer and block
/// usable size without a secondary page-map lookup.
///
/// # Safety
/// `heap` must be a live initialized heap owned by the calling thread.
#[inline]
pub(crate) unsafe fn heap_alloc_with_usable(
    heap: *mut mi_heap_t,
    size: usize,
    zero: bool,
    usable: &mut usize,
) -> *mut c_void {
    let Some(heap) = (unsafe { BorrowedHeap::from_allocation_raw(heap) }) else {
        return ptr::null_mut();
    };
    let Some(theap) = (unsafe { mi_heap_borrowed_theap_local(heap) }) else {
        return ptr::null_mut();
    };
    unsafe { mi_theap_malloc_zero_fast(theap.ptr().as_ptr(), size, zero, usable) }
}

/// Internal default-heap reallocation returning pre/post usable block sizes.
///
/// # Safety
/// `p` must be null or a live allocation returned by this allocator.
#[inline]
pub(crate) unsafe fn realloc_with_usable(
    p: *mut c_void,
    newsize: usize,
    zero: bool,
    usable_pre: &mut usize,
    usable_post: &mut usize,
) -> *mut c_void {
    let layout = if zero {
        crate::core_types::LayoutRequest::zalloc(newsize)
    } else {
        crate::core_types::LayoutRequest::malloc(newsize)
    };
    let Ok(layout) = layout else {
        return ptr::null_mut();
    };
    let Some(req) = (unsafe { mi_realloc_request_from_ptr(p, layout, usable_pre) }) else {
        return ptr::null_mut();
    };
    unsafe { mi_theap_realloc_request_raw(_mi_theap_default(), req, usable_pre, usable_post) }
}

/// Internal isolated-heap reallocation returning pre/post usable block sizes.
///
/// # Safety
/// `heap` must be a live heap owned by the calling thread, and `p` must be null
/// or a live allocation belonging to `heap`.
#[inline]
pub(crate) unsafe fn heap_realloc_with_usable(
    heap: *mut mi_heap_t,
    p: *mut c_void,
    newsize: usize,
    zero: bool,
    usable_pre: &mut usize,
    usable_post: &mut usize,
) -> *mut c_void {
    let Some(heap) = (unsafe { BorrowedHeap::from_allocation_raw(heap) }) else {
        return ptr::null_mut();
    };
    let layout = if zero {
        crate::core_types::LayoutRequest::zalloc(newsize)
    } else {
        crate::core_types::LayoutRequest::malloc(newsize)
    };
    let Ok(layout) = layout else {
        return ptr::null_mut();
    };
    let Some(req) = (unsafe { mi_realloc_request_from_ptr(p, layout, usable_pre) }) else {
        return ptr::null_mut();
    };
    let Some(theap) = (unsafe { mi_heap_borrowed_theap_local(heap) }) else {
        return ptr::null_mut();
    };
    unsafe {
        mi_theap_realloc_validated_core(theap, req.old(), req.new_layout(), usable_pre, usable_post)
    }
}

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
    block: crate::core_types::GuardedBlock,
    obj_size: crate::core_types::UsableSize,
) -> Option<UserPtr> {
    let block = block.block().as_ptr();
    let obj_size = obj_size.get();
    if MI_GUARDED == 0 {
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
        mi_page_set_has_interior_pointers(crate::core_types::PagePtr::new_unchecked(page), true);
    }
    // SAFETY: the caller keeps the page's initialized block-size metadata live
    // and stable through this operation.
    let block_size = unsafe { mi_page_block_size(page) };
    // SAFETY: allocator initialization keeps this nonzero OS-page configuration
    // frozen and readable for the guarded allocation operation.
    let os_page_size = unsafe { _mi_os_page_size_typed().get() };
    crate::internal::mi_assert_internal!(
        block_size >= obj_size + os_page_size + size_of::<mi_block_t>()
    );
    if block_size < obj_size + os_page_size + size_of::<mi_block_t>() {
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
    if !unsafe { (*page).memid.is_pinned } && _mi_is_aligned(guard_page.cast(), os_page_size) {
        // SAFETY: the validated trailing guard page is live, aligned, and
        // suitable for the synchronous OS protection primitive when unpinned.
        let ok = unsafe { crate::os::_mi_os_protect(guard_page.cast(), os_page_size) };
        if mi_unlikely(!ok) {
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
    crate::internal::mi_assert_internal!(offset > size_of::<mi_block_t>());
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
        mi_track_mem_defined(block.cast(), size_of::<mi_block_t>());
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
pub(crate) unsafe extern "C" fn _mi_theap_malloc_guarded(
    theap: *mut mi_theap_t,
    size: usize,
    zero: bool,
) -> *mut c_void {
    if MI_GUARDED == 0 {
        // SAFETY: the caller supplies the supported raw current-thread heap lifecycle; the
        // disabled guarded path delegates unchanged size/zero policy with no usable output.
        return unsafe { _mi_theap_malloc_zero(theap, size, zero, ptr::null_mut()) };
    }
    if mi_unlikely(size >= MI_MAX_ALLOC_SIZE - MI_PADDING_SIZE) {
        _mi_error_message_fmt(
            Errno::EOVERFLOW,
            format_args!("(guarded) allocation request is too large ({size} bytes)\n"),
        );
        return ptr::null_mut();
    }

    // SAFETY: allocator initialization keeps this nonzero OS-page configuration
    // frozen and readable for guarded allocation.
    let os_page_size = unsafe { _mi_os_page_size_typed().get() };
    let precise = mi_option_is_enabled(mi_option_t::mi_option_guarded_precise);
    let obj_size = if precise {
        size
    } else {
        _mi_align_up(size, MI_MAX_ALIGN_SIZE)
    };
    let bsize = _mi_align_up(
        _mi_align_up(obj_size, MI_MAX_ALIGN_SIZE) + size_of::<mi_block_t>(),
        MI_MAX_ALIGN_SIZE,
    );
    let req_size = _mi_align_up(bsize + os_page_size, os_page_size);
    // SAFETY: the size rejection above bounds every alignment addition, so this
    // padded request contains its header, object, and trailing guard page.
    let layout = unsafe {
        crate::core_types::LayoutRequest::from_padded_unchecked(
            crate::core_types::PaddedSize::new_unchecked(req_size),
            crate::core_types::Zeroed::No,
        )
    };
    // SAFETY: the raw heap satisfies the supported lazy/default or live
    // current-thread protocol while the resolver localizes it.
    let Some(theap_typed) = (unsafe { _mi_theap_or_default_typed(theap) }) else {
        return ptr::null_mut();
    };
    // SAFETY: successful localization proves exclusive local allocation state;
    // allocation failure publishes no guarded block.
    let block = unsafe {
        _mi_malloc_generic_typed(
            theap_typed,
            layout,
            crate::core_types::MallocGenericFlags::new(
                crate::core_types::Zeroed::No,
                crate::core_types::MaybeHugeAlignment::none(),
            ),
            ptr::null_mut(),
        )
    }
    .cast::<mi_block_t>();
    if block.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: the nonnull unpublished generic block is the sole guarded-block
    // transition input; its tag must be initialized before guarded setup.
    let block_ptr = unsafe { crate::core_types::BlockPtr::new_unchecked(block) };
    // SAFETY: exclusive ownership permits this guarded tag publication.
    unsafe { crate::core_types::BlockTag::write_guarded_to(block_ptr) };
    // SAFETY: guarded request construction and allocator size-class bounds
    // establish the helper's geometry contract; it consumes and frees once on
    // rejection, or returns the in-block user address on success.
    let Some(user) = (unsafe {
        mi_block_ptr_set_guarded(
            crate::core_types::GuardedBlock::after_guarded_detection(block_ptr),
            crate::core_types::UsableSize::new(obj_size),
        )
    }) else {
        return ptr::null_mut();
    };
    let p = user.as_ptr();
    if zero {
        // SAFETY: successful guarded setup yields `obj_size` writable user
        // bytes before publication.
        unsafe { _mi_memzero_aligned(p, obj_size) };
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
        // SAFETY: the repeated initialized-state check proves the selected
        // statistics field is live for this exclusive guarded-count increment.
        unsafe {
            __mi_stat_counter_increase(
                ptr::addr_of_mut!((*stats_theap).stats.malloc_guarded_count),
                1,
            );
        }
        if MI_STAT > 1 {
            // SAFETY: the same exclusive statistics epoch updates requested
            // bytes in the original decrease-then-increase order.
            unsafe {
                __mi_stat_adjust_decrease(
                    ptr::addr_of_mut!((*stats_theap).stats.malloc_requested),
                    req_size,
                );
                __mi_stat_increase(
                    ptr::addr_of_mut!((*stats_theap).stats.malloc_requested),
                    size,
                );
            }
        }
    }
    p
}
