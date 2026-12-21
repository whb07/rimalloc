//! Aligned allocation and reallocation algorithms.

use core::ffi::c_void;
use core::mem::size_of;

#[cfg(rimalloc_export_msvc_aliases)]
use super::calloc_layout_or_report;
use super::{ReallocTarget, finish_realloc_move, malloc_layout_or_report, resolve_realloc_target};
use crate::allocator::block::{Block, BlockPtr, BlockTag};
use crate::allocator::config::{
    MAX_ALIGN_SIZE, PAGE_ALIGN, PAGE_MAX_OVERALLOC_ALIGN, PAGE_MAX_START_BLOCK_ALIGN2,
    SMALL_SIZE_MAX,
};
use crate::allocator::free;
use crate::allocator::free::LiveBlock;
use crate::allocator::heap::HeapRef;
use crate::allocator::init::default_theap;
use crate::allocator::layout::{
    AllocatedBlock, LayoutRequest, ReallocOutcome, ShrinkPolicy, Zeroed,
};
use crate::allocator::model_trace::model_event;
use crate::allocator::options::error_message;
use crate::allocator::os;
use crate::allocator::page::{
    MAX_ALLOC_SIZE, PADDING_SIZE, PAGE_OSPAGE_BLOCK_ALIGN2, resolve_theap_or_default,
    rounded_alloc_size_typed,
};
use crate::allocator::page_map;
use crate::allocator::ptr::{ptr_align_up, ptr_is_aligned};
use crate::allocator::scalar::{Alignment, DiagnosticError, HugeAlignment, RequestedSize};
use crate::allocator::thread_heap::{
    HeapToken, ThreadHeapLocal, ThreadHeapProbe, ThreadHeapPtr, ThreadScope,
};
use crate::allocator::tracking;
use crate::internal::{DEBUG_MODE, GUARDED_MODE, alloc_debug_assert};
use crate::pal::Pal;

/// How far a block at `addr` moves so that `addr + adjust + offset` is a
/// multiple of the power-of-two `alignment` (`alignAdjust` in
/// `formal/Rimalloc/Spec/Arith.lean`, which proves the result aligned, below
/// `alignment`, and within the over-allocated block).
#[inline]
pub(in crate::allocator) const fn align_adjust(
    addr: usize,
    offset: usize,
    alignment: usize,
) -> usize {
    let poffset = addr.wrapping_add(offset) & (alignment - 1);
    if poffset == 0 { 0 } else { alignment - poffset }
}

/// Whether plain `malloc` of `size` bytes is aligned to `alignment`.
///
/// Size classes of at least `MAX_ALIGN_SIZE` bytes are aligned to it, but
/// the smallest class is only word aligned, so an alignment above `size` needs
/// the aligned allocation path.
#[inline(always)]
pub(crate) const fn malloc_satisfies_alignment(size: usize, alignment: usize) -> bool {
    // Under `feature = "guarded"` with `RIMALLOC_GUARDED_PRECISE=1`, plain
    // `malloc` places the object at `guard_page - size`, which violates
    // `alignment` whenever `size` is not a multiple of `alignment`.
    if GUARDED_MODE && alignment > 1 && !size.is_multiple_of(alignment) {
        return false;
    }
    alignment <= MAX_ALIGN_SIZE && alignment <= size
}

#[inline]
fn malloc_is_naturally_aligned<P: Pal>(requested: RequestedSize, alignment: Alignment) -> bool {
    let size = requested.get();
    let alignment = alignment.get();
    if alignment > size {
        return false;
    }
    let bsize = rounded_alloc_size_typed::<P>(requested);
    let ok = (bsize <= PAGE_MAX_START_BLOCK_ALIGN2 && bsize.is_power_of_two())
        || (alignment == PAGE_OSPAGE_BLOCK_ALIGN2
            && bsize.is_multiple_of(PAGE_OSPAGE_BLOCK_ALIGN2))
        || (alignment <= PAGE_ALIGN / 4 && {
            let os_page_size = os::page_size::<P>();
            alignment == os_page_size && bsize.is_multiple_of(os_page_size)
        });
    if ok {
        alloc_debug_assert!((bsize & (alignment - 1)) == 0);
    }
    ok
}

