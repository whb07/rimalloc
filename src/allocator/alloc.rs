//! Core allocation / free paths + libc overrides

use core::ffi::c_void;
use core::ptr;

use crate::allocator::init::{
    _mi_heap_theap, _mi_theap_default, _mi_thread_id, MI_THEAP_INITASNULL, THEAP_EMPTY,
};
use crate::allocator::options::_mi_error_message_fmt;
use crate::allocator::page::{
    _mi_malloc_generic_typed, _mi_theap_or_default_typed, mi_bin_from_usable,
    mi_page_slice_start, mi_page_start, mi_page_usable_block_size,
};
use crate::allocator::page_map::_mi_ptr_page;
use crate::allocator::thread_heap::{
    _mi_theap_get_free_small_page_typed, mi_theap_is_initialized, mi_theap_malloc_use_guarded,
};
use crate::allocator::tracking::{
    MI_TRACK_ENABLED, mi_track_malloc, mi_track_mem_defined, mi_track_mem_undefined,
};
use crate::internal::{_mi_is_aligned, MI_GUARDED};
use crate::types::freelist_wrappers::mi_page_keys;
use crate::types::{
    AllocatedBlock, DiagnosticError, HeapMeta, HeapPtr, MI_DEBUG_UNINIT, MI_LARGE_MAX_OBJ_SIZE,
    MI_MAX_ALIGN_SIZE, MI_PADDING, MI_PADDING_CHECK, MI_PADDING_SIZE, MI_SMALL_SIZE_MAX, MI_STAT,
    ThreadHeap, ThreadHeapLocal, ThreadHeapPtr,
};

mod guarded;
mod realloc;
// Every test here drives a child process through Unix APIs.
#[cfg(all(test, unix))]
mod tests;

pub(crate) use guarded::_mi_theap_malloc_guarded;
#[cfg(mi_export_msvc_aliases)]
pub(crate) use realloc::{mi_expand, mi_recalloc};
#[cfg(any(feature = "bench", mi_export_msvc_aliases, mi_osx_interpose))]
pub use realloc::mi_realloc;
pub(crate) use realloc::{
    ReallocTarget, heap_realloc_with_usable, mi_realloc_old_from_ptr, mi_realloc_zero_rest,
    mi_rezalloc, realloc_with_usable, theap_realloc_layout,
};

/// How an allocation entry point returns its block: with its usable size
/// (`Option<AllocatedBlock>`), or as a bare pointer (`*mut c_void`).
///
/// The inlined fast path is generic over this so a bare-pointer entry point
/// (`malloc`, the C API, `GlobalAlloc::alloc`) misses into bare-pointer slow
/// paths. Those return in one register, so the fast path tail-calls them and
/// needs no stack frame; converting a two-register block after the call would.
pub(crate) trait AllocResult: Sized {
    /// Converts the result of a path that produces the block itself.
    fn from_block(block: Option<AllocatedBlock>) -> Self;

    /// The allocated pointer, or null.
    fn as_c_void(&self) -> *mut c_void;

    /// [`crate::allocator::page::_mi_malloc_generic`] returning `Self`.
    ///
    /// # Safety
    /// Same contract as `_mi_malloc_generic`.
    unsafe fn malloc_generic(theap: *mut ThreadHeap, padded: usize, zero_huge_alignment: usize)
    -> Self;

    /// [`_mi_theap_malloc_zero`] returning `Self`.
    ///
    /// # Safety
    /// Same contract as `_mi_theap_malloc_zero`.
    unsafe fn theap_malloc_zero(theap: *mut ThreadHeap, size: usize, zero: bool) -> Self;
}

impl AllocResult for Option<AllocatedBlock> {
    #[inline(always)]
    fn from_block(block: Option<AllocatedBlock>) -> Self {
        block
    }

    #[inline(always)]
    fn as_c_void(&self) -> *mut c_void {
        self.map_or(ptr::null_mut(), AllocatedBlock::as_c_void)
    }

