//! Core allocation / free paths + libc overrides

use core::ffi::c_void;
use core::ptr;

use crate::allocator::block::{
    Block, BlockPtr, BlockTag, Padding, PaddingCanary, PaddingDelta, PaddingPtr, block_next_checked,
};
use crate::allocator::config::DEBUG_PADDING_BYTE;
use crate::allocator::config::{
    DEBUG_UNINIT_BYTE, ENCODE_FREELIST, LARGE_MAX_OBJ_SIZE, MAX_ALIGN_SIZE, PADDING_CHECK,
    PADDING_ENABLED, PADDING_SIZE, SMALL_SIZE_MAX, STATS_ENABLED,
};
use crate::allocator::heap::HeapRef;
use crate::allocator::init::{THEAP_EMPTY, current_thread_id, default_theap};
use crate::allocator::layout::AllocatedBlock;
use crate::allocator::layout::{LayoutRequest, Zeroed};
use crate::allocator::options::error_message;
#[cfg(debug_assertions)]
use crate::allocator::page::DEFAULT_OS_PAGE_SIZE;
use crate::allocator::page::bins::{direct_bin_from_padded, direct_bin_from_size};
use crate::allocator::page::model::SharedPage;
use crate::allocator::page::{AvailablePage, malloc_generic};
use crate::allocator::page::{bin_from_usable, resolve_theap_or_default};
#[cfg(debug_assertions)]
use crate::allocator::page_map;
#[cfg(debug_assertions)]
use crate::allocator::ptr::ptr_is_aligned;
use crate::allocator::scalar::DiagnosticError;
use crate::allocator::scalar::{EffectiveSize, HugeAlignment, PaddedSize, RequestedSize};
use crate::allocator::thread_heap::{
    HeapToken, ThreadHeapLocal, ThreadHeapProbe, ThreadHeapPtr, ThreadScope,
};
use crate::allocator::tracking;
use crate::internal::{GUARDED_MODE, TRACK_ENABLED, alloc_debug_assert};
use crate::pal::Pal;

pub(crate) mod aligned;
mod guarded;
mod realloc;
#[cfg(test)]
mod tests;

#[cfg(feature = "guarded")]
pub use guarded::GuardedSampler;
pub use realloc::realloc;
pub use realloc::{
    ReallocTarget, finish_realloc_move, realloc_with_usable, resolve_realloc_target,
};
pub use realloc::{recalloc, try_expand_in_place};

/// How an allocation entry point returns its block: with its usable size
/// (`Option<AllocatedBlock>`), or as a bare pointer (`*mut c_void`).
///
/// The inlined fast path is generic over this so a bare-pointer entry point
/// (`malloc`, the C API, `GlobalAlloc::alloc`) misses into bare-pointer slow
/// paths. Those return in one register, so the fast path tail-calls them and
/// needs no stack frame; converting a two-register block after the call would.
pub trait AllocResult: Sized {
    /// Converts the result of a path that produces the block itself.
    fn from_block(block: Option<AllocatedBlock>) -> Self;

    /// The allocated pointer, or null.
    fn as_c_void(&self) -> *mut c_void;

    /// [`crate::allocator::page::malloc_generic`] returning `Self`.
    ///
    /// # Safety
    /// Same contract as `malloc_generic`.
    unsafe fn malloc_generic<P: Pal>(theap: ThreadHeapPtr, padded: usize, zero: bool) -> Self;

    /// [`theap_alloc`] returning `Self`.
    ///
    /// # Safety
    /// Same contract as `theap_alloc`.
    unsafe fn theap_alloc<P: Pal>(theap: ThreadHeapPtr, size: usize, zero: bool) -> Self;