// The two reports are out of line: formatted inline, their arguments gave
// every aligned allocation a stack frame, the hits too.
#[cold]
#[inline(never)]
fn report_alignment_not_power_of_two<P: Pal>(size: usize, alignment: usize) {
    error_message::<P>(
        DiagnosticError::Overflow,
        format_args!(
            "aligned allocation requires the alignment to be a power-of-two (size {size}, alignment {alignment})\n"
        ),
    );
}

#[cold]
#[inline(never)]
fn report_aligned_too_large<P: Pal>(size: usize, alignment: usize) {
    error_message::<P>(
        DiagnosticError::Overflow,
        format_args!(
            "aligned allocation request is too large (size {size}, alignment {alignment})\n"
        ),
    );
}

fn aligned_layout_or_report<P: Pal>(
    size: usize,
    alignment: usize,
    offset: usize,
    zeroed: Zeroed,
) -> Option<(LayoutRequest, Alignment)> {
    let Some(alignment) = Alignment::new(alignment) else {
        if DEBUG_MODE {
            report_alignment_not_power_of_two::<P>(size, alignment);
        }
        return None;
    };
    match LayoutRequest::aligned_at(size, alignment.get(), offset, zeroed) {
        Ok(layout) => Some((layout, alignment)),
        Err(_) => {
            report_aligned_too_large::<P>(size, alignment.get());
            None
        }
    }
}

impl HeapToken<'_> {
    fn alloc_guarded_aligned<P: Pal>(
        &mut self,
        layout: LayoutRequest,
        alignment: Alignment,
    ) -> Option<AllocatedBlock> {
        let size = layout.effective().get();
        let alignment = alignment.get();
        let zero = layout.zeroed().as_bool();
        alloc_debug_assert!(alignment > 0 && alignment < PAGE_MAX_OVERALLOC_ALIGN);
        if alignment >= PAGE_MAX_OVERALLOC_ALIGN
            || size > (MAX_ALLOC_SIZE - PADDING_SIZE - alignment)
        {
            error_message::<P>(
                DiagnosticError::Overflow,
                format_args!(
                    "(guarded) aligned allocation request is too large (size {size}, alignment {alignment})\n"
                ),
            );
            return None;
        }
        let oversize = size + alignment - 1;
        let base_block = self.alloc_guarded::<P>(oversize, zero)?;
        let base = base_block.as_c_void();
        let p = ptr_align_up(base, alignment);
        unsafe {
            tracking::mem_noaccess(base, p.addr() - base.addr());
        }
        alloc_debug_assert!(unsafe { free::usable_size::<P>(p) } >= size);
        alloc_debug_assert!(ptr_is_aligned(p, alignment));
        Some(AllocatedBlock::new(
            unsafe { core::ptr::NonNull::new_unchecked(p.cast::<u8>()) },
            0,
        ))
    }
}

