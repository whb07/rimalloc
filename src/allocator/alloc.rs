//! Core allocation / free paths + libc overrides

use core::ffi::c_void;
use core::ptr;

use crate::allocator::init::{THEAP_EMPTY, current_thread_id, default_theap, heap_theap};
use crate::allocator::options::error_message;
use crate::allocator::page::{
    bin_from_usable, malloc_generic_request, page_slice_start, page_start, page_usable_block_size,
    resolve_theap_or_default,
};
use crate::allocator::page_map::lookup_page;
use crate::allocator::thread_heap::{
    should_guard_allocation, theap_available_small_page, theap_is_initialized,
};
use crate::allocator::tracking::{
    TRACK_ENABLED, track_malloc, track_mem_defined, track_mem_undefined,
};
use crate::internal::GUARDED_MODE;
use crate::types::{
    AllocatedBlock, DEBUG_UNINIT_BYTE, DiagnosticError, HeapMeta, HeapPtr, LARGE_MAX_OBJ_SIZE,
    MAX_ALIGN_SIZE, PADDING_CHECK, PADDING_ENABLED, PADDING_SIZE, SMALL_SIZE_MAX, STATS_ENABLED,
    ThreadHeap, ThreadHeapLocal, ThreadHeapPtr, ptr_is_aligned,
};

mod guarded;
mod realloc;
// Every test here drives a child process through Unix APIs.
#[cfg(all(test, unix))]
mod tests;

pub(crate) use guarded::theap_alloc_guarded;
#[cfg(any(
    feature = "bench",
    rimalloc_export_msvc_aliases,
    rimalloc_osx_interpose
))]
pub use realloc::realloc;
pub(crate) use realloc::{
    ReallocTarget, heap_realloc_with_usable, realloc_with_usable, resolve_realloc_target, rezalloc,
    theap_realloc_layout, zero_grown_tail,
};
#[cfg(rimalloc_export_msvc_aliases)]
pub(crate) use realloc::{recalloc, try_expand_in_place};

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

    /// [`crate::allocator::page::malloc_generic`] returning `Self`.
    ///
    /// # Safety
    /// Same contract as `malloc_generic`.
    unsafe fn malloc_generic(
        theap: *mut ThreadHeap,
        padded: usize,
        zero_huge_alignment: usize,
    ) -> Self;

    /// [`theap_alloc`] returning `Self`.
    ///
    /// # Safety
    /// Same contract as `theap_alloc`.
    unsafe fn theap_alloc(theap: *mut ThreadHeap, size: usize, zero: bool) -> Self;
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
        unsafe { crate::allocator::page::malloc_generic(theap, padded, zero_huge_alignment) }
    }

    #[inline(always)]
    unsafe fn theap_alloc(theap: *mut ThreadHeap, size: usize, zero: bool) -> Self {
        // SAFETY: forwarded from the caller.
        unsafe { theap_alloc(theap, size, zero) }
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
        unsafe { crate::allocator::page::malloc_generic_raw(theap, padded, zero_huge_alignment) }
    }

    #[inline(always)]
    unsafe fn theap_alloc(theap: *mut ThreadHeap, size: usize, zero: bool) -> Self {
        // SAFETY: forwarded from the caller.
        unsafe { theap_alloc_raw(theap, size, zero) }
    }
}