    /// [`crate::allocator::alloc::aligned::alloc_aligned_with_usable`] returning `Self`.
    ///
    /// # Safety
    /// Same contract as `alloc_aligned_with_usable`.
    #[inline(always)]
    unsafe fn alloc_aligned<P: Pal>(size: usize, alignment: usize, zero: bool) -> Self {
        // SAFETY: forwarded from the caller.
        Self::from_block(unsafe { aligned::alloc_aligned_with_usable::<P>(size, alignment, zero) })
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
    unsafe fn malloc_generic<P: Pal>(theap: ThreadHeapPtr, padded: usize, zero: bool) -> Self {
        // SAFETY: forwarded from the caller.
        unsafe { malloc_generic::<P>(Some(theap), padded, zero) }
    }

    #[inline(always)]
    unsafe fn theap_alloc<P: Pal>(theap: ThreadHeapPtr, size: usize, zero: bool) -> Self {
        // SAFETY: forwarded from the caller.
        unsafe { theap_alloc::<P>(theap, size, zero) }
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
    unsafe fn malloc_generic<P: Pal>(theap: ThreadHeapPtr, padded: usize, zero: bool) -> Self {
        // SAFETY: forwarded from the caller.
        unsafe { theap.malloc_generic_raw::<P>(padded, zero) }
    }

    #[inline(always)]
    unsafe fn theap_alloc<P: Pal>(theap: ThreadHeapPtr, size: usize, zero: bool) -> Self {
        // SAFETY: forwarded from the caller.
        unsafe { theap.alloc_raw::<P>(size, zero) }
    }

    #[inline(always)]
    unsafe fn alloc_aligned<P: Pal>(size: usize, alignment: usize, zero: bool) -> Self {
        // SAFETY: forwarded from the caller.
        unsafe { aligned::alloc_aligned_raw::<P>(size, alignment, zero) }
    }
}

impl ThreadHeapLocal<'_> {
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
    pub(crate) unsafe fn alloc_from_page<P: Pal>(
        self,
        available: AvailablePage<'_>,
        padded: PaddedSize,
        zeroed: Zeroed,
    ) -> AllocatedBlock {
        let page_ptr = available.page();
        let size = padded.get();
        #[cfg(debug_assertions)]
        let block_size = {
            let held = available.held();
            let block_size = held.block_size().get();
            alloc_debug_assert!(block_size >= size);
            alloc_debug_assert!(ptr_is_aligned(held.slice_start(), DEFAULT_OS_PAGE_SIZE));
            alloc_debug_assert!(
                // SAFETY: the page's block area is registered while the page lives.
                unsafe { page_map::lookup::<P, _>(held.start().as_ptr()) == Some(page_ptr) }
            );

            // SAFETY: `available` witnesses a nonempty initialized free list whose
            // head remains readable until the single pop below.
            let block = unsafe { page_ptr.free_raw() };
            alloc_debug_assert!(
                !block.is_null()
                    &&
                    // SAFETY: the nonnull free-list head belongs to this live page;
                    // this assertion-only lookup verifies the caller-provided witness.
                    unsafe { page_map::lookup::<P, _>(block) == Some(page_ptr) }
            );
            block_size
        };

        let (allocated, active) = available.pop_free_block::<P>();
        let page = active.held();
        let block_ptr = allocated.into_ptr();
        let block = block_ptr.as_ptr();
        #[cfg(debug_assertions)]
        {
            // SAFETY: the pop retained exclusive local-page mutation rights, so the
            // updated free-list head is initialized and readable here.
            let free = unsafe { page_ptr.free_raw() };
            alloc_debug_assert!(
                free.is_null()
                    ||
                    // SAFETY: any remaining free-list head belongs to the same live
                    // page; this assertion-only lookup verifies that invariant.
                    unsafe { page_map::lookup::<P, _>(free) == Some(page_ptr) }
            );
            alloc_debug_assert!(
                block_size < MAX_ALIGN_SIZE || ptr_is_aligned(block, MAX_ALIGN_SIZE)
            );
        }

        let usable_size = page.usable_block_size();
        let bsize = usable_size.get();
        let req_size = size - PADDING_SIZE;
        let track_size = if PADDING_ENABLED { req_size } else { bsize };
        // SAFETY: the popped block is exclusively owned and writable for its full
        // usable range within the live page backing; under tracking + padding, keep
        // intra-block slack (`req_size..bsize`) poisoned.
        unsafe { tracking::mem_undefined(block, track_size) };

        if STATS_ENABLED && bsize <= LARGE_MAX_OBJ_SIZE {
            let stats = self.stats();
            stats.malloc_normal.increase(bsize);
            stats.malloc_normal_count.increase(1);
            let bin = bin_from_usable(usable_size).as_usize();
            stats.malloc_bins[bin].increase(1);
            stats.malloc_requested.increase(req_size);
        }

        let result_ptr = if zeroed == Zeroed::No {
            if TRACK_ENABLED && PADDING_ENABLED {
                let write_end = if page.needs_debug_fill() {
                    bsize
                } else {
                    size_of::<Block>().min(bsize)
                };
                if write_end > req_size {
                    // SAFETY: temporarily unpoison intra-block slack for `BlockTag` / debug fill.
                    unsafe {
                        tracking::mem_undefined(
                            block.cast::<u8>().add(req_size),
                            write_end - req_size,
                        );
                    }
                }
            }
            // SAFETY: the popped block pointer is nonnull, aligned, and exclusively
            // writable, so its allocation tag may be initialized.
            unsafe { BlockTag::write_aligned_to(block_ptr) };
            if page.needs_debug_fill() {
                // SAFETY: the popped non-huge block is exclusively writable for
                // its full usable size, which remains within the live page backing;
                // tracking marked it undefined immediately above.
                unsafe {
                    ptr::write_bytes(block.cast::<u8>(), DEBUG_UNINIT_BYTE, bsize);
                }
            }
            if TRACK_ENABLED && PADDING_ENABLED {
                let write_end = if page.needs_debug_fill() {
                    bsize
                } else {
                    size_of::<Block>().min(bsize)
                };
                if write_end > req_size {
                    // SAFETY: restore NOACCESS poison on intra-block slack.
                    unsafe {
                        tracking::mem_noaccess(
                            block.cast::<u8>().add(req_size),
                            write_end - req_size,
                        );
                    }
                }
            }
            block_ptr.as_non_null().cast::<u8>()
        } else if !page.free_is_zero() {
            // SAFETY: the popped block is aligned and exclusively writable for its
            // full usable size. Under tracking, unpoison the slack only while
            // zeroing and re-poison it immediately after. Threading the returned
            // pointer lets release entry points tail-call `memzero_fast` without
            // saving `block` in a callee-saved register or building a stack frame.
            unsafe {
                if TRACK_ENABLED && PADDING_ENABLED && bsize > req_size {
                    tracking::mem_undefined(block.cast::<u8>().add(req_size), bsize - req_size);
                }
                let zeroed_ptr = crate::pal::memzero_fast::<P>(block.cast::<u8>(), bsize);
                if TRACK_ENABLED && PADDING_ENABLED && bsize > req_size {
                    tracking::mem_noaccess(zeroed_ptr.add(req_size), bsize - req_size);
                }
                ptr::NonNull::new_unchecked(zeroed_ptr)
            }
        } else {
            let tag_end = size_of::<Block>().min(bsize);
            if TRACK_ENABLED && PADDING_ENABLED && tag_end > req_size {
                // SAFETY: temporarily unpoison bytes `[req_size..tag_end]` for `BlockTag`.
                unsafe {
                    tracking::mem_undefined(block.cast::<u8>().add(req_size), tag_end - req_size);
                }
            }
            // SAFETY: the popped block pointer is nonnull, aligned, and exclusively
            // writable, so its allocation tag may be initialized.
            unsafe { BlockTag::write_aligned_to(block_ptr) };
            if TRACK_ENABLED && PADDING_ENABLED && tag_end > req_size {
                // SAFETY: restore NOACCESS poison on intra-block slack.
                unsafe {
                    tracking::mem_noaccess(block.cast::<u8>().add(req_size), tag_end - req_size);
                }
            }
            // SAFETY: the zero-state metadata proves the exclusively owned usable
            // block range is initialized.
            unsafe { tracking::mem_defined(block, track_size) };
            block_ptr.as_non_null().cast::<u8>()
        };

        if PADDING_ENABLED {
            // SAFETY: the popped block is nonnull and aligned, and its usable-size
            // boundary is followed by writable padding metadata.
            let padding = unsafe { PaddingPtr::from_block_usable(block_ptr, usable_size) };
            let padding_ptr = padding.as_ptr();
            let delta = padding_ptr.addr().wrapping_sub(block.addr()) - req_size;
            alloc_debug_assert!(delta <= bsize && bsize >= (req_size + delta));
            // SAFETY: the padding pointer addresses live writable metadata at the
            // end of the exclusively owned block.
            unsafe {
                tracking::mem_defined(padding_ptr, PaddingPtr::SIZE);
            }
            let keys = page.keys();
            // SAFETY: the page/block witnesses refer to the same live allocation,
            // and the derived padding metadata remains exclusively writable.
            unsafe {
                padding.write(Padding::new(
                    PaddingCanary::from_page_block_keys(page_ptr, block_ptr, keys),
                    PaddingDelta::for_usable_or_truncate(delta, usable_size),
                ));
                tracking::mem_noaccess(padding_ptr, PaddingPtr::SIZE);
            }
            if PADDING_CHECK && !page.is_huge() {
                // SAFETY: `delta` was derived from the block and its padding
                // boundary, so the selected trailing bytes remain within the
                // exclusively writable non-huge block.
                unsafe {
                    let fill = padding_ptr.cast::<u8>().sub(delta);
                    let fill_len = delta.min(MAX_ALIGN_SIZE);
                    tracking::mem_defined(fill, fill_len);
                    fill.write_bytes(DEBUG_PADDING_BYTE, fill_len);
                    tracking::mem_noaccess(fill, fill_len);
                }
            }
        }

        AllocatedBlock::new(result_ptr, bsize)
    }
}

impl HeapToken<'_> {
    /// Allocates through the generic page path (or a guarded page).
    fn alloc_generic<P: Pal>(
        &mut self,
        layout: LayoutRequest,
        huge_alignment: Option<HugeAlignment>,
    ) -> Option<AllocatedBlock> {
        let size = layout.requested().get();
        let zero = layout.zeroed().as_bool();
        alloc_debug_assert!(
            self.tld().thread_id() == 0 || self.tld().thread_id() == current_thread_id::<P>()
        );

        if GUARDED_MODE
            && huge_alignment.is_none()
            // SAFETY: the caller grants exclusive guarded-sampling mutation on the
            // live current-thread heap; `layout` supplies the validated effective size.
            && self.probe().should_guard(layout.effective())
        {
            return self.alloc_guarded::<P>(size, zero);
        }

        let block = self.malloc_generic_request::<P>(layout, huge_alignment);
        // SAFETY: generic allocation returns None or a live allocation covering the
        // requested size; the tracking backend remains valid and cannot
        // incompatibly reenter or unwind.
        if let Some(block) = block {
            unsafe { tracking::malloc::<P, _>(block.as_ptr(), size, zero) };
        }
        block
    }