impl ThreadHeapProbe<'_> {
    /// Allocates with guarded sampling paused, so an over-allocated aligned
    /// block is never itself a guarded one. The sentinel's sampling rate is zero,
    /// so it is never written.
    ///
    /// # Safety
    /// No page proof for a page of this heap (`AvailablePage`, `ActivePage`, `FullPage`,
    /// `LocalPage`, `AllFreePage`) may be live across the call: it can allocate from,
    /// retire, free or abandon any of the heap's pages. Registered callbacks must not
    /// unwind or reenter, and no teardown may race it.
    #[inline]
    unsafe fn alloc_unguarded<P: Pal>(self, size: usize, zero: bool) -> Option<AllocatedBlock> {
        let theap_ptr = self.ptr();
        // The caller has already decided this request is not guarded. Its inner
        // allocation is larger and must not be sampled again: the caller aligns
        // inside the block, which a guarded block does not allow.
        // SAFETY: a probe's sampler is readable. Only a nonzero rate is written,
        // which the read-only sentinel never has.
        #[cfg(feature = "guarded")]
        let rate = unsafe {
            let guarded_ptr = theap_ptr.as_ref().guarded_ptr();
            let rate = (&*guarded_ptr).sample_rate();
            if rate != 0 {
                (*guarded_ptr).set_sample_rate(0);
            }
            rate
        };
        // `alloc_fast`, not `theap_alloc`: small sizes pop from the direct pages
        // inline and the rest go straight to the generic path, as C's
        // over-allocation does, without `theap_alloc`'s framed calls.
        // SAFETY: forwarded from this function's contract.
        let block = unsafe { theap_ptr.alloc_fast::<P, Option<AllocatedBlock>>(size, zero) };
        #[cfg(feature = "guarded")]
        if rate != 0 {
            unsafe { (*theap_ptr.as_ref().guarded_ptr()).set_sample_rate(rate) };
        }
        block
    }

    /// # Safety
    /// No page proof for a page of this heap (`AvailablePage`, `ActivePage`, `FullPage`,
    /// `LocalPage`, `AllFreePage`) may be live across the call: it can allocate from,
    /// retire, free or abandon any of the heap's pages. Registered callbacks must not
    /// unwind or reenter, and no teardown may race it.
    unsafe fn alloc_aligned_by_overallocating<P: Pal>(
        self,
        layout: LayoutRequest,
        alignment: Alignment,
        offset: usize,
    ) -> Option<AllocatedBlock> {
        let size = layout.requested().get();
        let alignment_raw = alignment.get();
        let zero = layout.zeroed().as_bool();
        alloc_debug_assert!(size <= (MAX_ALLOC_SIZE - PADDING_SIZE));

        let block = if alignment_raw > PAGE_MAX_OVERALLOC_ALIGN {
            if offset != 0 {
                error_message::<P>(
                    DiagnosticError::Overflow,
                    format_args!(
                        "aligned allocation with a large alignment cannot be used with an alignment offset (size {size}, alignment {alignment_raw}, offset {offset})\n"
                    ),
                );
                return None;
            }
            let oversize = if size <= SMALL_SIZE_MAX {
                SMALL_SIZE_MAX + 1
            } else {
                size
            };
            unsafe {
                self.ptr()
                    .alloc_ex::<P>(oversize, zero, HugeAlignment::new(alignment))
            }?
        } else {
            alloc_debug_assert!(
                size <= (MAX_ALLOC_SIZE - PADDING_SIZE)
                    && alignment_raw <= PAGE_MAX_OVERALLOC_ALIGN
            );
            alloc_debug_assert!(size < usize::MAX - alignment_raw);
            let oversize = usize::max(size, MAX_ALIGN_SIZE) + alignment_raw - 1;
            // SAFETY: forwarded from this function's contract: no page proof of the heap is live.
            unsafe { self.alloc_unguarded::<P>(oversize, zero) }?
        };
        let p = block.as_c_void();

        let adjust = align_adjust(p.addr(), offset, alignment_raw);
        alloc_debug_assert!(adjust < alignment_raw);
        if adjust == 0 {
            alloc_debug_assert!(
                unsafe {
                    page_map::lookup::<P, _>(p)
                        .unwrap_unchecked()
                        .as_live()
                        .usable_block_size()
                }
                .get()
                    >= size
            );
            alloc_debug_assert!(p.addr().wrapping_add(offset).is_multiple_of(alignment_raw));
            alloc_debug_assert!(unsafe { free::usable_size::<P>(p) } >= size);
            return Some(block);
        }

        let aligned_ptr = unsafe { block.ptr.add(adjust) };
        let aligned_p = aligned_ptr.as_ptr().cast::<c_void>();
        let page_ptr = unsafe { page_map::lookup::<P, _>(p).unwrap_unchecked() };
        let block_ptr = BlockPtr::from_non_null(block.ptr.cast());
        // SAFETY: `p` is a live allocation owned by this caller, so its page stays
        // live even if the allocation filled and abandoned it (`markInterior`).
        let page = unsafe { page_ptr.as_live() };
        page.mark_has_interior_pointers();
        model_event!(
            Interior,
            page_ptr.as_ptr().addr(),
            crate::allocator::model_trace::block_index(&page, p.cast()),
            adjust
        );
        if GUARDED_MODE && adjust >= size_of::<Block>() {
            unsafe {
                BlockTag::write_aligned_to(block_ptr);
            }
        }
        // SAFETY: the block is the unguarded allocation this thread just made.
        let live = unsafe { LiveBlock::new_unchecked(page, block_ptr, false) };
        live.shrink_padding(adjust + size);

        alloc_debug_assert!(page.usable_block_size().get() >= adjust + size);
        alloc_debug_assert!(
            aligned_p
                .addr()
                .wrapping_add(offset)
                .is_multiple_of(alignment_raw)
        );
        alloc_debug_assert!(unsafe { free::usable_size::<P>(aligned_p) } >= size);
        alloc_debug_assert!(
            unsafe { free::usable_size::<P>(p) }
                == unsafe { free::usable_size::<P>(aligned_p) } + adjust
        );

        let usable_size = live.usable_size::<P>().get().saturating_sub(adjust);
        unsafe { tracking::mem_noaccess(p, adjust) };
        Some(AllocatedBlock::new(aligned_ptr, usable_size))
    }

    /// Out of line, so the over-allocating path stays out of
    /// [`ThreadHeapProbe::alloc_aligned_request`]'s fast path.
    ///
    /// # Safety
    /// No page proof for a page of this heap (`AvailablePage`, `ActivePage`, `FullPage`,
    /// `LocalPage`, `AllFreePage`) may be live across the call: it can allocate from,
    /// retire, free or abandon any of the heap's pages. Registered callbacks must not
    /// unwind or reenter, and no teardown may race it.
    #[inline(never)]
    unsafe fn alloc_aligned_slow<P: Pal>(
        self,
        layout: LayoutRequest,
        alignment: Alignment,
        offset: usize,
    ) -> Option<AllocatedBlock> {
        let size = layout.requested().get();
        let alignment_raw = alignment.get();
        if size > (MAX_ALLOC_SIZE - PADDING_SIZE) {
            error_message::<P>(
                DiagnosticError::Overflow,
                format_args!(
                    "aligned allocation request is too large (size {size}, alignment {alignment_raw})\n"
                ),
            );
            return None;
        }

        if offset == 0 && malloc_is_naturally_aligned::<P>(layout.requested(), alignment) {
            let zero = layout.zeroed().as_bool();
            // SAFETY: forwarded from this function's contract: no page proof of the heap is live.
            let block = unsafe { self.alloc_unguarded::<P>(size, zero) }?;
            let p = block.as_c_void();
            alloc_debug_assert!(p.addr().is_multiple_of(alignment_raw));
            if (p.addr() & (alignment_raw - 1)) == 0 {
                return Some(block);
            }
            alloc_debug_assert!(false);
            unsafe { free::free::<P>(p) };
        }

        // SAFETY: forwarded from this function's contract: no page proof of the heap is live.
        unsafe { self.alloc_aligned_by_overallocating::<P>(layout, alignment, offset) }
    }

    /// # Safety
    /// No page proof for a page of this heap (`AvailablePage`, `ActivePage`, `FullPage`,
    /// `LocalPage`, `AllFreePage`) may be live across the call: it can allocate from,
    /// retire, free or abandon any of the heap's pages. Registered callbacks must not
    /// unwind or reenter, and no teardown may race it.
    unsafe fn alloc_aligned_request<P: Pal>(
        self,
        layout: LayoutRequest,
        alignment: Alignment,
        offset: usize,
    ) -> Option<AllocatedBlock> {
        #[cfg(feature = "guarded")]
        let scope = ThreadScope::new();
        let size = layout.requested().get();
        let alignment_raw = alignment.get();
        let zeroed = layout.zeroed();
        let zero = zeroed.as_bool();

        // Guarded sampling reads and suspends the heap's sampling state, so an
        // uninitialized thread is initialized here, once, for every path below.
        #[cfg(feature = "guarded")]
        let theap = {
            let resolved = unsafe { resolve_theap_or_default::<P>(Some(self.ptr())) }?;
            unsafe { ThreadHeapLocal::new_unchecked(&scope, resolved) }.probe()
        };
        #[cfg(not(feature = "guarded"))]
        let theap = self;

        if GUARDED_MODE
            && offset == 0
            && alignment_raw < PAGE_MAX_OVERALLOC_ALIGN
            && theap.should_guard(layout.effective())
        {
            // The sentinel never samples, so a guarded decision means an
            // initialized heap.
            let Some(local) = theap.local() else {
                alloc_debug_assert!(false);
                return None;
            };
            // SAFETY: forwarded from this function's contract: the current thread's heap, with
            // no token or page proof of it live.
            let mut token = unsafe { HeapToken::new(local) };
            return token.alloc_guarded_aligned::<P>(layout, alignment);
        }

        if size <= SMALL_SIZE_MAX && alignment_raw <= size {
            let align_mask = alignment_raw - 1;
            let padded = layout.padded();
            let available = unsafe { theap.available_small_page(padded) };
            if let Some((local, available)) = available {
                let page_ptr = available.held();
                let free = page_ptr.free_raw();
                if free.addr().wrapping_add(offset) & align_mask == 0 {
                    // SAFETY: `available` came from `theap`'s direct cache in
                    // this exclusive local allocation epoch; its padded size fits the
                    // selected live page.
                    let block = unsafe { local.alloc_from_page::<P>(available, padded, zeroed) };
                    alloc_debug_assert!(
                        block
                            .as_ptr()
                            .addr()
                            .wrapping_add(offset)
                            .is_multiple_of(alignment_raw)
                    );
                    unsafe { tracking::malloc::<P, _>(block.as_c_void(), size, zero) };
                    return Some(block);
                }
            }
        }

        // SAFETY: forwarded from this function's contract; the direct-cache proof, if any,
        // was consumed or dropped above.
        unsafe { theap.alloc_aligned_slow::<P>(layout, alignment, offset) }
    }
}