/// # Safety
/// `local_theap` must be the live current-thread heap that owns `available`; its
/// local queues, free list, direct cache, and statistics must be exclusively
/// mutable for this operation, while protocol atomic remote-free publication is
/// allowed. `available` must describe a live initialized page whose free-list
/// head, keys, and `free_is_zero` state are valid. `padded` must be the logical
/// requested size plus exactly `PADDING_SIZE`, and fit that page's block size.
/// The popped block's full usable range and padding tail must be writable within
/// the live page backing.
#[inline]
pub(crate) unsafe fn page_alloc(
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
        crate::internal::alloc_debug_assert!(
            // SAFETY: the caller keeps the available page metadata live and
            // readable for this assertion-only block-size check.
            unsafe { crate::allocator::page::page_block_size(page) } >= size
        );
        crate::internal::alloc_debug_assert!(ptr_is_aligned(
            // SAFETY: the caller keeps the page metadata and backing live for
            // this assertion-only slice-start projection.
            unsafe { page_slice_start(page) },
            crate::allocator::page::DEFAULT_OS_PAGE_SIZE
        ));
        crate::internal::alloc_debug_assert!(
            // SAFETY: the caller keeps the page metadata and backing live for
            // these assertion-only start and page-map projections.
            unsafe { lookup_page(page_start(page).cast()) == page }
        );
    }

    // SAFETY: `available` witnesses a nonempty initialized free list whose
    // head remains readable until the single pop below.
    let block = unsafe { page_ptr.free().as_raw() };
    crate::internal::alloc_debug_assert!(
        !block.is_null()
            &&
            // SAFETY: the nonnull free-list head belongs to this live page;
            // this assertion-only lookup verifies the caller-provided witness.
            unsafe { lookup_page(block.cast()) == page }
    );

    let (allocated, _) = available.pop_free_block();
    let block_ptr = allocated.into_ptr();
    let block = block_ptr.as_ptr();
    // SAFETY: the pop retained exclusive local-page mutation rights, so the
    // updated free-list head is initialized and readable here.
    let free = unsafe { page_ptr.free().as_raw() };
    crate::internal::alloc_debug_assert!(
        free.is_null()
            ||
            // SAFETY: any remaining free-list head belongs to the same live
            // page; this assertion-only lookup verifies that invariant.
            unsafe { lookup_page(free.cast()) == page }
    );
    crate::internal::alloc_debug_assert!(
        block_size < MAX_ALIGN_SIZE || ptr_is_aligned(block, MAX_ALIGN_SIZE)
    );

    // SAFETY: the page remains live with initialized block-size metadata.
    let usable_size = unsafe { page_usable_block_size(page) };
    let bsize = usable_size.get();
    let req_size = size - PADDING_SIZE;
    let track_size = if PADDING_ENABLED { req_size } else { bsize };
    // SAFETY: the popped block is exclusively owned and writable for its full
    // usable range within the live page backing; under tracking + padding, keep
    // intra-block slack (`req_size..bsize`) poisoned.
    unsafe { track_mem_undefined(block.cast(), track_size) };

    if STATS_ENABLED && bsize <= LARGE_MAX_OBJ_SIZE {
        // SAFETY: `local_theap` grants exclusive current-thread access to its
        // live local statistics for this allocation.
        unsafe { (*theap).stats.malloc_normal.increase(bsize) };
        unsafe { (*theap).stats.malloc_normal_count.increase(1) };
        let bin = bin_from_usable(usable_size).as_usize();
        unsafe { (*theap).stats.malloc_bins[bin].increase(1) };
        unsafe { (*theap).stats.malloc_requested.increase(req_size) };
    }

    if zeroed == crate::types::Zeroed::No {
        // SAFETY: the popped block pointer is nonnull, aligned, and exclusively
        // writable, so its allocation tag may be initialized.
        unsafe { crate::types::BlockTag::write_aligned_to(block_ptr) };
        // SAFETY: the page remains live with initialized huge-page metadata.
        if unsafe { block_needs_debug_fill(page) } {
            // SAFETY: the popped non-huge block is exclusively writable for
            // its full usable size, which remains within the live page backing;
            // tracking marked it undefined immediately above.
            unsafe {
                ptr::write_bytes(block.cast::<u8>(), DEBUG_UNINIT_BYTE, usable_size.get());
            }
        }
    // SAFETY: this deliberately performs the second ordered read of the live
    // page's initialized zero-state metadata after the nonzero policy branch.
    } else if !unsafe { (*page).free_is_zero } {
        // SAFETY: the popped block is aligned and exclusively writable for its
        // full usable size. Under tracking, unpoison the slack only while
        // zeroing and re-poison it immediately after.
        unsafe {
            if TRACK_ENABLED && PADDING_ENABLED && bsize > req_size {
                track_mem_undefined(block.cast::<u8>().add(req_size).cast(), bsize - req_size);
            }
            crate::pal::memset_fast(block.cast::<u8>(), 0, bsize);
            if TRACK_ENABLED && PADDING_ENABLED && bsize > req_size {
                crate::allocator::tracking::track_mem_noaccess(
                    block.cast::<u8>().add(req_size).cast(),
                    bsize - req_size,
                );
            }
        }
    } else {
        // SAFETY: the popped block pointer is nonnull, aligned, and exclusively
        // writable, so its allocation tag may be initialized.
        unsafe { crate::types::BlockTag::write_aligned_to(block_ptr) };
        // SAFETY: the zero-state metadata proves the exclusively owned usable
        // block range is initialized.
        unsafe { track_mem_defined(block.cast(), track_size) };
    }

    if PADDING_ENABLED {
        // SAFETY: the popped block is nonnull and aligned, and its usable-size
        // boundary is followed by writable padding metadata.
        let padding =
            unsafe { crate::types::PaddingPtr::from_block_usable(block_ptr, usable_size) };
        let padding_ptr = padding.as_ptr();
        let delta = padding_ptr.addr().wrapping_sub(block.addr()) - req_size;
        crate::internal::alloc_debug_assert!(delta <= bsize && bsize >= (req_size + delta));
        // SAFETY: the padding pointer addresses live writable metadata at the
        // end of the exclusively owned block.
        unsafe {
            track_mem_defined(padding_ptr.cast(), crate::types::PaddingPtr::SIZE);
        }
        // SAFETY: the page remains live and its initialized key array is stable
        // throughout padding-canary construction.
        let keys = unsafe { crate::types::Page::keys(page) };
        // SAFETY: the page/block witnesses refer to the same live allocation,
        // and the derived padding metadata remains exclusively writable.
        unsafe {
            padding.write(crate::types::Padding::new(
                crate::types::PaddingCanary::from_page_block_keys(page_ptr, block_ptr, keys),
                crate::types::PaddingDelta::for_usable(delta, usable_size).unwrap_or_else(|| {
                    crate::internal::alloc_debug_assert!(false);
                    crate::types::PaddingDelta::new_unchecked(delta as u32)
                }),
            ));
            crate::allocator::tracking::track_mem_noaccess(
                padding_ptr.cast(),
                crate::types::PaddingPtr::SIZE,
            );
        }
        if PADDING_CHECK
            // SAFETY: the page remains live with initialized huge-page metadata.
            && !unsafe { crate::allocator::page::page_is_huge(page) }
        {
            // SAFETY: `delta` was derived from the block and its padding
            // boundary, so the selected trailing bytes remain within the
            // exclusively writable non-huge block.
            unsafe {
                let fill = padding_ptr.cast::<u8>().sub(delta);
                let fill_len = delta.min(MAX_ALIGN_SIZE);
                track_mem_defined(fill.cast(), fill_len);
                fill.write_bytes(crate::types::DEBUG_PADDING_BYTE, fill_len);
                crate::allocator::tracking::track_mem_noaccess(fill.cast(), fill_len);
            }
        }
    }

    // SAFETY: `allocated` came from a non-null popped free-list block.
    AllocatedBlock::new(
        unsafe { ptr::NonNull::new_unchecked(block.cast::<u8>()) },
        bsize,
    )
}