    #[inline(always)]
    unsafe fn malloc_generic(
        theap: *mut ThreadHeap,
        padded: usize,
        zero_huge_alignment: usize,
    ) -> Self {
        // SAFETY: forwarded from the caller.
        unsafe { crate::allocator::page::_mi_malloc_generic(theap, padded, zero_huge_alignment) }
    }

    #[inline(always)]
    unsafe fn theap_malloc_zero(theap: *mut ThreadHeap, size: usize, zero: bool) -> Self {
        // SAFETY: forwarded from the caller.
        unsafe { _mi_theap_malloc_zero(theap, size, zero) }
    }
}

impl AllocResult for *mut c_void {
    #[inline(always)]
    fn from_block(block: Option<AllocatedBlock>) -> Self {
        block.map_or(ptr::null_mut(), AllocatedBlock::as_c_void)
    }

    #[inline(always)]
    fn as_c_void(&self) -> *mut c_void {
        *self
    }

    #[inline(always)]
    unsafe fn malloc_generic(
        theap: *mut ThreadHeap,
        padded: usize,
        zero_huge_alignment: usize,
    ) -> Self {
        // SAFETY: forwarded from the caller.
        unsafe {
            crate::allocator::page::_mi_malloc_generic_ptr(theap, padded, zero_huge_alignment)
        }
    }

    #[inline(always)]
    unsafe fn theap_malloc_zero(theap: *mut ThreadHeap, size: usize, zero: bool) -> Self {
        // SAFETY: forwarded from the caller.
        unsafe { _mi_theap_malloc_zero_ptr(theap, size, zero) }
    }
}