impl ThreadHeapPtr {
    /// Out of line: inlined, its overflow report gives the caller's fast path a
    /// stack frame.
    ///
    /// # Safety
    /// `self` must be the current thread's default thread heap (or its empty
    /// sentinel) or a heap's current-thread thread heap. `alignment` must be a
    /// non-zero power of two.
    #[inline(never)]
    unsafe fn alloc_aligned_at<P: Pal>(
        self,
        size: usize,
        alignment: usize,
        offset: usize,
        zero: bool,
    ) -> Option<AllocatedBlock> {
        let scope = ThreadScope::new();
        let (layout, alignment) =
            aligned_layout_or_report::<P>(size, alignment, offset, Zeroed::from_bool(zero))?;
        let theap = unsafe { ThreadHeapProbe::new_unchecked(&scope, self) };
        // SAFETY: no page proof of this heap is live here.
        unsafe { theap.alloc_aligned_request::<P>(layout, alignment, offset) }
    }
}

/// # Safety
/// `alignment` must be valid for aligned allocation. Returned memory must be released through this
/// allocator.
#[cfg(any(
    test,
    feature = "bench",
    rimalloc_export_cxx_aliases,
    rimalloc_export_libc_aliases,
    rimalloc_osx_interpose
))]
pub unsafe fn alloc_aligned<P: Pal>(size: usize, alignment: usize) -> *mut c_void {
    unsafe { alloc_aligned_raw::<P>(size, alignment, false) }
}

