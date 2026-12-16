//! Core allocation / free paths + libc overrides

use core::ffi::c_void;
use core::ptr;

use crate::allocator::config::{
    DEBUG_UNINIT_BYTE, LARGE_MAX_OBJ_SIZE, MAX_ALIGN_SIZE, PADDING_CHECK, PADDING_ENABLED,
    PADDING_SIZE, SMALL_SIZE_MAX, STATS_ENABLED,
};
use crate::allocator::heap::HeapPtr;
use crate::allocator::init::{THEAP_EMPTY, current_thread_id, default_theap};
use crate::allocator::layout::AllocatedBlock;
use crate::allocator::options::error_message;
use crate::allocator::page::{bin_from_usable, resolve_theap_or_default};
use crate::allocator::page_map::lookup_page;
use crate::allocator::ptr::ptr_is_aligned;
use crate::allocator::scalar::DiagnosticError;
use crate::allocator::thread_heap::{ThreadHeapLocal, ThreadHeapPtr};
use crate::allocator::tracking::{track_malloc, track_mem_defined, track_mem_undefined};
use crate::internal::{GUARDED_MODE, TRACK_ENABLED, alloc_debug_assert};

pub(crate) mod aligned;
mod guarded;
mod realloc;
// Every test here drives a child process through Unix APIs.
#[cfg(all(test, unix))]
mod tests;