/// # Safety
/// `theap` must be a live current-thread heap whose TLD, page queues, and small
/// page metadata remain initialized for this allocation, or the empty sentinel:
/// its direct pages are all empty and its zero guarded sample rate is never
/// written (debug builds assert this), so it misses into `malloc_generic`,
/// which initializes the thread or returns null. The caller
/// must hold exclusive current-thread mutation rights over its direct-page cache, local
/// page queues and free lists, guarded-sampling state, and local statistics;
/// protocol atomic remote-free publication is permitted. `size` must not exceed
/// `SMALL_SIZE_MAX`. The page map, backing metadata, guarded configuration,
/// and allocator lifecycle must remain stable. Heap collection, deferred-free,
/// arena allocation/commit/purge/release, guarded protection, tracking, and
/// diagnostic callbacks plus their opaque arguments must remain valid for
/// synchronous invocation, must not incompatibly reenter this heap's local
/// allocation state, and must not unwind.
#[inline(always)]
unsafe fn theap_alloc_small<R: AllocResult>(
    theap: ThreadHeapLocal,
    size: crate::types::RequestedSize,
    zeroed: crate::types::Zeroed,
) -> R {
    let local_theap = theap;
    let theap = local_theap.ptr().as_ptr();
    let mut size = size.get();
    crate::internal::alloc_debug_assert!(!theap.is_null());
    crate::internal::alloc_debug_assert!(size <= SMALL_SIZE_MAX);
    if cfg!(debug_assertions) {
        // SAFETY: the caller keeps the current-thread heap and its TLD live and
        // stable; preserve the original thread-id read followed by the two
        // short-circuit owner-field reads.
        unsafe {
            let tid = current_thread_id();
            crate::internal::alloc_debug_assert!(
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
    if crate::internal::GUARDED_MODE
        // SAFETY: the caller grants exclusive guarded-sampling mutation on the
        // live current-thread heap; the normalized small size is nonzero.
        && unsafe {
            should_guard_allocation(
                local_theap,
                crate::types::EffectiveSize::new_unchecked(size),
            )
        }
    {
        // SAFETY: the caller keeps the heap, backing state, OS configuration,
        // and synchronous guarded allocation/protection callbacks valid; this
        // terminal branch preserves the original guarded allocation dispatch.
        return R::from_block(unsafe { theap_alloc_guarded(theap, size, zero) });
    }

    // Compute the padded size once via the typed `PaddedSize` boundary so both
    // the page lookup and the page-malloc use the same value, instead of
    // open-coding `size + PADDING_SIZE` twice. Uses the branchless unchecked
    // path: `size <= SMALL_SIZE_MAX` (≤ 1024, guarded upstream) and is
    // normalized to non-zero above, so the sum cannot overflow or yield zero.
    // The preceding bound and normalization establish the branchless padded
    // size calculation's representability and nonzero requirements.
    // SAFETY: `size <= SMALL_SIZE_MAX` and `size > 0`, so `size + PADDING_SIZE`
    // is strictly positive and cannot overflow.
    let padded = unsafe { crate::types::RequestedSize::new(size).padded_unchecked() };
    // SAFETY: the caller keeps the live current-thread heap's initialized direct
    // cache locally owned; `padded` derives from the bounded normalized request.
    let available = unsafe { theap_available_small_page(local_theap, padded) };
    let block = if let Some(available) = available {
        // SAFETY: `available` came from this heap's direct cache for `padded`;
        // its page/free-list metadata remains valid through this terminal fast allocation.
        R::from_block(Some(unsafe {
            page_alloc(local_theap, available, padded, zeroed)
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
    unsafe { track_malloc(block.as_c_void(), requested_size, zero) };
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
unsafe fn theap_alloc_generic(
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
        crate::internal::alloc_debug_assert!(
            (*ThreadHeap::tld_local(raw_theap)).thread_id == 0
                || (*ThreadHeap::tld_local(raw_theap)).thread_id == current_thread_id()
        );
    }

    if GUARDED_MODE
        && !flags.has_huge_alignment()
        // SAFETY: the caller grants exclusive guarded-sampling mutation on the
        // live current-thread heap; `layout` supplies the validated effective size.
        && unsafe { should_guard_allocation(theap, layout.effective()) }
    {
        // SAFETY: the caller keeps the heap, backing state, OS configuration,
        // and synchronous guarded allocation/protection callbacks valid; this
        // terminal branch preserves the original guarded allocation dispatch.
        return unsafe { theap_alloc_guarded(raw_theap, size, zero) };
    }

    // SAFETY: the caller keeps the current-thread heap's queues, backing state,
    // stats, and synchronous allocator callbacks valid and locally exclusive;
    // `layout` and `flags` satisfy the function contract.
    let block = unsafe { malloc_generic_request(theap.ptr(), layout, flags) };
    // SAFETY: generic allocation returns None or a live allocation covering the
    // requested size; the tracking backend remains valid and cannot
    // incompatibly reenter or unwind.
    unsafe {
        track_malloc(
            block.map_or(ptr::null_mut(), AllocatedBlock::as_c_void),
            size,
            zero,
        )
    };
    block
}

/// Whether a block of `page` that is handed out without zeroing is filled with
/// `DEBUG_UNINIT_BYTE`.
///
/// # Safety
/// `page` must be live initialized page metadata.
#[inline(always)]
pub(super) unsafe fn block_needs_debug_fill(page: *const crate::types::Page) -> bool {
    cfg!(debug_assertions)
        && !TRACK_ENABLED
        && !unsafe { crate::allocator::page::page_is_huge(page) }
}

#[cold]
#[inline(never)]
fn report_alloc_overflow(size: usize) {
    error_message(
        DiagnosticError::Overflow,
        format_args!("allocation request is too large ({size} bytes)\n"),
    );
}

#[cfg(any(
    test,
    all(rimalloc_export_libc_aliases, not(rimalloc_c_malloc_fast)),
    rimalloc_export_msvc_aliases
))]
#[cold]
#[inline(never)]
pub(crate) fn report_calloc_mul_overflow(count: usize, size: usize) {
    error_message(
        DiagnosticError::Overflow,
        format_args!("allocation request is too large ({count} * {size} bytes)\n"),
    );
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
            report_alloc_overflow(size);
            None
        }
    }
}

/// `theap_alloc` with C's small fast path inline: a small request on a nonnull
/// `theap` pops straight from the direct pages, and an uninitialized sentinel misses into the
/// generic path, which initializes the thread. Everything else takes the out-of-line call.
///
/// # Safety
/// Same contract as `theap_alloc`.
#[inline(always)]
unsafe fn theap_alloc_fast<R: AllocResult>(theap: *mut ThreadHeap, size: usize, zero: bool) -> R {
    if size <= SMALL_SIZE_MAX
        && let Some(theap_ptr) = ThreadHeapPtr::new(theap)
    {
        // The only uninitialized heap allowed here is `THEAP_EMPTY`, which the
        // small path reads but never writes.
        crate::internal::alloc_debug_assert!(
            // SAFETY: the contract keeps a nonnull `theap` readable for the probe.
            unsafe { theap_is_initialized(theap) } || ptr::eq(theap, THEAP_EMPTY.as_ptr())
        );
        // SAFETY: a nonnull `theap` under this contract is a live current-thread heap or a
        // sentinel, which `theap_alloc_small` accepts; the request is bounded.
        return unsafe {
            theap_alloc_small(
                ThreadHeapLocal::new_unchecked(theap_ptr),
                crate::types::RequestedSize::new(size),
                crate::types::Zeroed::from_bool(zero),
            )
        };
    }
    // SAFETY: forwarded from this function's contract.
    unsafe { R::theap_alloc(theap, size, zero) }
}

/// Lock-free, non-allocating fast-path allocation strictly from the calling
/// thread/CPU's already-populated local small-page direct cache.
///
/// Never acquires a lock, never invokes platform/OS memory hooks, and never
/// initializes a thread heap. Returns `None` if `layout.size() == 0`, if the
/// thread heap is not yet initialized, if `max(size, align) > SMALL_SIZE_MAX`,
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
    if effective > SMALL_SIZE_MAX {
        return None;
    }
    // SAFETY: non-initializing TLS peek of the current thread's default heap.
    // Uninitialized/empty/wrong sentinels point every `pages_free_direct` slot
    // at `PAGE_EMPTY` (`free == null`), so `theap_available_small_page`
    // returns `None` without any atomic Acquire load.
    let theap = unsafe { crate::allocator::init::default_theap() };
    let theap_ptr = ThreadHeapPtr::new(theap)?;
    // SAFETY: `0 < effective <= SMALL_SIZE_MAX`, so adding padding is non-zero and cannot overflow.
    let padded_lookup = unsafe { crate::types::RequestedSize::new(effective).padded_unchecked() };
    // SAFETY: `theap_ptr` is either an initialized local thread heap or a static
    // empty sentinel whose `pages_free_direct` entries are only read here.
    let local_theap = unsafe { ThreadHeapLocal::new_unchecked(theap_ptr) };
    // SAFETY: direct cache lookup touches only this thread heap's local page
    // pointer and its local `free` head, never taking locks or calling OS hooks.
    let available = unsafe { theap_available_small_page(local_theap, padded_lookup) }?;
    crate::internal::alloc_debug_assert!(unsafe { theap_is_initialized(theap) });
    // Verify alignment of the head free block (covers both `align > MAX_ALIGN_SIZE`
    // naturally-aligned classes like `(64, 64)` and padded classes where bin size may
    // exceed a power of two).
    let free = unsafe { available.page().free_raw() };
    if (free as usize) & (align - 1) != 0 {
        return None;
    }
    // SAFETY: `0 < size <= effective <= SMALL_SIZE_MAX`, so adding padding is non-zero and cannot overflow.
    let padded_req = unsafe { crate::types::RequestedSize::new(size).padded_unchecked() };
    // SAFETY: `available` witnesses a non-empty local free list with block size
    // `>= padded_lookup >= padded_req`, and the head block satisfies `align`.
    let block = unsafe {
        page_alloc(
            local_theap,
            available,
            padded_req,
            crate::types::Zeroed::from_bool(zero),
        )
    };
    // SAFETY: `block` is the live allocation just popped from the local free list.
    unsafe { track_malloc(block.as_c_void(), size, zero) };
    Some(block.ptr)
}

/// # Safety
/// `theap` must be null, the static empty sentinel, or a live aligned allocator
/// current-thread heap whose `heap` pointer field is initialized and readable.
/// Any nonnull input metadata must remain live and readable through resolution.
/// The process/TLS lifecycle must permit current-thread initialization and
/// default-heap lookup. After successful resolution, the selected heap's local
/// allocation state must be exclusively mutable for this call; protocol atomic
/// remote-free publication is permitted.
/// Any initialization, deferred-free, collection, arena commit/purge, or error
/// callbacks and their opaque arguments reached synchronously must remain valid,
/// must not incompatibly reenter the selected heap's local allocation state,
/// and must not unwind. When a request is small (`size <= SMALL_SIZE_MAX`),
/// `huge_alignment` must be `None`.
#[inline(always)]
pub(crate) unsafe fn theap_alloc_ex(
    theap: *mut ThreadHeap,
    size: usize,
    zero: bool,
    huge_alignment: Option<crate::types::Alignment>,
) -> Option<AllocatedBlock> {
    let layout = malloc_layout_or_report(size, zero)?;
    // SAFETY: the raw-boundary contract limits `theap` to resolver-accepted
    // states, keeps any nonnull metadata readable through its probe, and
    // permits current-thread initialization and default-heap lookup.
    let theap = unsafe { resolve_theap_or_default(theap) }?;
    let local = unsafe { ThreadHeapLocal::new_unchecked(theap) };
    unsafe { theap_alloc_request(local, layout, huge_alignment) }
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
pub(super) unsafe fn theap_alloc_request(
    theap: ThreadHeapLocal,
    layout: crate::types::LayoutRequest,
    huge_alignment: Option<crate::types::Alignment>,
) -> Option<AllocatedBlock> {
    let requested = layout.requested();
    let size = requested.get();
    if size <= SMALL_SIZE_MAX {
        crate::internal::alloc_debug_assert!(huge_alignment.is_none());
        // SAFETY: the function contract supplies the live current-thread heap and
        // exclusive local allocation epoch.
        unsafe { theap_alloc_small(theap, requested, layout.zeroed()) }
    } else {
        let flags = crate::types::MallocGenericFlags::new(layout.zeroed(), huge_alignment);
        // SAFETY: the function contract supplies the live current-thread heap and
        // exclusive local allocation epoch.
        unsafe { theap_alloc_generic(theap, layout, flags) }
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
pub(crate) unsafe fn theap_alloc(
    theap: *mut ThreadHeap,
    size: usize,
    zero: bool,
) -> Option<AllocatedBlock> {
    unsafe { theap_alloc_ex(theap, size, zero, None) }
}

/// [`theap_alloc`] for entry points that return a bare pointer; see
/// [`AllocResult`].
///
/// # Safety
/// Same contract as `theap_alloc`.
#[inline(never)]
pub(crate) unsafe fn theap_alloc_raw(
    theap: *mut ThreadHeap,
    size: usize,
    zero: bool,
) -> *mut c_void {
    // SAFETY: forwarded from this function's contract.
    unsafe { theap_alloc_ex(theap, size, zero, None) }
        .map_or(ptr::null_mut(), AllocatedBlock::as_c_void)
}

#[cfg(any(test, rimalloc_export_msvc_aliases))]
pub(crate) fn calloc_request_or_report(
    count: usize,
    size: usize,
) -> Option<crate::types::CallocRequest> {
    let total = if count == 1 {
        size
    } else if let Some(total) = count.checked_mul(size) {
        total
    } else {
        report_calloc_mul_overflow(count, size);
        return None;
    };
    match crate::types::CallocRequest::from_checked_total(total) {
        Ok(req) => Some(req),
        Err(_) => {
            report_alloc_overflow(total);
            None
        }
    }
}

/// Allocate `size` bytes from the current thread's default heap.
///
/// A nonnull result is allocator-owned and may be released with `free`.
#[cfg(any(
    test,
    feature = "bench",
    rimalloc_export_cxx_aliases,
    rimalloc_osx_interpose
))]
#[inline]
pub fn malloc(size: usize) -> *mut c_void {
    unsafe { theap_alloc_fast(default_theap(), size, false) }
}

/// Allocate and zero `size` bytes from the current thread's default heap.
///
/// A nonnull result is allocator-owned and may be released with `free`.
#[cfg(any(
    test,
    feature = "bench",
    feature = "bench-diagnostics",
    rimalloc_osx_interpose
))]
#[inline]
pub fn zalloc(size: usize) -> *mut c_void {
    unsafe { theap_alloc_fast(default_theap(), size, true) }
}

/// Allocate and zero the checked product of `count * size` bytes from the
/// current thread's default heap.
///
/// A nonnull result is allocator-owned and may be released with `free`.
#[cfg(test)]
pub(crate) fn calloc(count: usize, size: usize) -> *mut c_void {
    let Some(req) = calloc_request_or_report(count, size) else {
        return ptr::null_mut();
    };
    unsafe { theap_alloc_fast(default_theap(), req.layout().requested().get(), true) }
}

/// Internal default-heap fast-path allocation. With `R = Option<AllocatedBlock>`
/// it returns the block's usable size too, without a secondary page-map lookup;
/// with `R = *mut c_void` only the pointer (see [`AllocResult`]).
///
/// # Safety
/// Caller must release any returned pointer through this allocator.
#[inline]
pub(crate) unsafe fn alloc_with_usable<R: AllocResult>(size: usize, zero: bool) -> R {
    unsafe { theap_alloc_fast(default_theap(), size, zero) }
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
    let theap = unsafe { heap_theap(heap.as_ptr()) }?;
    unsafe { theap_alloc_fast(theap.as_ptr(), size, zero) }
}