/// # Safety
/// `alignment` must be valid for aligned allocation. Returned memory must be released through this
/// allocator.
pub unsafe fn zalloc_aligned<P: Pal>(size: usize, alignment: usize) -> *mut c_void {
    unsafe { alloc_aligned_raw::<P>(size, alignment, true) }
}

#[inline(always)]
fn can_use_unaligned_realloc(
    p: *const c_void,
    newsize: usize,
    alignment: usize,
    offset: usize,
) -> bool {
    alignment.is_power_of_two()
        && alignment <= size_of::<usize>()
        && offset == 0
        && (p.is_null() || p.addr().is_multiple_of(alignment))
        && (!GUARDED_MODE || alignment <= 1 || newsize.is_multiple_of(alignment))
}

impl ThreadHeapPtr {
    unsafe fn realloc_aligned_at<P: Pal>(
        self,
        p: *mut c_void,
        newsize: usize,
        alignment: usize,
        offset: usize,
        zeroed: Zeroed,
        shrink: ShrinkPolicy,
    ) -> Option<ReallocOutcome> {
        let scope = ThreadScope::new();
        if can_use_unaligned_realloc(p, newsize, alignment, offset) {
            let layout = malloc_layout_or_report::<P>(newsize, zeroed)?;
            return unsafe { self.realloc_layout::<P>(p, layout, shrink) };
        }
        let (layout, alignment_typed) =
            aligned_layout_or_report::<P>(newsize, alignment, offset, zeroed)?;
        let old = match unsafe { resolve_realloc_target::<P>(p) } {
            ReallocTarget::Fresh => {
                let theap = unsafe { ThreadHeapProbe::new_unchecked(&scope, self) };
                // SAFETY: no page proof of this heap is live here.
                let block =
                    unsafe { theap.alloc_aligned_request::<P>(layout, alignment_typed, offset) }?;
                return Some(ReallocOutcome::Moved {
                    block,
                    old_usable: 0,
                });
            }
            ReallocTarget::Existing(old) => old,
            ReallocTarget::Invalid => return None,
        };
        let theap_ptr = unsafe { resolve_theap_or_default::<P>(Some(self)) }?;
        let size = old.usable().get();
        if newsize <= size
            && (shrink == ShrinkPolicy::KeepInPlace || newsize >= (size / 2))
            && newsize > 0
            && p.addr().wrapping_add(offset).is_multiple_of(alignment)
            && unsafe { Some(old.page().as_live().heap()) == theap_ptr.as_ref().heap() }
        {
            return Some(ReallocOutcome::InPlace {
                block: AllocatedBlock::new(old.ptr().as_non_null(), size),
            });
        }

        let theap_local = unsafe { ThreadHeapLocal::new_unchecked(&scope, theap_ptr) };
        unsafe {
            finish_realloc_move::<P>(Some(old), layout, |dest_layout| {
                theap_local
                    .probe()
                    .alloc_aligned_request::<P>(dest_layout, alignment_typed, offset)
            })
        }
    }
}