#[cfg(feature = "guarded")]
pub(crate) use guarded::GuardedSampler;
#[cfg(any(
    feature = "bench",
    rimalloc_export_msvc_aliases,
    rimalloc_osx_interpose
))]
pub use realloc::realloc;
pub(crate) use realloc::{
    ReallocTarget, finish_realloc_move, realloc_with_usable, resolve_realloc_target,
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
    unsafe fn malloc_generic(theap: ThreadHeapPtr, padded: usize, zero: bool) -> Self;

    /// [`theap_alloc`] returning `Self`.
    ///
    /// # Safety
    /// Same contract as `theap_alloc`.
    unsafe fn theap_alloc(theap: ThreadHeapPtr, size: usize, zero: bool) -> Self;

    /// [`crate::allocator::alloc::aligned::alloc_aligned_with_usable`] returning `Self`.
    ///
    /// # Safety
    /// Same contract as `alloc_aligned_with_usable`.
    #[inline(always)]
    unsafe fn alloc_aligned(size: usize, alignment: usize, zero: bool) -> Self {
        // SAFETY: forwarded from the caller.
        Self::from_block(unsafe {
            crate::allocator::alloc::aligned::alloc_aligned_with_usable(size, alignment, zero)
        })
    }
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
    unsafe fn malloc_generic(theap: ThreadHeapPtr, padded: usize, zero: bool) -> Self {
        // SAFETY: forwarded from the caller.
        unsafe { crate::allocator::page::malloc_generic(Some(theap), padded, zero) }
    }

    #[inline(always)]
    unsafe fn theap_alloc(theap: ThreadHeapPtr, size: usize, zero: bool) -> Self {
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
    unsafe fn malloc_generic(theap: ThreadHeapPtr, padded: usize, zero: bool) -> Self {
        // SAFETY: forwarded from the caller.
        unsafe { theap.malloc_generic_raw(padded, zero) }
    }

    #[inline(always)]
    unsafe fn theap_alloc(theap: ThreadHeapPtr, size: usize, zero: bool) -> Self {
        // SAFETY: forwarded from the caller.
        unsafe { theap.alloc_raw(size, zero) }
    }

    #[inline(always)]
    unsafe fn alloc_aligned(size: usize, alignment: usize, zero: bool) -> Self {
        // SAFETY: forwarded from the caller.
        unsafe { crate::allocator::alloc::aligned::alloc_aligned_raw(size, alignment, zero) }
    }
}

impl ThreadHeapLocal {
    /// # Safety
    /// `self` must be the live current-thread heap that owns `available`; its
    /// local queues, free list, direct cache, and statistics must be exclusively
    /// mutable for this operation, while protocol atomic remote-free publication is
    /// allowed. `available` must describe a live initialized page whose free-list
    /// head, keys, and `free_is_zero` state are valid. `padded` must be the logical
    /// requested size plus exactly `PADDING_SIZE`, and fit that page's block size.
    /// The popped block's full usable range and padding tail must be writable within
    /// the live page backing.
    #[inline]
    pub(crate) unsafe fn alloc_from_page(
        self,
        available: crate::allocator::page::AvailablePage,
        padded: crate::allocator::scalar::PaddedSize,
        zeroed: crate::allocator::layout::Zeroed,
    ) -> AllocatedBlock {
        let theap_ptr = self.ptr();
        let page_ptr = available.page();
        let size = padded.get();
        // SAFETY: `available` witnesses initialized live page metadata, including
        // its block-size field, for the duration of this allocation.
        let block_size = unsafe { page_ptr.block_size_raw() };
        if block_size != 0 {
            alloc_debug_assert!(
                // SAFETY: the caller keeps the available page metadata live and
                // readable for this assertion-only block-size check.
                unsafe { page_ptr.block_size().get() } >= size
            );
            alloc_debug_assert!(ptr_is_aligned(
                // SAFETY: the caller keeps the page metadata and backing live for
                // this assertion-only slice-start projection.
                unsafe { page_ptr.slice_start() },
                crate::allocator::page::DEFAULT_OS_PAGE_SIZE
            ));
            alloc_debug_assert!(
                // SAFETY: the caller keeps the page metadata and backing live for
                // these assertion-only start and page-map projections.
                unsafe { lookup_page(page_ptr.start().as_ptr()) == Some(page_ptr) }
            );
        }

        // SAFETY: `available` witnesses a nonempty initialized free list whose
        // head remains readable until the single pop below.
        let block = unsafe { page_ptr.free().as_raw() };
        alloc_debug_assert!(
            !block.is_null()
                &&
                // SAFETY: the nonnull free-list head belongs to this live page;
                // this assertion-only lookup verifies the caller-provided witness.
                unsafe { lookup_page(block) == Some(page_ptr) }
        );

        let (allocated, _) = available.pop_free_block();
        let block_ptr = allocated.into_ptr();
        let block = block_ptr.as_ptr();
        // SAFETY: the pop retained exclusive local-page mutation rights, so the
        // updated free-list head is initialized and readable here.
        let free = unsafe { page_ptr.free().as_raw() };
        alloc_debug_assert!(
            free.is_null()
                ||
                // SAFETY: any remaining free-list head belongs to the same live
                // page; this assertion-only lookup verifies that invariant.
                unsafe { lookup_page(free) == Some(page_ptr) }
        );
        alloc_debug_assert!(block_size < MAX_ALIGN_SIZE || ptr_is_aligned(block, MAX_ALIGN_SIZE));

        // SAFETY: the page remains live with initialized block-size metadata.
        let usable_size = unsafe { page_ptr.usable_block_size() };
        let bsize = usable_size.get();
        let req_size = size - PADDING_SIZE;
        let track_size = if PADDING_ENABLED { req_size } else { bsize };
        // SAFETY: the popped block is exclusively owned and writable for its full
        // usable range within the live page backing; under tracking + padding, keep
        // intra-block slack (`req_size..bsize`) poisoned.
        unsafe { track_mem_undefined(block, track_size) };

        if STATS_ENABLED && bsize <= LARGE_MAX_OBJ_SIZE {
            // SAFETY: `self` grants exclusive current-thread access to its
            // live local statistics for this allocation.
            unsafe {
                let stats = &mut *theap_ptr.stats();
                stats.malloc_normal.increase(bsize);
                stats.malloc_normal_count.increase(1);
                let bin = bin_from_usable(usable_size).as_usize();
                stats.malloc_bins[bin].increase(1);
                stats.malloc_requested.increase(req_size);
            }
        }

        if zeroed == crate::allocator::layout::Zeroed::No {
            // SAFETY: the popped block pointer is nonnull, aligned, and exclusively
            // writable, so its allocation tag may be initialized.
            unsafe { crate::allocator::block::BlockTag::write_aligned_to(block_ptr) };
            // SAFETY: the page remains live with initialized huge-page metadata.
            if unsafe { page_ptr.needs_debug_fill() } {
                // SAFETY: the popped non-huge block is exclusively writable for
                // its full usable size, which remains within the live page backing;
                // tracking marked it undefined immediately above.
                unsafe {
                    ptr::write_bytes(block.cast::<u8>(), DEBUG_UNINIT_BYTE, usable_size.get());
                }
            }
        // SAFETY: this deliberately performs the second ordered read of the live
        // page's initialized zero-state metadata after the nonzero policy branch.
        } else if !unsafe { page_ptr.free_is_zero() } {
            // SAFETY: the popped block is aligned and exclusively writable for its
            // full usable size. Under tracking, unpoison the slack only while
            // zeroing and re-poison it immediately after.
            unsafe {
                if TRACK_ENABLED && PADDING_ENABLED && bsize > req_size {
                    track_mem_undefined(block.cast::<u8>().add(req_size), bsize - req_size);
                }
                crate::pal::memset_fast(block.cast::<u8>(), 0, bsize);
                if TRACK_ENABLED && PADDING_ENABLED && bsize > req_size {
                    crate::allocator::tracking::track_mem_noaccess(
                        block.cast::<u8>().add(req_size),
                        bsize - req_size,
                    );
                }
            }
        } else {
            // SAFETY: the popped block pointer is nonnull, aligned, and exclusively
            // writable, so its allocation tag may be initialized.
            unsafe { crate::allocator::block::BlockTag::write_aligned_to(block_ptr) };
            // SAFETY: the zero-state metadata proves the exclusively owned usable
            // block range is initialized.
            unsafe { track_mem_defined(block, track_size) };
        }

        if PADDING_ENABLED {
            // SAFETY: the popped block is nonnull and aligned, and its usable-size
            // boundary is followed by writable padding metadata.
            let padding = unsafe {
                crate::allocator::block::PaddingPtr::from_block_usable(block_ptr, usable_size)
            };
            let padding_ptr = padding.as_ptr();
            let delta = padding_ptr.addr().wrapping_sub(block.addr()) - req_size;
            alloc_debug_assert!(delta <= bsize && bsize >= (req_size + delta));
            // SAFETY: the padding pointer addresses live writable metadata at the
            // end of the exclusively owned block.
            unsafe {
                track_mem_defined(padding_ptr, crate::allocator::block::PaddingPtr::SIZE);
            }
            // SAFETY: the page remains live and its initialized key array is stable
            // throughout padding-canary construction.
            let keys = unsafe { page_ptr.keys() };
            // SAFETY: the page/block witnesses refer to the same live allocation,
            // and the derived padding metadata remains exclusively writable.
            unsafe {
                padding.write(crate::allocator::block::Padding::new(
                    crate::allocator::block::PaddingCanary::from_page_block_keys(
                        page_ptr, block_ptr, keys,
                    ),
                    crate::allocator::block::PaddingDelta::for_usable(delta, usable_size)
                        .unwrap_or_else(|| {
                            alloc_debug_assert!(false);
                            crate::allocator::block::PaddingDelta::new_unchecked(delta as u32)
                        }),
                ));
                crate::allocator::tracking::track_mem_noaccess(
                    padding_ptr,
                    crate::allocator::block::PaddingPtr::SIZE,
                );
            }
            if PADDING_CHECK
                // SAFETY: the page remains live with initialized huge-page metadata.
                && !unsafe { page_ptr.is_huge() }
            {
                // SAFETY: `delta` was derived from the block and its padding
                // boundary, so the selected trailing bytes remain within the
                // exclusively writable non-huge block.
                unsafe {
                    let fill = padding_ptr.cast::<u8>().sub(delta);
                    let fill_len = delta.min(MAX_ALIGN_SIZE);
                    track_mem_defined(fill, fill_len);
                    fill.write_bytes(crate::allocator::config::DEBUG_PADDING_BYTE, fill_len);
                    crate::allocator::tracking::track_mem_noaccess(fill, fill_len);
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
    /// `self` must be a live current-thread heap whose TLD, page queues, and small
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
    unsafe fn alloc_small<R: AllocResult>(
        self,
        size: crate::allocator::scalar::RequestedSize,
        zeroed: crate::allocator::layout::Zeroed,
    ) -> R {
        let mut size = size.get();
        alloc_debug_assert!(size <= SMALL_SIZE_MAX);
        if cfg!(debug_assertions) {
            // SAFETY: the caller keeps the current-thread heap and its TLD live and
            // stable; preserve the original thread-id check.
            unsafe {
                let tid = current_thread_id();
                let owner_tid = self.ptr().tld_local().thread_id();
                alloc_debug_assert!(owner_tid == 0 || owner_tid == tid);
            }
        }
        let requested_size = size;
        if size == 0 {
            size = crate::allocator::scalar::RequestedSize::MIN_ZERO_SIZE;
        }
        let zero = zeroed.as_bool();
        if crate::internal::GUARDED_MODE
            // SAFETY: the caller grants exclusive guarded-sampling mutation on the
            // live current-thread heap; the normalized small size is nonzero.
            && unsafe {
                self.should_guard(crate::allocator::scalar::EffectiveSize::new_unchecked(size))
            }
        {
            // SAFETY: the caller keeps the heap, backing state, OS configuration,
            // and synchronous guarded allocation/protection callbacks valid; this
            // terminal branch preserves the original guarded allocation dispatch.
            return R::from_block(unsafe { self.alloc_guarded(size, zero) });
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
        let padded =
            unsafe { crate::allocator::scalar::RequestedSize::new(size).padded_unchecked() };
        // SAFETY: the caller keeps the live current-thread heap's initialized direct
        // cache locally owned; `padded` derives from the bounded normalized request.
        let available = unsafe { self.available_small_page(padded) };
        let block = if let Some(available) = available {
            // SAFETY: `available` came from this heap's direct cache for `padded`;
            // its page/free-list metadata remains valid through this terminal fast allocation.
            R::from_block(Some(unsafe {
                self.alloc_from_page(available, padded, zeroed)
            }))
        } else {
            // SAFETY: `padded` was derived from the normalized logical request and
            // includes exactly the allocator padding size; the flag word carries the
            // zeroing policy and no huge alignment. The caller keeps the heap (or
            // sentinel), its queues, backing state, stats, and synchronous allocator
            // callbacks valid and locally exclusive.
            unsafe { R::malloc_generic(self.ptr(), padded.get(), zero) }
        };
        // SAFETY: either allocation arm returns null or a live allocation covering
        // the original request; the tracking backend remains valid and cannot
        // incompatibly reenter or unwind.
        unsafe { track_malloc(block.as_c_void(), requested_size, zero) };
        block
    }

    /// # Safety
    /// `self` must identify a live current-thread heap. The caller must have
    /// exclusive mutation rights over its local TLD state, direct cache, page queues,
    /// free lists, guarded-sampling state, and statistics; protocol atomic remote-free
    /// publication is permitted. `layout` and `huge_alignment` must be valid for the
    /// request. The page map, backing metadata, guarded configuration, and allocator
    /// lifecycle must remain stable. Heap collection, deferred-free, arena
    /// allocation/commit/purge/release, guarded protection, tracking, and diagnostic
    /// callbacks plus their opaque arguments must remain valid for synchronous
    /// invocation, must not incompatibly reenter this heap's local allocation state,
    /// and must not unwind.
    unsafe fn alloc_generic(
        self,
        layout: crate::allocator::layout::LayoutRequest,
        huge_alignment: Option<crate::allocator::scalar::Alignment>,
    ) -> Option<AllocatedBlock> {
        let size = layout.requested().get();
        let zero = layout.zeroed().as_bool();
        // SAFETY: the caller keeps the current-thread heap and its TLD live and
        // stable; preserve the original short-circuit owner-field reads followed
        // by the thread-id query only when both stored-owner comparisons require it.
        unsafe {
            alloc_debug_assert!(
                self.ptr().tld_local().thread_id() == 0
                    || self.ptr().tld_local().thread_id() == current_thread_id()
            );
        }

        if GUARDED_MODE
            && huge_alignment.is_none()
            // SAFETY: the caller grants exclusive guarded-sampling mutation on the
            // live current-thread heap; `layout` supplies the validated effective size.
            && unsafe { self.should_guard(layout.effective()) }
        {
            // SAFETY: the caller keeps the heap, backing state, OS configuration,
            // and synchronous guarded allocation/protection callbacks valid; this
            // terminal branch preserves the original guarded allocation dispatch.
            return unsafe { self.alloc_guarded(size, zero) };
        }

        // SAFETY: the caller keeps the current-thread heap's queues, backing state,
        // stats, and synchronous allocator callbacks valid and locally exclusive;
        // `layout` and `huge_alignment` satisfy the function contract.
        let block = unsafe { self.ptr().malloc_generic_request(layout, huge_alignment) };
        // SAFETY: generic allocation returns None or a live allocation covering the
        // requested size; the tracking backend remains valid and cannot
        // incompatibly reenter or unwind.
        if let Some(block) = block {
            unsafe { track_malloc(block.as_ptr(), size, zero) };
        }
        block
    }

    /// # Safety
    /// `self` must identify a live current-thread heap. The caller must have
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
    pub(super) unsafe fn alloc_request(
        self,
        layout: crate::allocator::layout::LayoutRequest,
        huge_alignment: Option<crate::allocator::scalar::Alignment>,
    ) -> Option<AllocatedBlock> {
        let requested = layout.requested();
        let size = requested.get();
        if size <= SMALL_SIZE_MAX {
            alloc_debug_assert!(huge_alignment.is_none());
            // SAFETY: the function contract supplies the live current-thread heap and
            // exclusive local allocation epoch.
            unsafe { self.alloc_small(requested, layout.zeroed()) }
        } else {
            // SAFETY: the function contract supplies the live current-thread heap and
            // exclusive local allocation epoch.
            unsafe { self.alloc_generic(layout, huge_alignment) }
        }
    }
}

impl crate::allocator::page::PagePtr {
    /// Whether a block of `self` that is handed out without zeroing is filled with
    /// `DEBUG_UNINIT_BYTE`.
    ///
    /// # Safety
    /// `self` must be live initialized page metadata.
    #[inline(always)]
    pub(super) unsafe fn needs_debug_fill(self) -> bool {
        cfg!(debug_assertions) && !TRACK_ENABLED && !unsafe { self.is_huge() }
    }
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
) -> Option<crate::allocator::layout::LayoutRequest> {
    let layout = match crate::allocator::layout::Zeroed::from_bool(zero) {
        crate::allocator::layout::Zeroed::No => {
            crate::allocator::layout::LayoutRequest::malloc(size)
        }
        crate::allocator::layout::Zeroed::Yes => {
            crate::allocator::layout::LayoutRequest::zalloc(size)
        }
    };
    match layout {
        Ok(layout) => Some(layout),
        Err(_) => {
            report_alloc_overflow(size);
            None
        }
    }
}

impl ThreadHeapPtr {
    /// `theap_alloc` with C's small fast path inline: a small request on a nonnull
    /// `self` pops straight from the direct pages, and an uninitialized sentinel misses into the
    /// generic path, which initializes the thread. Everything else takes the out-of-line call.
    ///
    /// # Safety
    /// Same contract as `theap_alloc`.
    #[inline(always)]
    unsafe fn alloc_fast<R: AllocResult>(self, size: usize, zero: bool) -> R {
        if size <= SMALL_SIZE_MAX {
            // The only uninitialized heap allowed here is `THEAP_EMPTY`, which the
            // small path reads but never writes.
            alloc_debug_assert!(
                // SAFETY: the contract keeps `self` readable for the probe.
                unsafe { self.is_initialized() } || ptr::eq(self.as_ptr(), THEAP_EMPTY.as_ptr())
            );
            // SAFETY: `self` under this contract is a live current-thread heap or a
            // sentinel, which `ThreadHeapLocal::alloc_small` accepts; the request is bounded.
            return unsafe {
                ThreadHeapLocal::new_unchecked(self).alloc_small(
                    crate::allocator::scalar::RequestedSize::new(size),
                    crate::allocator::layout::Zeroed::from_bool(zero),
                )
            };
        }
        // SAFETY: forwarded from this function's contract.
        unsafe { R::theap_alloc(self, size, zero) }
    }

    /// # Safety
    /// `self` must be the static empty sentinel, or a live aligned allocator
    /// current-thread heap whose `heap` pointer field is initialized and readable.
    /// Any input metadata must remain live and readable through resolution.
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
    pub(crate) unsafe fn alloc_ex(
        self,
        size: usize,
        zero: bool,
        huge_alignment: Option<crate::allocator::scalar::Alignment>,
    ) -> Option<AllocatedBlock> {
        let layout = malloc_layout_or_report(size, zero)?;
        // SAFETY: the caller limits `self` to resolver-accepted states, keeps its
        // metadata readable through its probe, and permits current-thread
        // initialization and default-heap lookup.
        let theap = unsafe { resolve_theap_or_default(Some(self)) }?;
        let local = unsafe { ThreadHeapLocal::new_unchecked(theap) };
        unsafe { local.alloc_request(layout, huge_alignment) }
    }

    /// [`theap_alloc`] for entry points that return a bare pointer; see
    /// [`AllocResult`].
    ///
    /// # Safety
    /// Same contract as `theap_alloc`.
    #[inline(never)]
    pub(crate) unsafe fn alloc_raw(self, size: usize, zero: bool) -> *mut c_void {
        // SAFETY: forwarded from this function's contract.
        unsafe { self.alloc_ex(size, zero, None) }
            .map_or(ptr::null_mut(), AllocatedBlock::as_c_void)
    }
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
    // at `PAGE_EMPTY` (`free == null`), so `ThreadHeapLocal::available_small_page`
    // returns `None` without any atomic Acquire load.
    let theap_ptr = unsafe { crate::allocator::init::default_theap() };
    // SAFETY: `0 < effective <= SMALL_SIZE_MAX`, so adding padding is non-zero and cannot overflow.
    let padded_lookup =
        unsafe { crate::allocator::scalar::RequestedSize::new(effective).padded_unchecked() };
    // SAFETY: `theap_ptr` is either an initialized local thread heap or a static
    // empty sentinel whose `pages_free_direct` entries are only read here.
    let local_theap = unsafe { ThreadHeapLocal::new_unchecked(theap_ptr) };
    // SAFETY: direct cache lookup touches only this thread heap's local page
    // pointer and its local `free` head, never taking locks or calling OS hooks.
    let available = unsafe { local_theap.available_small_page(padded_lookup) }?;
    alloc_debug_assert!(unsafe { theap_ptr.is_initialized() });
    // Verify alignment of the head free block (covers both `align > MAX_ALIGN_SIZE`
    // naturally-aligned classes like `(64, 64)` and padded classes where bin size may
    // exceed a power of two).
    let free = unsafe { available.page().free_raw() };
    if (free as usize) & (align - 1) != 0 {
        return None;
    }
    // SAFETY: `0 < size <= effective <= SMALL_SIZE_MAX`, so adding padding is non-zero and cannot overflow.
    let padded_req =
        unsafe { crate::allocator::scalar::RequestedSize::new(size).padded_unchecked() };
    // SAFETY: `available` witnesses a non-empty local free list with block size
    // `>= padded_lookup >= padded_req`, and the head block satisfies `align`.
    let block = unsafe {
        local_theap.alloc_from_page(
            available,
            padded_req,
            crate::allocator::layout::Zeroed::from_bool(zero),
        )
    };
    // SAFETY: `block` is the live allocation just popped from the local free list.
    unsafe { track_malloc(block.as_c_void(), size, zero) };
    Some(block.ptr)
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
    theap: ThreadHeapPtr,
    size: usize,
    zero: bool,
) -> Option<AllocatedBlock> {
    unsafe { theap.alloc_ex(size, zero, None) }
}

#[cfg(any(test, rimalloc_export_msvc_aliases))]
pub(crate) fn calloc_layout_or_report(
    count: usize,
    size: usize,
) -> Option<crate::allocator::layout::LayoutRequest> {
    let total = if count == 1 {
        size
    } else if let Some(total) = count.checked_mul(size) {
        total
    } else {
        report_calloc_mul_overflow(count, size);
        return None;
    };
    malloc_layout_or_report(total, true)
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
    unsafe { default_theap().alloc_fast(size, false) }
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
    unsafe { default_theap().alloc_fast(size, true) }
}

/// Allocate and zero the checked product of `count * size` bytes from the
/// current thread's default heap.
///
/// A nonnull result is allocator-owned and may be released with `free`.
#[cfg(test)]
pub(crate) fn calloc(count: usize, size: usize) -> *mut c_void {
    let Some(layout) = calloc_layout_or_report(count, size) else {
        return ptr::null_mut();
    };
    unsafe { default_theap().alloc_fast(layout.requested().get(), true) }
}

/// Internal default-heap fast-path allocation. With `R = Option<AllocatedBlock>`
/// it returns the block's usable size too, without a secondary page-map lookup;
/// with `R = *mut c_void` only the pointer (see [`AllocResult`]).
///
/// # Safety
/// Caller must release any returned pointer through this allocator.
#[inline]
pub(crate) unsafe fn alloc_with_usable<R: AllocResult>(size: usize, zero: bool) -> R {
    unsafe { default_theap().alloc_fast(size, zero) }
}

impl HeapPtr {
    /// Internal isolated-heap fast-path allocation returning both pointer and block
    /// usable size without a secondary page-map lookup.
    ///
    /// # Safety
    /// `self` must be a live initialized heap owned by the calling thread.
    #[inline]
    pub(crate) unsafe fn alloc_with_usable(
        self,
        size: usize,
        zero: bool,
    ) -> Option<AllocatedBlock> {
        let theap = unsafe { self.theap() }?;
        unsafe { theap.alloc_fast(size, zero) }
    }
}
