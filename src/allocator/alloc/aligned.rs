//! Aligned allocation and reallocation algorithms.

use core::ffi::c_void;
use core::mem::size_of;

use crate::allocator::alloc::{page_alloc, theap_alloc, theap_alloc_ex, theap_alloc_guarded};
use crate::allocator::block::{Block, BlockPtr};
use crate::allocator::config::{
    MAX_ALIGN_SIZE, PAGE_MAX_OVERALLOC_ALIGN, PAGE_MAX_START_BLOCK_ALIGN2, SMALL_SIZE_MAX,
};
use crate::allocator::free::shrink_padding;
use crate::allocator::heap::HeapPtr;
use crate::allocator::init::{default_theap, heap_theap};
use crate::allocator::layout::{AllocatedBlock, ShrinkPolicy, Zeroed};
use crate::allocator::options::error_message;
use crate::allocator::page::{
    MAX_ALLOC_SIZE, PADDING_SIZE, PAGE_OSPAGE_BLOCK_ALIGN2, rounded_alloc_size_typed,
};
use crate::allocator::page_map::lookup_page;
use crate::allocator::ptr::{ptr_align_up, ptr_is_aligned};
use crate::allocator::scalar::DiagnosticError;
use crate::allocator::thread_heap::should_guard_allocation;
use crate::allocator::thread_heap::{ThreadHeapLocal, ThreadHeapPtr};
use crate::allocator::tracking::{track_malloc, track_mem_noaccess};
use crate::internal::{GUARDED_MODE, alloc_debug_assert};

/// Whether plain `malloc` of `size` bytes is aligned to `alignment`.
///
/// Size classes of at least `MAX_ALIGN_SIZE` bytes are aligned to it, but
/// the smallest class is only word aligned, so an alignment above `size` needs
/// the aligned allocation path.
#[inline(always)]
pub(crate) const fn malloc_satisfies_alignment(size: usize, alignment: usize) -> bool {
    // Under `feature = "guarded"` with `MIMALLOC_GUARDED_PRECISE=1`, plain
    // `malloc` places the object at `guard_page - size`, which violates
    // `alignment` whenever `size` is not a multiple of `alignment`.
    if crate::internal::GUARDED_MODE && alignment > 1 && !size.is_multiple_of(alignment) {
        return false;
    }
    alignment <= MAX_ALIGN_SIZE && alignment <= size
}

#[inline]
fn malloc_is_naturally_aligned(
    size: crate::allocator::scalar::RequestedSize,
    alignment: crate::allocator::scalar::Alignment,
) -> bool {
    let requested = size;
    let size = requested.get();
    let alignment = alignment.get();
    if alignment > size {
        return false;
    }
    let bsize = rounded_alloc_size_typed(requested);
    let ok = (bsize <= PAGE_MAX_START_BLOCK_ALIGN2 && bsize.is_power_of_two())
        || (alignment == PAGE_OSPAGE_BLOCK_ALIGN2
            && bsize.is_multiple_of(PAGE_OSPAGE_BLOCK_ALIGN2))
        || (alignment <= crate::allocator::config::PAGE_ALIGN / 4 && {
            let os_page_size = crate::allocator::os::os_page_size_typed().get();
            alignment == os_page_size && bsize.is_multiple_of(os_page_size)
        });
    if ok {
        alloc_debug_assert!((bsize & (alignment - 1)) == 0);
    }
    ok
}

fn aligned_layout_or_report(
    size: usize,
    alignment: usize,
    offset: usize,
    zero: bool,
) -> Option<(
    crate::allocator::layout::LayoutRequest,
    crate::allocator::scalar::Alignment,
)> {
    let Some(alignment) = crate::allocator::scalar::Alignment::new(alignment) else {
        if crate::internal::DEBUG_MODE {
            error_message(
                DiagnosticError::Overflow,
                format_args!(
                    "aligned allocation requires the alignment to be a power-of-two (size {size}, alignment {alignment})\n"
                ),
            );
        }
        return None;
    };
    let zeroed = crate::allocator::layout::Zeroed::from_bool(zero);
    match crate::allocator::layout::LayoutRequest::aligned_at(size, alignment.get(), offset, zeroed)
    {
        Ok(layout) => Some((layout, alignment)),
        Err(_) => {
            error_message(
                DiagnosticError::Overflow,
                format_args!(
                    "aligned allocation request is too large (size {size}, alignment {})\n",
                    alignment.get()
                ),
            );
            None
        }
    }
}