/// # Safety
/// `local_theap` must be the live current-thread heap that owns `available`; its
/// local queues, free list, direct cache, and statistics must be exclusively
/// mutable for this operation, while protocol atomic remote-free publication is
/// allowed. `available` must describe a live initialized page whose free-list
/// head, keys, and `free_is_zero` state are valid. `padded` must be the logical
/// requested size plus exactly `MI_PADDING_SIZE`, and fit that page's block size.
/// The popped block's full usable range and padding tail must be writable within
/// the live page backing.
pub(crate) unsafe fn _mi_page_malloc_zero_typed(
    local_theap: ThreadHeapLocal,
    available: crate::types::AvailablePage,
    padded: crate::types::PaddedSize,
    zeroed: crate::types::Zeroed,
) -> AllocatedBlock {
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
            unsafe { crate::allocator::page::mi_page_block_size(page) } >= size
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

    // SAFETY: the page remains live with initialized block-size metadata.
    let usable_size = unsafe { mi_page_usable_block_size(page) };
    let bsize = usable_size.get();
    // SAFETY: the popped block is exclusively owned and writable for its full
    // usable range within the live page backing.
    unsafe { mi_track_mem_undefined(block.cast(), bsize) };

    if MI_STAT && bsize <= MI_LARGE_MAX_OBJ_SIZE {
        // SAFETY: `local_theap` grants exclusive current-thread access to its
        // live local statistics for this allocation.
        unsafe { (*theap).stats.malloc_normal.increase(bsize) };
        unsafe { (*theap).stats.malloc_normal_count.increase(1) };
        let bin = mi_bin_from_usable(usable_size).as_usize();
        unsafe { (*theap).stats.malloc_bins[bin].increase(1) };
        unsafe { (*theap).stats.malloc_requested.increase(size - MI_PADDING_SIZE) };
    }

    if zeroed == crate::types::Zeroed::No {
        // SAFETY: the popped block pointer is nonnull, aligned, and exclusively
        // writable, so its allocation tag may be initialized.
        unsafe {
            crate::types::BlockTag::write_aligned_to(
                crate::types::BlockPtr::new_unchecked(block),
            )
        };
        // SAFETY: the page remains live with initialized huge-page metadata.
        if unsafe { mi_block_debug_fills(page) } {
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
        unsafe { crate::pal::memset_fast(block.cast::<u8>(), 0, bsize) };
    } else {
        // SAFETY: the popped block pointer is nonnull, aligned, and exclusively
        // writable, so its allocation tag may be initialized.
        unsafe {
            crate::types::BlockTag::write_aligned_to(
                crate::types::BlockPtr::new_unchecked(block),
            )
        };
        // SAFETY: the zero-state metadata proves the exclusively owned usable
        // block range is initialized.
        unsafe { mi_track_mem_defined(block.cast(), bsize) };
    }

    if MI_PADDING {
        // SAFETY: the popped block is nonnull and aligned, and its usable-size
        // boundary is followed by writable padding metadata.
        let (block_ptr, padding) = unsafe {
            let block_ptr = crate::types::BlockPtr::new_unchecked(block);
            let padding = crate::types::PaddingPtr::from_block_usable(block_ptr, usable_size);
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
            mi_track_mem_defined(padding_ptr.cast(), crate::types::PaddingPtr::SIZE);
        }
        // SAFETY: the page remains live and its initialized key array is stable
        // throughout padding-canary construction.
        let keys = crate::types::PageKeys::from_raw(unsafe { mi_page_keys(page) });
        // SAFETY: the page/block witnesses refer to the same live allocation,
        // and the derived padding metadata remains exclusively writable.
        unsafe {
            padding.write(crate::types::Padding::new(
                crate::types::PaddingCanary::from_page_block_keys(
                    crate::types::PagePtr::new_unchecked(page),
                    block_ptr,
                    keys,
                ),
                crate::types::PaddingDelta::for_usable(delta, usable_size).unwrap_or_else(
                    || {
                        crate::internal::mi_assert_internal!(false);
                        crate::types::PaddingDelta::new_unchecked(delta as u32)
                    },
                ),
            ));
        }
        if MI_PADDING_CHECK
            // SAFETY: the page remains live with initialized huge-page metadata.
            && !unsafe { crate::allocator::page::mi_page_is_huge(page) }
        {
            // SAFETY: `delta` was derived from the block and its padding
            // boundary, so the selected trailing bytes remain within the
            // exclusively writable non-huge block.
            unsafe {
                let fill = padding_ptr.cast::<u8>().sub(delta);
                fill.write_bytes(crate::types::MI_DEBUG_PADDING, delta.min(MI_MAX_ALIGN_SIZE));
            }
        }
    }

    // SAFETY: `allocated` came from a non-null popped free-list block.
    AllocatedBlock::new(unsafe { ptr::NonNull::new_unchecked(block.cast::<u8>()) }, bsize)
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
/// allocation state, and must not unwind.
unsafe fn mi_theap_malloc_small_zero_typed<R: AllocResult>(
    theap: ThreadHeapLocal,
    size: crate::types::RequestedSize,
    zeroed: crate::types::Zeroed,
) -> R {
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
                (*ThreadHeap::tld_local(theap)).thread_id == 0
                    || (*ThreadHeap::tld_local(theap)).thread_id == tid
            );
        }
    }
    let requested_size = size;
    if size == 0 {
        size = crate::types::RequestedSize::MIN_ZERO_SIZE;
    }
    let zero = zeroed.as_bool();
    if crate::internal::MI_GUARDED
        // SAFETY: the caller grants exclusive guarded-sampling mutation on the
        // live current-thread heap; the normalized small size is nonzero.
        && unsafe {
            mi_theap_malloc_use_guarded(
                local_theap,
                crate::types::EffectiveSize::new_unchecked(size),
            )
        }
    {
        // SAFETY: the caller keeps the heap, backing state, OS configuration,
        // and synchronous guarded allocation/protection callbacks valid; this
        // terminal branch preserves the original guarded allocation dispatch.
        return R::from_block(unsafe { _mi_theap_malloc_guarded(theap, size, zero) });
    }

    // Compute the padded size once via the typed `PaddedSize` boundary so both
    // the page lookup and the page-malloc use the same value, instead of
    // open-coding `size + MI_PADDING_SIZE` twice. Uses the branchless unchecked
    // path: `size <= MI_SMALL_SIZE_MAX` (≤ 1024, guarded upstream) and is
    // normalized to non-zero above, so the sum cannot overflow or yield zero.
    // The preceding bound and normalization establish the branchless padded
    // size calculation's representability and nonzero requirements.
    // SAFETY: `size <= MI_SMALL_SIZE_MAX` and `size > 0`, so `size + MI_PADDING_SIZE`
    // is strictly positive and cannot overflow.
    let padded = unsafe { crate::types::RequestedSize::new(size).padded_unchecked() };
    // SAFETY: the caller keeps the live current-thread heap's initialized direct
    // cache locally owned; `padded` derives from the bounded normalized request.
    let available = unsafe { _mi_theap_get_free_small_page_typed(local_theap, padded) };
    let block = if let Some(available) = available {
        // SAFETY: `available` came from this heap's direct cache for `padded`;
        // its page/free-list metadata remains valid through this terminal fast allocation.
        R::from_block(Some(unsafe {
            _mi_page_malloc_zero_typed(local_theap, available, padded, zeroed)
        }))
    } else {
        // SAFETY: `padded` was derived from the normalized logical request and
        // includes exactly the allocator padding size; the flag word carries the
        // zeroing policy and no huge alignment. The caller keeps the heap (or
        // sentinel), its queues, backing state, stats, and synchronous allocator
        // callbacks valid and locally exclusive.
        unsafe { R::malloc_generic(theap, padded.get(), usize::from(zero)) }
    };
    // SAFETY: either allocation arm returns null or a live allocation covering
    // the original request; the tracking backend remains valid and cannot
    // incompatibly reenter or unwind.
    unsafe { mi_track_malloc(block.as_c_void(), requested_size, zero) };
    block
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
/// reenter this heap's local allocation state, and must not unwind.
unsafe fn mi_theap_malloc_generic(
    theap: ThreadHeapLocal,
    layout: crate::types::LayoutRequest,
    flags: crate::types::MallocGenericFlags,
) -> Option<AllocatedBlock> {
    let raw_theap = theap.ptr().as_ptr();
    let size = layout.requested().get();
    let zero = flags.zeroed() == crate::types::Zeroed::Yes;
    // SAFETY: the caller keeps the current-thread heap and its TLD live and
    // stable; preserve the original short-circuit owner-field reads followed
    // by the thread-id query only when both stored-owner comparisons require it.
    unsafe {
        crate::internal::mi_assert!(
            (*ThreadHeap::tld_local(raw_theap)).thread_id == 0
                || (*ThreadHeap::tld_local(raw_theap)).thread_id == _mi_thread_id()
        );
    }

    if MI_GUARDED
        && !flags.has_huge_alignment()
        // SAFETY: the caller grants exclusive guarded-sampling mutation on the
        // live current-thread heap; `layout` supplies the validated effective size.
        && unsafe { mi_theap_malloc_use_guarded(theap, layout.effective()) }
    {
        // SAFETY: the caller keeps the heap, backing state, OS configuration,
        // and synchronous guarded allocation/protection callbacks valid; this
        // terminal branch preserves the original guarded allocation dispatch.
        return unsafe { _mi_theap_malloc_guarded(raw_theap, size, zero) };
    }

    // SAFETY: the caller keeps the current-thread heap's queues, backing state,
    // stats, and synchronous allocator callbacks valid and locally exclusive;
    // `layout` and `flags` satisfy the function contract.
    let block = unsafe { _mi_malloc_generic_typed(theap.ptr(), layout, flags) };
    // SAFETY: generic allocation returns None or a live allocation covering the
    // requested size; the tracking backend remains valid and cannot
    // incompatibly reenter or unwind.
    unsafe {
        mi_track_malloc(
            block.map_or(ptr::null_mut(), AllocatedBlock::as_c_void),
            size,
            zero,
        )
    };
    block
}