    /// Allocates a checked request: small ones from the direct pages, the rest
    /// (and anything needing a huge alignment) through the generic path.
    pub(super) fn alloc_request<P: Pal>(
        mut self,
        layout: LayoutRequest,
        huge_alignment: Option<HugeAlignment>,
    ) -> Option<AllocatedBlock> {
        let requested = layout.requested();
        let size = requested.get();
        if size <= SMALL_SIZE_MAX && huge_alignment.is_none() {
            // SAFETY: an initialized heap is a valid probe, and the request is small.
            unsafe { self.probe().alloc_small::<P, _>(requested, layout.zeroed()) }
        } else {
            self.alloc_generic::<P>(layout, huge_alignment)
        }
    }
}

impl SharedPage {
    /// Whether a block of `self` that is handed out without zeroing is filled with
    /// `DEBUG_UNINIT_BYTE`.
    #[inline(always)]
    pub(super) fn needs_debug_fill(&self) -> bool {
        cfg!(debug_assertions) && !TRACK_ENABLED && !self.is_huge()
    }
}

#[cold]
#[inline(never)]
fn report_alloc_overflow<P: Pal>(size: usize) {
    error_message::<P>(
        DiagnosticError::Overflow,
        format_args!("allocation request is too large ({size} bytes)\n"),
    );
}