/// Internal default-heap aligned allocation returning both pointer and block
/// usable size without a secondary page-map lookup.
///
/// # Safety
/// `alignment` must be a non-zero power of two. Returned pointers must be freed
/// through this allocator.
#[inline]
pub(crate) unsafe fn alloc_aligned_with_usable<P: Pal>(
    size: usize,
    alignment: usize,
    zero: bool,
) -> Option<AllocatedBlock> {
    unsafe { default_theap::<P>().alloc_aligned_at::<P>(size, alignment, 0, zero) }
}

/// [`alloc_aligned_with_usable`] for entry points that return a bare pointer.
///
/// Out of line and returning in one register, so those entry points tail-call
/// it and need no stack frame.
///
/// # Safety
/// Same contract as `alloc_aligned_with_usable`.
#[inline(never)]
pub(crate) unsafe fn alloc_aligned_raw<P: Pal>(
    size: usize,
    alignment: usize,
    zero: bool,
) -> *mut c_void {
    unsafe { alloc_aligned_with_usable::<P>(size, alignment, zero) }
        .map_or(core::ptr::null_mut(), AllocatedBlock::as_c_void)
}

impl HeapRef<'_> {
    /// Internal isolated-heap aligned allocation returning both pointer and block
    /// usable size without a secondary page-map lookup.
    ///
    /// # Safety
    /// `alignment` must be a non-zero power of two, and no token or page proof
    /// of this heap's thread heap may be live on the calling thread.
    #[inline]
    pub(crate) unsafe fn alloc_aligned_with_usable<P: Pal>(
        self,
        size: usize,
        alignment: usize,
        zero: bool,
    ) -> Option<AllocatedBlock> {
        let theap = self.theap::<P>()?;
        // SAFETY: the lookup returns the calling thread's live thread heap; the
        // rest is the caller's contract.
        unsafe { theap.alloc_aligned_at::<P>(size, alignment, 0, zero) }
    }

    /// Internal isolated-heap aligned reallocation returning pre/post usable sizes.
    ///
    /// # Safety
    /// `p` must be null or a live allocation belonging to `self`, `alignment`
    /// must be a non-zero power of two, and no token or page proof of this
    /// heap's thread heap may be live on the calling thread.
    #[inline]
    pub(crate) unsafe fn realloc_aligned_with_usable<P: Pal>(
        self,
        p: *mut c_void,
        newsize: usize,
        alignment: usize,
        zeroed: Zeroed,
        shrink: ShrinkPolicy,
    ) -> Option<ReallocOutcome> {
        let theap = self.theap::<P>()?;
        // SAFETY: the lookup returns the calling thread's live thread heap; the
        // rest is the caller's contract.
        unsafe { theap.realloc_aligned_at::<P>(p, newsize, alignment, 0, zeroed, shrink) }
    }
}