fn optional_alignment_or_report(
    alignment: usize,
) -> Result<Option<crate::types::Alignment>, crate::types::AllocFailure> {
    if alignment == 0 {
        return Ok(None);
    }
    if let Some(align) = crate::types::Alignment::new(alignment) {
        return Ok(Some(align));
    }
    _mi_error_message_fmt(
        DiagnosticError::Overflow,
        format_args!(
            "allocation alignment must be zero or a power-of-two (alignment {alignment})\n"
        ),
    );
    Err(crate::types::AllocFailure::InvalidAlignment)
}

/// Whether a block of `page` that is handed out without zeroing is filled with
/// `MI_DEBUG_UNINIT`.
///
/// # Safety
/// `page` must be live initialized page metadata.
#[inline(always)]
pub(super) unsafe fn mi_block_debug_fills(page: *const crate::types::Page) -> bool {
    cfg!(debug_assertions)
        && !MI_TRACK_ENABLED
        && !unsafe { crate::allocator::page::mi_page_is_huge(page) }
}

/// The layout request for `size` bytes, or `None` after reporting a size that cannot be allocated.
pub(crate) fn malloc_layout_or_report(
    size: usize,
    zero: bool,
) -> Option<crate::types::LayoutRequest> {
    let layout = match crate::types::Zeroed::from_bool(zero) {
        crate::types::Zeroed::No => crate::types::LayoutRequest::malloc(size),
        crate::types::Zeroed::Yes => crate::types::LayoutRequest::zalloc(size),
    };
    match layout {
        Ok(layout) => Some(layout),
        Err(_) => {
            _mi_error_message_fmt(
                DiagnosticError::Overflow,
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
unsafe fn mi_theap_malloc_zero_fast<R: AllocResult>(
    theap: *mut ThreadHeap,
    size: usize,
    zero: bool,
) -> R {
    if size <= MI_SMALL_SIZE_MAX
        && let Some(theap_ptr) = ThreadHeapPtr::new(theap)
    {
        // The only uninitialized heaps allowed here are the sentinels, which the small path
        // reads but never writes.
        crate::internal::mi_debug_assert!(
            // SAFETY: the contract keeps a nonnull `theap` readable for the probe.
            unsafe { mi_theap_is_initialized(theap) } || ptr::eq(theap, THEAP_EMPTY.as_ptr())
        );
        // SAFETY: a nonnull `theap` under this contract is a live current-thread heap or a
        // sentinel, which `mi_theap_malloc_small_zero_typed` accepts; the request is bounded.
        return unsafe {
            mi_theap_malloc_small_zero_typed(
                ThreadHeapLocal::new_unchecked(theap_ptr),
                crate::types::RequestedSize::new(size),
                crate::types::Zeroed::from_bool(zero),
            )
        };
    }
    // SAFETY: forwarded from this function's contract.
    unsafe { R::theap_malloc_zero(theap, size, zero) }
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
    // SAFETY: `0 < effective <= MI_SMALL_SIZE_MAX`, so adding padding is non-zero and cannot overflow.
    let padded_lookup =
        unsafe { crate::types::RequestedSize::new(effective).padded_unchecked() };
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
    // SAFETY: `0 < size <= effective <= MI_SMALL_SIZE_MAX`, so adding padding is non-zero and cannot overflow.
    let padded_req = unsafe { crate::types::RequestedSize::new(size).padded_unchecked() };
    // SAFETY: `available` witnesses a non-empty local free list with block size
    // `>= padded_lookup >= padded_req`, and the head block satisfies `align`.
    let block = unsafe {
        _mi_page_malloc_zero_typed(
            local_theap,
            available,
            padded_req,
            crate::types::Zeroed::from_bool(zero),
        )
    };
    // SAFETY: `block` is the live allocation just popped from the local free list.
    unsafe { mi_track_malloc(block.as_c_void(), size, zero) };
    Some(block.ptr)
}

/// # Safety
/// `heap` must identify a live initialized heap owned by the current thread. Its
/// thread-heap association must remain stable without concurrent reassignment or
/// teardown for the returned local witness's use.
pub(super) unsafe fn mi_heap_borrowed_theap_local(heap: HeapPtr) -> Option<ThreadHeapLocal> {
    // SAFETY: the caller keeps the heap and association live and current-thread
    // owned while the thread heap is resolved.
    let theap = unsafe { _mi_heap_theap(heap.as_ptr()) }?;
    // SAFETY: `_mi_heap_theap` resolved this live current-thread association.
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
pub(crate) unsafe fn _mi_theap_malloc_zero_ex(
    theap: *mut ThreadHeap,
    size: usize,
    zero: bool,
    huge_alignment: usize,
) -> Option<AllocatedBlock> {
    crate::internal::mi_assert!((huge_alignment & 1) == 0);
    let huge_alignment = optional_alignment_or_report(huge_alignment).ok()?;
    let layout = malloc_layout_or_report(size, zero)?;
    let lazy_null = MI_THEAP_INITASNULL && theap.is_null();
    // SAFETY: the raw-boundary contract limits `theap` to resolver-accepted
    // states, keeps any nonnull metadata readable through its probe, and
    // permits current-thread initialization and default-heap lookup.
    let theap = unsafe { _mi_theap_or_default_typed(theap) }?;
    let local = unsafe { ThreadHeapLocal::new_unchecked(theap) };
    if lazy_null {
        let flags = crate::types::MallocGenericFlags::new(layout.zeroed(), huge_alignment);
        unsafe { mi_theap_malloc_generic(local, layout, flags) }
    } else {
        unsafe { _mi_theap_malloc_zero_ex_typed(local, layout, huge_alignment) }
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
/// and must not unwind. For a small request `huge_alignment` must be `None`; for a
/// generic request, any `Some` value must be a validated alignment for that
/// request.
pub(super) unsafe fn _mi_theap_malloc_zero_ex_typed(
    theap: ThreadHeapLocal,
    layout: crate::types::LayoutRequest,
    huge_alignment: Option<crate::types::Alignment>,
) -> Option<AllocatedBlock> {
    let requested = layout.requested();
    let size = requested.get();
    if size <= MI_SMALL_SIZE_MAX {
        crate::internal::mi_assert_internal!(huge_alignment.is_none());
        // SAFETY: the function contract supplies the live current-thread heap and
        // exclusive local allocation epoch.
        unsafe { mi_theap_malloc_small_zero_typed(theap, requested, layout.zeroed()) }
    } else {
        let flags = crate::types::MallocGenericFlags::new(layout.zeroed(), huge_alignment);
        // SAFETY: the function contract supplies the live current-thread heap and
        // exclusive local allocation epoch.
        unsafe { mi_theap_malloc_generic(theap, layout, flags) }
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
/// state, and must not unwind.
#[inline(never)]
pub(crate) unsafe fn _mi_theap_malloc_zero(
    theap: *mut ThreadHeap,
    size: usize,
    zero: bool,
) -> Option<AllocatedBlock> {
    unsafe { _mi_theap_malloc_zero_ex(theap, size, zero, 0) }
}

/// [`_mi_theap_malloc_zero`] for entry points that return a bare pointer; see
/// [`AllocResult`].
///
/// # Safety
/// Same contract as `_mi_theap_malloc_zero`.
#[inline(never)]
pub(crate) unsafe fn _mi_theap_malloc_zero_ptr(
    theap: *mut ThreadHeap,
    size: usize,
    zero: bool,
) -> *mut c_void {
    // SAFETY: forwarded from this function's contract.
    unsafe { _mi_theap_malloc_zero_ex(theap, size, zero, 0) }
        .map_or(ptr::null_mut(), AllocatedBlock::as_c_void)
}

#[cfg(any(
    test,
    all(mi_export_libc_aliases, not(mi_c_malloc_fast)),
    mi_export_msvc_aliases
))]
pub(crate) fn calloc_request_or_report(
    count: usize,
    size: usize,
) -> Option<crate::types::CallocRequest> {
    let total = if count == 1 {
        size
    } else if let Some(total) = count.checked_mul(size) {
        total
    } else {
        _mi_error_message_fmt(
            DiagnosticError::Overflow,
            format_args!("allocation request is too large ({count} * {size} bytes)\n"),
        );
        return None;
    };
    match crate::types::CallocRequest::from_checked_total(total) {
        Ok(req) => Some(req),
        Err(_) => {
            _mi_error_message_fmt(
                DiagnosticError::Overflow,
                format_args!("allocation request is too large ({total} bytes)\n"),
            );
            None
        }
    }
}

/// # Safety
/// `theap` must be null, one of the allocator's static empty/wrong-thread
/// sentinels, or a live aligned allocator current-thread heap whose `heap`
/// pointer field is initialized and readable.
#[cfg(any(
    test,
    feature = "bench",
    mi_export_libc_aliases,
    mi_export_cxx_aliases,
    mi_export_msvc_aliases,
    mi_osx_interpose
))]
#[inline]
pub(crate) unsafe fn mi_theap_malloc(theap: *mut ThreadHeap, size: usize) -> *mut c_void {
    unsafe { mi_theap_malloc_zero_fast(theap, size, false) }
}

/// Allocate `size` bytes from the current thread's default heap.
///
/// A nonnull result is allocator-owned and may be released with `mi_free`.
#[cfg(any(
    test,
    feature = "bench",
    mi_export_libc_aliases,
    mi_export_cxx_aliases,
    mi_export_msvc_aliases,
    mi_osx_interpose
))]
#[inline]
pub fn mi_malloc(size: usize) -> *mut c_void {
    unsafe { mi_theap_malloc(_mi_theap_default(), size) }
}