/// # Safety
/// `theap` must be initialized and local to the current thread.
/// `alignment` must be valid for aligned allocation.
unsafe fn theap_alloc_guarded_aligned(
    theap: crate::allocator::thread_heap::ThreadHeapLocal,
    layout: crate::allocator::layout::LayoutRequest,
    alignment: crate::allocator::scalar::Alignment,
) -> Option<AllocatedBlock> {
    let size = layout.effective().get();
    let alignment = alignment.get();
    let zero = layout.zeroed() == crate::allocator::layout::Zeroed::Yes;
    alloc_debug_assert!(alignment > 0 && alignment < PAGE_MAX_OVERALLOC_ALIGN);
    if alignment >= PAGE_MAX_OVERALLOC_ALIGN || size > (MAX_ALLOC_SIZE - PADDING_SIZE - alignment) {
        error_message(
            DiagnosticError::Overflow,
            format_args!(
                "(guarded) aligned allocation request is too large (size {size}, alignment {alignment})\n"
            ),
        );
        return None;
    }
    let oversize = size + alignment - 1;
    let base_block = unsafe { theap_alloc_guarded(theap, oversize, zero) }?;
    let base = base_block.as_c_void();
    let p = ptr_align_up(base, alignment);
    unsafe {
        track_mem_noaccess(base, p.addr() - base.addr());
    }
    alloc_debug_assert!(unsafe { crate::allocator::free::usable_size(p) } >= size);
    alloc_debug_assert!(ptr_is_aligned(p, alignment));
    Some(AllocatedBlock::new(
        unsafe { core::ptr::NonNull::new_unchecked(p.cast::<u8>()) },
        0,
    ))
}

#[inline]
/// # Safety
/// `theap` must point to the current thread's heap or an immutable empty
/// sentinel; under `guarded` it must be initialized, as
/// [`theap_alloc_aligned_request`] ensures.
unsafe fn theap_alloc_unguarded(
    theap: ThreadHeapLocal,
    size: usize,
    zero: bool,
) -> Option<crate::allocator::layout::AllocatedBlock> {
    let theap_ptr = theap.ptr();
    // The caller has already decided this request is not guarded. Its inner
    // allocation is larger and must not be sampled again: the caller aligns
    // inside the block, which a guarded block does not allow.
    // SAFETY: `theap` is the caller's live local thread heap. Only a nonzero
    // rate is written, which the constant empty thread heap never has.
    #[cfg(feature = "guarded")]
    let rate = unsafe {
        let theap_raw = theap_ptr.as_ptr();
        alloc_debug_assert!(theap_ptr.is_initialized());
        let rate = (*theap_raw).guarded.sample_rate();
        if rate != 0 {
            (*theap_raw).guarded.set_sample_rate(0);
        }
        rate
    };
    let block = unsafe { theap_alloc(theap_ptr, size, zero) };
    #[cfg(feature = "guarded")]
    if rate != 0 {
        unsafe { (*theap_ptr.as_ptr()).guarded.set_sample_rate(rate) };
    }
    block
}