#[cold]
#[inline(never)]
pub fn report_calloc_mul_overflow<P: Pal>(count: usize, size: usize) {
    error_message::<P>(
        DiagnosticError::Overflow,
        format_args!("allocation request is too large ({count} * {size} bytes)\n"),
    );
}

/// The layout request for `size` bytes, or `None` after reporting a size that cannot be allocated.
pub(super) fn malloc_layout_or_report<P: Pal>(
    size: usize,
    zeroed: Zeroed,
) -> Option<LayoutRequest> {
    let layout = match zeroed {
        Zeroed::No => LayoutRequest::malloc(size),
        Zeroed::Yes => LayoutRequest::zalloc(size),
    };
    match layout {
        Ok(layout) => Some(layout),
        Err(_) => {
            report_alloc_overflow::<P>(size);
            None
        }
    }
}

impl ThreadHeapProbe<'_> {
    /// # Safety
    /// `self` must be a live current-thread heap whose TLD, page queues, and small
    /// page metadata remain initialized for this allocation, or the empty sentinel:
    /// its direct pages are all empty and its zero guarded sample rate is never
    /// written (debug builds assert this), so it misses into `malloc_generic`,
    /// which initializes the thread or returns null. The caller
    /// must hold exclusive current-thread mutation rights over its direct-page cache, local
    /// page queues and free lists, guarded-sampling state, and local statistics, so no
    /// page proof of this heap may be live across the call;
    /// protocol atomic remote-free publication is permitted. `size` must not exceed
    /// `SMALL_SIZE_MAX`. The page map, backing metadata, guarded configuration,
    /// and allocator lifecycle must remain stable. Heap collection, deferred-free,
    /// arena allocation/commit/purge/release, guarded protection, tracking, and
    /// diagnostic callbacks plus their opaque arguments must remain valid for
    /// synchronous invocation, must not incompatibly reenter this heap's local
    /// allocation state, and must not unwind.
    #[inline(always)]
    unsafe fn alloc_small<P: Pal, R: AllocResult>(self, size: RequestedSize, zeroed: Zeroed) -> R {
        let mut size = size.get();
        alloc_debug_assert!(size <= SMALL_SIZE_MAX);
        if cfg!(debug_assertions) {
            // SAFETY: the caller keeps the current-thread heap and its TLD live and
            // stable; preserve the original thread-id check.
            unsafe {
                let tid = current_thread_id::<P>();
                let owner_tid = self.tld_local().as_ref().thread_id();
                alloc_debug_assert!(owner_tid == 0 || owner_tid == tid);
            }
        }
        let requested_size = size;
        if size == 0 {
            size = RequestedSize::MIN_ZERO_SIZE;
        }
        let zero = zeroed.as_bool();
        if GUARDED_MODE
            // SAFETY: the caller grants exclusive guarded-sampling mutation on the
            // live current-thread heap; the normalized small size is nonzero.
            && self.should_guard(unsafe { EffectiveSize::new_unchecked(size) })
        {
            // The sentinel never samples, so a guarded decision means an
            // initialized heap.
            let Some(local) = self.local() else {
                alloc_debug_assert!(false);
                return R::from_block(None);
            };
            // SAFETY: forwarded from this function's contract: the current thread's heap, with
            // no token or page proof of it live.
            let mut token = unsafe { HeapToken::new(local) };
            return R::from_block(token.alloc_guarded::<P>(size, zero));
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
        let padded = unsafe { RequestedSize::new(size).padded_unchecked() };
        // Without padding or guard pages, a request for 0 bytes looks up direct-cache
        // slot 0, which the cache keeps on the 8-byte page, as C does: the size is
        // rounded up only where it is used, not on the way to the page.
        let bin = if PADDING_ENABLED || GUARDED_MODE {
            direct_bin_from_padded(padded)
        } else {
            direct_bin_from_size(requested_size)
        };
        // SAFETY: the caller keeps the live current-thread heap's initialized direct
        // cache locally owned; `bin` is the slot for the bounded request.
        let available = unsafe { self.direct_available_page(bin) };
        let block = if let Some((local, available)) = available {
            // SAFETY: `available` came from this heap's direct cache for `padded`;
            // its page/free-list metadata remains valid through this terminal fast allocation.
            R::from_block(Some(unsafe {
                local.alloc_from_page::<P>(available, padded, zeroed)
            }))
        } else {
            // SAFETY: `padded` was derived from the normalized logical request and
            // includes exactly the allocator padding size; the flag word carries the
            // zeroing policy and no huge alignment. The caller keeps the heap (or
            // sentinel), its queues, backing state, stats, and synchronous allocator
            // callbacks valid and locally exclusive.
            unsafe { R::malloc_generic::<P>(self.ptr(), padded.get(), zero) }
        };
        // SAFETY: either allocation arm returns null or a live allocation covering
        // the original request; the tracking backend remains valid and cannot
        // incompatibly reenter or unwind.
        unsafe { tracking::malloc::<P, _>(block.as_c_void(), requested_size, zero) };
        block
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
    pub unsafe fn alloc_fast<P: Pal, R: AllocResult>(self, size: usize, zero: bool) -> R {
        let scope = ThreadScope::new();
        if size <= SMALL_SIZE_MAX {
            // The only uninitialized heap allowed here is `THEAP_EMPTY`, which the
            // small path reads but never writes.
            alloc_debug_assert!(
                // SAFETY: the contract keeps `self` readable for the probe.
                unsafe { self.as_ref().is_initialized() }
                    || ptr::eq(self.as_ptr(), THEAP_EMPTY.as_ptr())
            );
            // SAFETY: `self` under this contract is a live current-thread heap or a
            // sentinel, which a probe accepts; the request is bounded.
            return unsafe {
                ThreadHeapProbe::new_unchecked(&scope, self)
                    .alloc_small::<P, R>(RequestedSize::new(size), Zeroed::from_bool(zero))
            };
        }
        // Above the small sizes, go straight to the generic path, as C's `mi_malloc`
        // and the x86-64 assembly `malloc` do: it initializes the thread if needed
        // and takes any size. Its size is padded, so only without padding; guarded
        // sampling and tracking are on `theap_alloc`'s path.
        if !PADDING_ENABLED && !GUARDED_MODE && !TRACK_ENABLED {
            // SAFETY: forwarded from this function's contract; with no padding the
            // padded size is the requested one.
            return unsafe { R::malloc_generic::<P>(self, size, zero) };
        }
        // SAFETY: forwarded from this function's contract.
        unsafe { R::theap_alloc::<P>(self, size, zero) }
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
    pub unsafe fn alloc_ex<P: Pal>(
        self,
        size: usize,
        zero: bool,
        huge_alignment: Option<HugeAlignment>,
    ) -> Option<AllocatedBlock> {
        let scope = ThreadScope::new();
        let layout = malloc_layout_or_report::<P>(size, Zeroed::from_bool(zero))?;
        // SAFETY: the caller limits `self` to resolver-accepted states, keeps its
        // metadata readable through its probe, and permits current-thread
        // initialization and default-heap lookup.
        let theap = unsafe { resolve_theap_or_default::<P>(Some(self)) }?;
        // SAFETY: resolution returns the current thread's initialized heap, and the
        // caller holds no token or page proof of it.
        let token = unsafe { HeapToken::new(ThreadHeapLocal::new_unchecked(&scope, theap)) };
        token.alloc_request::<P>(layout, huge_alignment)
    }

    /// [`theap_alloc`] for entry points that return a bare pointer; see
    /// [`AllocResult`].
    ///
    /// # Safety
    /// Same contract as `theap_alloc`.
    #[inline(never)]
    pub(crate) unsafe fn alloc_raw<P: Pal>(self, size: usize, zero: bool) -> *mut c_void {
        // SAFETY: forwarded from this function's contract.
        unsafe { self.alloc_ex::<P>(size, zero, None) }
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
pub unsafe fn try_alloc_local_fast<P: Pal>(
    layout: core::alloc::Layout,
    zero: bool,
) -> Option<core::ptr::NonNull<u8>> {
    let scope = ThreadScope::new();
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
    // at `PAGE_EMPTY` (`free == null`), so `ThreadHeapProbe::available_small_page`
    // returns `None` without any atomic Acquire load.
    let theap_ptr = unsafe { default_theap::<P>() };
    // SAFETY: `0 < effective <= SMALL_SIZE_MAX`, so adding padding is non-zero and cannot overflow.
    let padded_lookup = unsafe { RequestedSize::new(effective).padded_unchecked() };
    // SAFETY: `theap_ptr` is either an initialized local thread heap or a static
    // empty sentinel whose `pages_free_direct` entries are only read here.
    let probe = unsafe { ThreadHeapProbe::new_unchecked(&scope, theap_ptr) };
    // SAFETY: direct cache lookup touches only this thread heap's local page
    // pointer and its local `free` head, never taking locks or calling OS hooks.
    let (local_theap, available) = unsafe { probe.available_small_page(padded_lookup) }?;
    alloc_debug_assert!(unsafe { theap_ptr.as_ref().is_initialized() });
    // Verify alignment of the head free block (covers both `align > MAX_ALIGN_SIZE`
    // naturally-aligned classes like `(64, 64)` and padded classes where bin size may
    // exceed a power of two).
    let free = unsafe { available.page().free_raw() };
    if free.addr() & (align - 1) != 0 {
        return None;
    }
    // A corrupt link in the head block would be reported by the pop below, and
    // a report takes the output lock. Leave it to an ordinary allocation.
    if ENCODE_FREELIST
        // SAFETY: `available` witnesses a non-empty free list of a live local
        // page, so its head is a readable link node of that page.
        && unsafe { block_next_checked(available.page(), BlockPtr::new_unchecked(free)) }.is_err()
    {
        return None;
    }
    // SAFETY: `0 < size <= effective <= SMALL_SIZE_MAX`, so adding padding is non-zero and cannot overflow.
    let padded_req = unsafe { RequestedSize::new(size).padded_unchecked() };
    // SAFETY: `available` witnesses a non-empty local free list with block size
    // `>= padded_lookup >= padded_req`, and the head block satisfies `align`.
    let block =
        unsafe { local_theap.alloc_from_page::<P>(available, padded_req, Zeroed::from_bool(zero)) };
    // SAFETY: `block` is the live allocation just popped from the local free list.
    unsafe { tracking::malloc::<P, _>(block.as_c_void(), size, zero) };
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
pub(crate) unsafe fn theap_alloc<P: Pal>(
    theap: ThreadHeapPtr,
    size: usize,
    zero: bool,
) -> Option<AllocatedBlock> {
    unsafe { theap.alloc_ex::<P>(size, zero, None) }
}

pub(crate) fn calloc_layout_or_report<P: Pal>(count: usize, size: usize) -> Option<LayoutRequest> {
    let total = if count == 1 {
        size
    } else if let Some(total) = count.checked_mul(size) {
        total
    } else {
        report_calloc_mul_overflow::<P>(count, size);
        return None;
    };
    malloc_layout_or_report::<P>(total, Zeroed::Yes)
}

/// Allocate `size` bytes from the current thread's default heap.
///
/// A nonnull result is allocator-owned and may be released with `free`.
#[inline]
pub fn malloc<P: Pal>(size: usize) -> *mut c_void {
    unsafe { default_theap::<P>().alloc_fast::<P, _>(size, false) }
}

/// Allocate and zero `size` bytes from the current thread's default heap.
///
/// A nonnull result is allocator-owned and may be released with `free`.
#[inline]
pub fn zalloc<P: Pal>(size: usize) -> *mut c_void {
    unsafe { default_theap::<P>().alloc_fast::<P, _>(size, true) }
}

/// Allocate and zero the checked product of `count * size` bytes from the
/// current thread's default heap.
///
/// A nonnull result is allocator-owned and may be released with `free`.
pub fn calloc<P: Pal>(count: usize, size: usize) -> *mut c_void {
    let Some(layout) = calloc_layout_or_report::<P>(count, size) else {
        return ptr::null_mut();
    };
    unsafe { default_theap::<P>().alloc_fast::<P, _>(layout.requested().get(), true) }
}

/// Internal default-heap fast-path allocation. With `R = Option<AllocatedBlock>`
/// it returns the block's usable size too, without a secondary page-map lookup;
/// with `R = *mut c_void` only the pointer (see [`AllocResult`]).
///
/// # Safety
/// Caller must release any returned pointer through this allocator.
#[inline]
pub unsafe fn alloc_with_usable<P: Pal, R: AllocResult>(size: usize, zero: bool) -> R {
    unsafe { default_theap::<P>().alloc_fast::<P, R>(size, zero) }
}

impl HeapRef<'_> {
    /// Internal isolated-heap fast-path allocation returning both pointer and block
    /// usable size without a secondary page-map lookup.
    ///
    /// # Safety
    /// No token or page proof of this heap's thread heap may be live on the
    /// calling thread.
    #[inline]
    pub unsafe fn alloc_with_usable<P: Pal>(
        self,
        size: usize,
        zero: bool,
    ) -> Option<AllocatedBlock> {
        let theap = self.theap::<P>()?;
        // SAFETY: the lookup returns the calling thread's live thread heap; the
        // rest is the caller's contract.
        unsafe { theap.alloc_fast::<P, _>(size, zero) }
    }
}