/// Allocate and zero `size` bytes from the current thread's default heap.
///
/// A nonnull result is allocator-owned and may be released with `mi_free`.
#[cfg(any(
    test,
    feature = "bench",
    feature = "bench-diagnostics",
    mi_osx_interpose
))]
#[inline]
pub fn mi_zalloc(size: usize) -> *mut c_void {
    unsafe { mi_theap_malloc_zero_fast(_mi_theap_default(), size, true) }
}

/// # Safety
/// `heap` must identify a live initialized heap owned by the current thread,
/// with a stable thread-heap association and exclusive access to local
/// allocation state.
#[inline]
pub(crate) unsafe fn mi_heap_zalloc(heap: *mut HeapMeta, size: usize) -> *mut c_void {
    unsafe { heap_alloc_with_usable(heap, size, true) }
        .map_or(ptr::null_mut(), AllocatedBlock::as_c_void)
}

/// Allocate and zero the checked product of `count * size` bytes from the
/// current thread's default heap.
///
/// A nonnull result is allocator-owned and may be released with `mi_free`.
#[cfg(any(
    test,
    all(mi_export_libc_aliases, not(mi_c_malloc_fast)),
    mi_export_msvc_aliases
))]
pub(crate) fn mi_calloc(count: usize, size: usize) -> *mut c_void {
    let Some(req) = calloc_request_or_report(count, size) else {
        return ptr::null_mut();
    };
    unsafe { mi_theap_malloc_zero_fast(_mi_theap_default(), req.layout().requested().get(), true) }
}

/// Internal default-heap fast-path allocation. With `R = Option<AllocatedBlock>`
/// it returns the block's usable size too, without a secondary page-map lookup;
/// with `R = *mut c_void` only the pointer (see [`AllocResult`]).
///
/// # Safety
/// Caller must release any returned pointer through this allocator.
#[inline]
pub(crate) unsafe fn alloc_with_usable<R: AllocResult>(size: usize, zero: bool) -> R {
    unsafe { mi_theap_malloc_zero_fast(_mi_theap_default(), size, zero) }
}

/// Internal isolated-heap fast-path allocation returning both pointer and block
/// usable size without a secondary page-map lookup.
///
/// # Safety
/// `heap` must be a live initialized heap owned by the calling thread.
#[inline]
pub(crate) unsafe fn heap_alloc_with_usable(
    heap: *mut HeapMeta,
    size: usize,
    zero: bool,
) -> Option<AllocatedBlock> {
    let heap = HeapPtr::new(heap)?;
    let theap = unsafe { mi_heap_borrowed_theap_local(heap) }?;
    unsafe { mi_theap_malloc_zero_fast(theap.ptr().as_ptr(), size, zero) }
}