/// Internal default-heap aligned reallocation returning pre/post usable sizes.
///
/// # Safety
/// `p` must be null or a live allocation returned by this allocator, and
/// `alignment` must be a non-zero power of two.
#[inline]
pub(crate) unsafe fn realloc_aligned_with_usable<P: Pal>(
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
    zeroed: Zeroed,
    shrink: ShrinkPolicy,
) -> Option<ReallocOutcome> {
    unsafe {
        default_theap::<P>().realloc_aligned_at::<P>(p, newsize, alignment, 0, zeroed, shrink)
    }
}

/// # Safety
/// `p` must be null or a pointer previously returned by this allocator, and `alignment` must be
/// valid for aligned allocation.
#[cfg(feature = "bench")]
pub unsafe fn realloc_aligned<P: Pal>(
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
) -> *mut c_void {
    unsafe {
        default_theap::<P>().realloc_aligned_at::<P>(
            p,
            newsize,
            alignment,
            0,
            Zeroed::No,
            ShrinkPolicy::MayShrink,
        )
    }
    .map_or(core::ptr::null_mut(), ReallocOutcome::as_c_void)
}

/// # Safety
/// Returned memory must be released through this allocator.
#[cfg(any(all(test, not(miri)), rimalloc_export_msvc_aliases))]
pub(crate) unsafe fn alloc_aligned_at<P: Pal>(
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    unsafe { default_theap::<P>().alloc_aligned_at::<P>(size, alignment, offset, false) }
        .map_or(core::ptr::null_mut(), AllocatedBlock::as_c_void)
}

/// # Safety
/// `p` must be null or a pointer previously returned by this allocator.
#[cfg(rimalloc_export_msvc_aliases)]
pub(crate) unsafe fn realloc_aligned_at<P: Pal>(
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    unsafe {
        default_theap::<P>().realloc_aligned_at::<P>(
            p,
            newsize,
            alignment,
            offset,
            Zeroed::No,
            ShrinkPolicy::MayShrink,
        )
    }
    .map_or(core::ptr::null_mut(), ReallocOutcome::as_c_void)
}

/// # Safety
/// `p` must be null or a pointer previously returned by this allocator.
#[cfg(rimalloc_export_msvc_aliases)]
pub(crate) unsafe fn recalloc_aligned_at<P: Pal>(
    p: *mut c_void,
    count: usize,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    let Some(layout) = calloc_layout_or_report::<P>(count, size) else {
        return core::ptr::null_mut();
    };
    unsafe {
        default_theap::<P>().realloc_aligned_at::<P>(
            p,
            layout.requested().get(),
            alignment,
            offset,
            Zeroed::Yes,
            ShrinkPolicy::MayShrink,
        )
    }
    .map_or(core::ptr::null_mut(), ReallocOutcome::as_c_void)
}