/// # Safety
/// `theap` must be the current thread's heap or its empty sentinel, and
/// `alignment` a non-zero power of two.
unsafe fn theap_alloc_aligned_by_overallocating(
    theap: crate::allocator::thread_heap::ThreadHeapLocal,
    layout: crate::allocator::layout::LayoutRequest,
    alignment: crate::allocator::scalar::Alignment,
    offset: usize,
) -> Option<crate::allocator::layout::AllocatedBlock> {
    let size = layout.requested().get();
    let alignment_raw = alignment.get();
    let zero = layout.zeroed() == crate::allocator::layout::Zeroed::Yes;
    alloc_debug_assert!(size <= (MAX_ALLOC_SIZE - PADDING_SIZE));

    let block = if alignment_raw > PAGE_MAX_OVERALLOC_ALIGN {
        if offset != 0 {
            error_message(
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
        unsafe { theap_alloc_ex(theap.ptr(), oversize, zero, Some(alignment)) }?
    } else {
        alloc_debug_assert!(
            size <= (MAX_ALLOC_SIZE - PADDING_SIZE) && alignment_raw <= PAGE_MAX_OVERALLOC_ALIGN
        );
        alloc_debug_assert!(size < usize::MAX - alignment_raw);
        let oversize = usize::max(size, MAX_ALIGN_SIZE) + alignment_raw - 1;
        unsafe { theap_alloc_unguarded(theap, oversize, zero) }?
    };
    let p = block.as_c_void();

    let align_mask = alignment_raw - 1;
    let poffset = p.addr().wrapping_add(offset) & align_mask;
    let adjust = if poffset == 0 {
        0
    } else {
        alignment_raw - poffset
    };
    alloc_debug_assert!(adjust < alignment_raw);
    if adjust == 0 {
        alloc_debug_assert!(
            unsafe { lookup_page(p).unwrap_unchecked().usable_block_size() }.get() >= size
        );
        alloc_debug_assert!(p.addr().wrapping_add(offset).is_multiple_of(alignment_raw));
        alloc_debug_assert!(unsafe { crate::allocator::free::usable_size(p) } >= size);
        return Some(block);
    }

    let aligned_ptr = unsafe { block.ptr.add(adjust) };
    let aligned_p = aligned_ptr.as_ptr().cast::<c_void>();
    let page_ptr = unsafe { lookup_page(p).unwrap_unchecked() };
    let block_ptr = BlockPtr::from_non_null(block.ptr.cast());
    unsafe { page_ptr.set_has_interior_pointers(true) };
    if GUARDED_MODE && adjust >= size_of::<Block>() {
        unsafe {
            crate::allocator::block::BlockTag::write_aligned_to(block_ptr);
        }
    }
    unsafe { shrink_padding(page_ptr, block_ptr, adjust + size) };

    alloc_debug_assert!(unsafe { page_ptr.usable_block_size() }.get() >= adjust + size);
    alloc_debug_assert!(
        aligned_p
            .addr()
            .wrapping_add(offset)
            .is_multiple_of(alignment_raw)
    );
    alloc_debug_assert!(unsafe { crate::allocator::free::usable_size(aligned_p) } >= size);
    alloc_debug_assert!(
        unsafe { crate::allocator::free::usable_size(p) }
            == unsafe { crate::allocator::free::usable_size(aligned_p) } + adjust
    );

    let usable_size =
        unsafe { crate::allocator::free::page_usable_size_of(page_ptr, block_ptr, false) }
            .checked_sub(adjust)
            .map_or(0, crate::allocator::scalar::UsableSize::get);
    unsafe { track_mem_noaccess(p, adjust) };
    Some(crate::allocator::layout::AllocatedBlock::new(
        aligned_ptr,
        usable_size,
    ))
}

/// Out of line, so the over-allocating path stays out of
/// [`theap_alloc_aligned_request`]'s fast path.
///
/// # Safety
/// `theap` must be the current thread's heap or its empty sentinel, and
/// `alignment` a non-zero power of two.
#[inline(never)]
unsafe fn theap_alloc_aligned_slow(
    theap: crate::allocator::thread_heap::ThreadHeapLocal,
    layout: crate::allocator::layout::LayoutRequest,
    alignment: crate::allocator::scalar::Alignment,
    offset: usize,
) -> Option<crate::allocator::layout::AllocatedBlock> {
    let size = layout.requested().get();
    let alignment_raw = alignment.get();
    if size > (MAX_ALLOC_SIZE - PADDING_SIZE) {
        error_message(
            DiagnosticError::Overflow,
            format_args!(
                "aligned allocation request is too large (size {size}, alignment {alignment_raw})\n"
            ),
        );
        return None;
    }

    if offset == 0 && malloc_is_naturally_aligned(layout.requested(), alignment) {
        let zero = layout.zeroed() == crate::allocator::layout::Zeroed::Yes;
        let block = unsafe { theap_alloc_unguarded(theap, size, zero) }?;
        let p = block.as_c_void();
        alloc_debug_assert!((p as usize).is_multiple_of(alignment_raw));
        if ((p as usize) & (alignment_raw - 1)) == 0 {
            return Some(block);
        }
        alloc_debug_assert!(false);
        unsafe { crate::allocator::free::free(p) };
    }

    unsafe { theap_alloc_aligned_by_overallocating(theap, layout, alignment, offset) }
}

/// Out of line: inlined, its overflow report gives the caller's fast path a
/// stack frame.
///
/// # Safety
/// `theap` must be the current thread's default thread heap (or its empty
/// sentinel) or a heap's current-thread thread heap. `alignment` must be a
/// non-zero power of two.
#[inline(never)]
unsafe fn theap_alloc_aligned_at(
    theap: ThreadHeapPtr,
    size: usize,
    alignment: usize,
    offset: usize,
    zero: bool,
) -> Option<AllocatedBlock> {
    let (layout, alignment) = aligned_layout_or_report(size, alignment, offset, zero)?;
    let theap = unsafe { ThreadHeapLocal::new_unchecked(theap) };
    unsafe { theap_alloc_aligned_request(theap, layout, alignment, offset) }
}

/// # Safety
/// `theap` must be the current thread's heap or its empty sentinel.
unsafe fn theap_alloc_aligned_request(
    theap: ThreadHeapLocal,
    layout: crate::allocator::layout::LayoutRequest,
    alignment: crate::allocator::scalar::Alignment,
    offset: usize,
) -> Option<AllocatedBlock> {
    let size = layout.requested().get();
    let alignment_raw = alignment.get();
    let zeroed = layout.zeroed();
    let zero = zeroed == crate::allocator::layout::Zeroed::Yes;

    // Guarded sampling reads and suspends the heap's sampling state, so an
    // uninitialized thread is initialized here, once, for every path below.
    #[cfg(feature = "guarded")]
    let theap = {
        let resolved =
            unsafe { crate::allocator::page::resolve_theap_or_default(Some(theap.ptr())) }?;
        unsafe { ThreadHeapLocal::new_unchecked(resolved) }
    };

    if GUARDED_MODE
        && offset == 0
        && alignment_raw < PAGE_MAX_OVERALLOC_ALIGN
        && unsafe { should_guard_allocation(theap, layout.effective()) }
    {
        return unsafe { theap_alloc_guarded_aligned(theap, layout, alignment) };
    }

    if size <= SMALL_SIZE_MAX && alignment_raw <= size {
        let align_mask = alignment_raw - 1;
        let padded = layout.padded();
        let available =
            unsafe { crate::allocator::thread_heap::theap_available_small_page(theap, padded) };
        if let Some(available) = available {
            let page_ptr = available.page();
            let free = unsafe { page_ptr.free_raw() };
            if free.addr().wrapping_add(offset) & align_mask == 0 {
                // SAFETY: `available` came from `theap`'s direct cache in
                // this exclusive local allocation epoch; its padded size fits the
                // selected live page.
                let block = unsafe { page_alloc(theap, available, padded, zeroed) };
                alloc_debug_assert!(
                    block
                        .as_ptr()
                        .addr()
                        .wrapping_add(offset)
                        .is_multiple_of(alignment_raw)
                );
                unsafe { track_malloc(block.as_c_void(), size, zero) };
                return Some(block);
            }
        }
    }

    unsafe { theap_alloc_aligned_slow(theap, layout, alignment, offset) }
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
pub unsafe fn alloc_aligned(size: usize, alignment: usize) -> *mut c_void {
    unsafe { alloc_aligned_raw(size, alignment, false) }
}

/// # Safety
/// `alignment` must be valid for aligned allocation. Returned memory must be released through this
/// allocator.
pub unsafe fn zalloc_aligned(size: usize, alignment: usize) -> *mut c_void {
    unsafe { alloc_aligned_raw(size, alignment, true) }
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
        && (p.is_null() || (p as usize).is_multiple_of(alignment))
        && (!GUARDED_MODE || alignment <= 1 || newsize.is_multiple_of(alignment))
}

unsafe fn theap_realloc_aligned_at(
    theap: ThreadHeapPtr,
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
    offset: usize,
    zeroed: Zeroed,
    shrink: ShrinkPolicy,
) -> Option<crate::allocator::layout::ReallocOutcome> {
    if can_use_unaligned_realloc(p, newsize, alignment, offset) {
        let layout = crate::allocator::alloc::malloc_layout_or_report(newsize, zeroed.as_bool())?;
        return unsafe { crate::allocator::alloc::theap_realloc_layout(theap, p, layout, shrink) };
    }
    let (layout, alignment_typed) =
        aligned_layout_or_report(newsize, alignment, offset, zeroed.as_bool())?;
    let old = match unsafe { crate::allocator::alloc::resolve_realloc_target(p) } {
        crate::allocator::alloc::ReallocTarget::Fresh => {
            let theap = unsafe { ThreadHeapLocal::new_unchecked(theap) };
            let block =
                unsafe { theap_alloc_aligned_request(theap, layout, alignment_typed, offset) }?;
            return Some(crate::allocator::layout::ReallocOutcome::Moved {
                block,
                old_usable: 0,
            });
        }
        crate::allocator::alloc::ReallocTarget::Existing(old) => old,
        crate::allocator::alloc::ReallocTarget::Invalid => return None,
    };
    let theap_ptr = unsafe { crate::allocator::page::resolve_theap_or_default(Some(theap)) }?;
    let size = old.usable().get();
    if newsize <= size
        && (shrink == ShrinkPolicy::KeepInPlace || newsize >= size.div_ceil(2))
        && newsize > 0
        && (p as usize).wrapping_add(offset).is_multiple_of(alignment)
        && unsafe { Some(old.page().heap()) == theap_ptr.heap() }
    {
        return Some(crate::allocator::layout::ReallocOutcome::InPlace {
            block: AllocatedBlock::new(old.ptr().as_non_null(), size),
        });
    }

    let theap_local = unsafe { ThreadHeapLocal::new_unchecked(theap_ptr) };
    unsafe {
        crate::allocator::alloc::finish_realloc_move(Some(old), layout, |dest_layout| {
            theap_alloc_aligned_request(theap_local, dest_layout, alignment_typed, offset)
        })
    }
}

/// Internal default-heap aligned allocation returning both pointer and block
/// usable size without a secondary page-map lookup.
///
/// # Safety
/// `alignment` must be a non-zero power of two. Returned pointers must be freed
/// through this allocator.
#[inline]
pub(crate) unsafe fn alloc_aligned_with_usable(
    size: usize,
    alignment: usize,
    zero: bool,
) -> Option<crate::allocator::layout::AllocatedBlock> {
    unsafe { theap_alloc_aligned_at(default_theap(), size, alignment, 0, zero) }
}

/// [`alloc_aligned_with_usable`] for entry points that return a bare pointer.
///
/// Out of line and returning in one register, so those entry points tail-call
/// it and need no stack frame.
///
/// # Safety
/// Same contract as `alloc_aligned_with_usable`.
#[inline(never)]
pub(crate) unsafe fn alloc_aligned_raw(size: usize, alignment: usize, zero: bool) -> *mut c_void {
    unsafe { alloc_aligned_with_usable(size, alignment, zero) }.map_or(
        core::ptr::null_mut(),
        crate::allocator::layout::AllocatedBlock::as_c_void,
    )
}

/// Internal isolated-heap aligned allocation returning both pointer and block
/// usable size without a secondary page-map lookup.
///
/// # Safety
/// `heap` must be a live initialized heap owned by the calling thread, and
/// `alignment` must be a non-zero power of two.
#[inline]
pub(crate) unsafe fn heap_alloc_aligned_with_usable(
    heap: HeapPtr,
    size: usize,
    alignment: usize,
    zero: bool,
) -> Option<crate::allocator::layout::AllocatedBlock> {
    let theap = unsafe { heap_theap(heap) }?;
    unsafe { theap_alloc_aligned_at(theap, size, alignment, 0, zero) }
}

/// Internal default-heap aligned reallocation returning pre/post usable sizes.
///
/// # Safety
/// `p` must be null or a live allocation returned by this allocator, and
/// `alignment` must be a non-zero power of two.
#[inline]
pub(crate) unsafe fn realloc_aligned_with_usable(
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
    zeroed: Zeroed,
    shrink: ShrinkPolicy,
) -> Option<crate::allocator::layout::ReallocOutcome> {
    unsafe { theap_realloc_aligned_at(default_theap(), p, newsize, alignment, 0, zeroed, shrink) }
}

/// Internal isolated-heap aligned reallocation returning pre/post usable sizes.
///
/// # Safety
/// `heap` must be a live initialized heap owned by the calling thread, `p` must
/// be null or a live allocation belonging to `heap`, and `alignment` must be a
/// non-zero power of two.
#[inline]
pub(crate) unsafe fn heap_realloc_aligned_with_usable(
    heap: HeapPtr,
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
    zeroed: Zeroed,
    shrink: ShrinkPolicy,
) -> Option<crate::allocator::layout::ReallocOutcome> {
    let theap = unsafe { heap_theap(heap) }?;
    unsafe { theap_realloc_aligned_at(theap, p, newsize, alignment, 0, zeroed, shrink) }
}

/// # Safety
/// `p` must be null or a pointer previously returned by this allocator, and `alignment` must be
/// valid for aligned allocation.
#[cfg(feature = "bench")]
pub unsafe fn realloc_aligned(p: *mut c_void, newsize: usize, alignment: usize) -> *mut c_void {
    unsafe {
        theap_realloc_aligned_at(
            default_theap(),
            p,
            newsize,
            alignment,
            0,
            Zeroed::No,
            ShrinkPolicy::MayShrink,
        )
    }
    .map_or(
        core::ptr::null_mut(),
        crate::allocator::layout::ReallocOutcome::as_c_void,
    )
}

/// # Safety
/// Returned memory must be released through this allocator.
#[cfg(any(all(test, not(miri)), rimalloc_export_msvc_aliases))]
pub(crate) unsafe fn alloc_aligned_at(size: usize, alignment: usize, offset: usize) -> *mut c_void {
    unsafe { theap_alloc_aligned_at(default_theap(), size, alignment, offset, false) }.map_or(
        core::ptr::null_mut(),
        crate::allocator::layout::AllocatedBlock::as_c_void,
    )
}

/// # Safety
/// `p` must be null or a pointer previously returned by this allocator.
#[cfg(rimalloc_export_msvc_aliases)]
pub(crate) unsafe fn realloc_aligned_at(
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    unsafe {
        theap_realloc_aligned_at(
            default_theap(),
            p,
            newsize,
            alignment,
            offset,
            Zeroed::No,
            ShrinkPolicy::MayShrink,
        )
    }
    .map_or(
        core::ptr::null_mut(),
        crate::allocator::layout::ReallocOutcome::as_c_void,
    )
}

/// # Safety
/// `p` must be null or a pointer previously returned by this allocator.
#[cfg(rimalloc_export_msvc_aliases)]
pub(crate) unsafe fn recalloc_aligned_at(
    p: *mut c_void,
    count: usize,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    let Some(layout) = crate::allocator::alloc::calloc_layout_or_report(count, size) else {
        return core::ptr::null_mut();
    };
    unsafe {
        theap_realloc_aligned_at(
            default_theap(),
            p,
            layout.requested().get(),
            alignment,
            offset,
            Zeroed::Yes,
            ShrinkPolicy::MayShrink,
        )
    }
    .map_or(
        core::ptr::null_mut(),
        crate::allocator::layout::ReallocOutcome::as_c_void,
    )
}
