//! Aligned allocation and reallocation algorithms.

use core::ffi::c_void;
use core::mem::size_of;

use crate::allocator::alloc::{
    _mi_page_malloc_zero_typed, _mi_theap_malloc_guarded, _mi_theap_malloc_zero,
    _mi_theap_malloc_zero_ex,
};
use crate::allocator::free::_mi_padding_shrink;
use crate::allocator::init::{_mi_heap_theap, _mi_theap_default};
use crate::allocator::options::_mi_error_message_fmt;
use crate::allocator::page::{
    MI_MAX_ALLOC_SIZE, MI_PADDING_SIZE, MI_PAGE_OSPAGE_BLOCK_ALIGN2, mi_good_size_typed,
};
use crate::allocator::page::{mi_page_set_has_interior_pointers, mi_page_usable_block_size};
use crate::allocator::page_map::_mi_ptr_page;
use crate::allocator::thread_heap::mi_theap_malloc_use_guarded;
use crate::allocator::tracking::{mi_track_align, mi_track_malloc};
use crate::internal::MI_GUARDED;
use crate::pal::memcpy_fast;
use crate::types::{
    AllocatedBlock, Block, DiagnosticError, HeapMeta, HeapPtr, MI_MAX_ALIGN_SIZE,
    MI_PAGE_MAX_OVERALLOC_ALIGN, MI_PAGE_MAX_START_BLOCK_ALIGN2, MI_SMALL_SIZE_MAX, ThreadHeap,
    ptr_align_up, ptr_is_aligned,
};

/// # Safety
/// `theap` must be the current thread's default thread heap (or its empty
/// sentinel) as `_mi_theap_default` returns it, or a heap's current-thread
/// thread heap; neither is null.
#[inline(always)]
unsafe fn raw_theap_to_local(theap: *mut ThreadHeap) -> crate::types::ThreadHeapLocal {
    crate::internal::mi_debug_assert!(!theap.is_null());
    unsafe {
        crate::types::ThreadHeapLocal::new_unchecked(crate::types::ThreadHeapPtr::new_unchecked(
            theap,
        ))
    }
}

/// Whether plain `malloc` of `size` bytes is aligned to `alignment`.
///
/// Size classes of at least `MI_MAX_ALIGN_SIZE` bytes are aligned to it, but
/// the smallest class is only word aligned, so an alignment above `size` needs
/// the aligned allocation path.
#[inline(always)]
pub(crate) const fn mi_malloc_satisfies_alignment(size: usize, alignment: usize) -> bool {
    // Under `feature = "guarded"` with `MIMALLOC_GUARDED_PRECISE=1`, plain
    // `mi_malloc` places the object at `guard_page - size`, which violates
    // `alignment` whenever `size` is not a multiple of `alignment`.
    if crate::internal::MI_GUARDED && alignment > 1 && !size.is_multiple_of(alignment) {
        return false;
    }
    alignment <= MI_MAX_ALIGN_SIZE && alignment <= size
}

#[inline]
fn mi_malloc_is_naturally_aligned(
    size: crate::types::RequestedSize,
    alignment: crate::types::Alignment,
) -> bool {
    let requested = size;
    let size = requested.get();
    let alignment = alignment.get();
    if alignment > size {
        return false;
    }
    let bsize = mi_good_size_typed(requested);
    let ok = (bsize <= MI_PAGE_MAX_START_BLOCK_ALIGN2 && bsize.is_power_of_two())
        || (alignment == MI_PAGE_OSPAGE_BLOCK_ALIGN2
            && bsize.is_multiple_of(MI_PAGE_OSPAGE_BLOCK_ALIGN2))
        || (alignment <= crate::types::MI_PAGE_ALIGN / 4 && {
            let os_page_size = crate::allocator::os::_mi_os_page_size_typed().get();
            alignment == os_page_size && bsize.is_multiple_of(os_page_size)
        });
    if ok {
        crate::internal::mi_assert_internal!((bsize & (alignment - 1)) == 0);
    }
    ok
}

fn aligned_layout_or_report(
    size: usize,
    alignment: usize,
    offset: usize,
    zero: bool,
) -> Option<(crate::types::LayoutRequest, crate::types::Alignment)> {
    let Some(alignment) = crate::types::Alignment::new(alignment) else {
        if crate::internal::MI_DEBUG {
            _mi_error_message_fmt(
                DiagnosticError::Overflow,
                format_args!(
                    "aligned allocation requires the alignment to be a power-of-two (size {size}, alignment {alignment})\n"
                ),
            );
        }
        return None;
    };
    let zeroed = crate::types::Zeroed::from_bool(zero);
    match crate::types::LayoutRequest::aligned_at(size, alignment.get(), offset, zeroed) {
        Ok(layout) => Some((layout, alignment)),
        Err(_) => {
            _mi_error_message_fmt(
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
unsafe fn mi_theap_malloc_guarded_aligned(
    theap: crate::types::ThreadHeapLocal,
    layout: crate::types::LayoutRequest,
    alignment: crate::types::Alignment,
) -> Option<AllocatedBlock> {
    let size = layout.effective().get();
    let alignment = alignment.get();
    let zero = layout.zeroed() == crate::types::Zeroed::Yes;
    let theap = theap.ptr().as_ptr();
    crate::internal::mi_assert_internal!(alignment > 0 && alignment < MI_PAGE_MAX_OVERALLOC_ALIGN);
    if alignment >= MI_PAGE_MAX_OVERALLOC_ALIGN
        || size > (MI_MAX_ALLOC_SIZE - MI_PADDING_SIZE - alignment)
    {
        _mi_error_message_fmt(
            DiagnosticError::Overflow,
            format_args!(
                "(guarded) aligned allocation request is too large (size {size}, alignment {alignment})\n"
            ),
        );
        return None;
    }
    let oversize = size + alignment - 1;
    let base_block = unsafe { _mi_theap_malloc_guarded(theap, oversize, zero) }?;
    let base = base_block.as_c_void();
    let p = ptr_align_up(base, alignment);
    unsafe {
        mi_track_align(base, p, p.addr() - base.addr(), size);
    }
    crate::internal::mi_assert_internal!(
        unsafe { crate::allocator::free::mi_usable_size(p) } >= size
    );
    crate::internal::mi_assert_internal!(ptr_is_aligned(p, alignment));
    Some(AllocatedBlock::new(
        unsafe { core::ptr::NonNull::new_unchecked(p.cast::<u8>()) },
        0,
    ))
}

#[inline]
/// # Safety
/// `theap` must point to the current thread's heap or an immutable empty
/// sentinel; under `guarded` it must be initialized, as
/// [`mi_theap_malloc_zero_aligned_at_req`] ensures.
unsafe fn mi_theap_malloc_zero_no_guarded(
    theap: crate::types::ThreadHeapLocal,
    size: usize,
    zero: bool,
) -> Option<crate::types::AllocatedBlock> {
    let theap = theap.ptr().as_ptr();
    // The caller has already decided this request is not guarded. Its inner
    // allocation is larger and must not be sampled again: the caller aligns
    // inside the block, which a guarded block does not allow.
    // SAFETY: `theap` is the caller's live local thread heap. Only a nonzero
    // rate is written, which the constant empty thread heap never has.
    #[cfg(feature = "guarded")]
    let rate = unsafe {
        crate::internal::mi_assert_internal!(
            crate::allocator::thread_heap::mi_theap_is_initialized(theap)
        );
        let rate = (*theap).guarded.sample_rate();
        if rate != 0 {
            (*theap).guarded.set_sample_rate(0);
        }
        rate
    };
    let block = unsafe { _mi_theap_malloc_zero(theap, size, zero) };
    #[cfg(feature = "guarded")]
    if rate != 0 {
        unsafe { (*theap).guarded.set_sample_rate(rate) };
    }
    block
}

/// # Safety
/// `theap` must be the current thread's heap or its empty sentinel, and
/// `alignment` a non-zero power of two.
unsafe fn mi_theap_malloc_zero_aligned_at_overalloc(
    theap: crate::types::ThreadHeapLocal,
    layout: crate::types::LayoutRequest,
    alignment: crate::types::Alignment,
    offset: usize,
) -> Option<crate::types::AllocatedBlock> {
    let size = layout.requested().get();
    let alignment_raw = alignment.get();
    let zero = layout.zeroed() == crate::types::Zeroed::Yes;
    crate::internal::mi_assert_internal!(size <= (MI_MAX_ALLOC_SIZE - MI_PADDING_SIZE));
    crate::internal::mi_assert_internal!(alignment_raw.is_power_of_two());

    let block = if alignment_raw > MI_PAGE_MAX_OVERALLOC_ALIGN {
        if offset != 0 {
            _mi_error_message_fmt(
                DiagnosticError::Overflow,
                format_args!(
                    "aligned allocation with a large alignment cannot be used with an alignment offset (size {size}, alignment {alignment_raw}, offset {offset})\n"
                ),
            );
            return None;
        }
        let oversize = if size <= MI_SMALL_SIZE_MAX {
            MI_SMALL_SIZE_MAX + 1
        } else {
            size
        };
        unsafe { _mi_theap_malloc_zero_ex(theap.ptr().as_ptr(), oversize, zero, Some(alignment)) }?
    } else {
        crate::internal::mi_assert_internal!(
            size <= (MI_MAX_ALLOC_SIZE - MI_PADDING_SIZE)
                && alignment_raw <= MI_PAGE_MAX_OVERALLOC_ALIGN
        );
        crate::internal::mi_assert_internal!(size < usize::MAX - alignment_raw);
        let oversize = usize::max(size, MI_MAX_ALIGN_SIZE) + alignment_raw - 1;
        unsafe { mi_theap_malloc_zero_no_guarded(theap, oversize, zero) }?
    };
    let p = block.as_c_void();

    let align_mask = alignment_raw - 1;
    let poffset = p.addr().wrapping_add(offset) & align_mask;
    let adjust = if poffset == 0 {
        0
    } else {
        alignment_raw - poffset
    };
    crate::internal::mi_assert_internal!(adjust < alignment_raw);
    let aligned_p = unsafe { block.as_ptr().add(adjust) }.cast::<c_void>();

    if aligned_p == p {
        crate::internal::mi_assert_internal!(
            unsafe { mi_page_usable_block_size(_mi_ptr_page(p)) }.get() >= size
        );
        crate::internal::mi_assert_internal!(
            aligned_p
                .addr()
                .wrapping_add(offset)
                .is_multiple_of(alignment_raw)
        );
        crate::internal::mi_assert_internal!(
            unsafe { crate::allocator::free::mi_usable_size(aligned_p) } >= size
        );
        return Some(block);
    }

    let page = unsafe { _mi_ptr_page(p) };
    unsafe { mi_page_set_has_interior_pointers(crate::types::PagePtr::new_unchecked(page), true) };
    if MI_GUARDED && adjust >= size_of::<Block>() {
        let block_ptr = p.cast::<Block>();
        let block_ptr = unsafe { crate::types::BlockPtr::new_unchecked(block_ptr) };
        unsafe {
            crate::types::BlockTag::write_aligned_to(block_ptr);
        }
    }
    unsafe { _mi_padding_shrink(page, p.cast::<Block>(), adjust + size) };

    crate::internal::mi_assert_internal!(
        unsafe { mi_page_usable_block_size(page) }.get() >= adjust + size
    );
    crate::internal::mi_assert_internal!(
        aligned_p
            .addr()
            .wrapping_add(offset)
            .is_multiple_of(alignment_raw)
    );
    crate::internal::mi_assert_internal!(
        unsafe { crate::allocator::free::mi_usable_size(aligned_p) } >= size
    );
    crate::internal::mi_assert_internal!(
        unsafe { crate::allocator::free::mi_usable_size(p) }
            == unsafe { crate::allocator::free::mi_usable_size(aligned_p) } + adjust
    );

    let usable_size =
        unsafe { crate::allocator::free::mi_page_usable_size_of_typed(page, p.cast(), false) }
            .checked_sub(adjust)
            .map_or(0, crate::types::UsableSize::get);
    unsafe { mi_track_align(p, aligned_p, adjust, usable_size) };
    Some(crate::types::AllocatedBlock::new(
        unsafe { core::ptr::NonNull::new_unchecked(aligned_p.cast::<u8>()) },
        usable_size,
    ))
}

/// # Safety
/// `theap` must be the current thread's heap or its empty sentinel, and
/// `alignment` a non-zero power of two.
unsafe fn mi_theap_malloc_zero_aligned_at_generic(
    theap: crate::types::ThreadHeapLocal,
    layout: crate::types::LayoutRequest,
    alignment: crate::types::Alignment,
    offset: usize,
) -> Option<crate::types::AllocatedBlock> {
    let size = layout.requested().get();
    let alignment_raw = alignment.get();
    crate::internal::mi_assert_internal!(alignment_raw.is_power_of_two());
    if size > (MI_MAX_ALLOC_SIZE - MI_PADDING_SIZE) {
        _mi_error_message_fmt(
            DiagnosticError::Overflow,
            format_args!(
                "aligned allocation request is too large (size {size}, alignment {alignment_raw})\n"
            ),
        );
        return None;
    }

    if offset == 0 && mi_malloc_is_naturally_aligned(layout.requested(), alignment) {
        let zero = layout.zeroed() == crate::types::Zeroed::Yes;
        let block = unsafe { mi_theap_malloc_zero_no_guarded(theap, size, zero) }?;
        let p = block.as_c_void();
        crate::internal::mi_assert_internal!((p as usize).is_multiple_of(alignment_raw));
        if ((p as usize) & (alignment_raw - 1)) == 0 {
            return Some(block);
        }
        crate::internal::mi_assert!(false);
        unsafe { crate::allocator::free::mi_free(p) };
    }

    unsafe { mi_theap_malloc_zero_aligned_at_overalloc(theap, layout, alignment, offset) }
}

/// # Safety
/// `theap` must be the current thread's default thread heap (or its empty
/// sentinel) or a heap's current-thread thread heap. `alignment` must be a
/// non-zero power of two.
unsafe fn mi_theap_malloc_zero_aligned_at(
    theap: *mut ThreadHeap,
    size: usize,
    alignment: usize,
    offset: usize,
    zero: bool,
) -> Option<AllocatedBlock> {
    let (layout, alignment) = aligned_layout_or_report(size, alignment, offset, zero)?;
    let theap = unsafe { raw_theap_to_local(theap) };
    unsafe { mi_theap_malloc_zero_aligned_at_req(theap, layout, alignment, offset) }
}

/// # Safety
/// `theap` must be the current thread's heap or its empty sentinel.
unsafe fn mi_theap_malloc_zero_aligned_at_req(
    theap: crate::types::ThreadHeapLocal,
    layout: crate::types::LayoutRequest,
    alignment: crate::types::Alignment,
    offset: usize,
) -> Option<AllocatedBlock> {
    let size = layout.requested().get();
    let alignment_raw = alignment.get();
    let zeroed = layout.zeroed();
    let zero = zeroed == crate::types::Zeroed::Yes;

    // Guarded sampling reads and suspends the heap's sampling state, so an
    // uninitialized thread is initialized here, once, for every path below.
    #[cfg(feature = "guarded")]
    let theap = {
        let resolved =
            unsafe { crate::allocator::page::_mi_theap_or_default_typed(theap.ptr().as_ptr()) }?;
        unsafe { crate::types::ThreadHeapLocal::new_unchecked(resolved) }
    };

    if MI_GUARDED
        && offset == 0
        && alignment_raw < MI_PAGE_MAX_OVERALLOC_ALIGN
        && unsafe { mi_theap_malloc_use_guarded(theap, layout.effective()) }
    {
        return unsafe { mi_theap_malloc_guarded_aligned(theap, layout, alignment) };
    }

    if size <= MI_SMALL_SIZE_MAX && alignment_raw <= size {
        let align_mask = alignment_raw - 1;
        let padded = layout.padded();
        let available = unsafe {
            crate::allocator::thread_heap::_mi_theap_get_free_small_page_typed(theap, padded)
        };
        if let Some(available) = available {
            let page_ptr = available.page();
            let free = unsafe { page_ptr.free_raw() };
            if free.addr().wrapping_add(offset) & align_mask == 0 {
                // SAFETY: `available` came from `theap`'s direct cache in
                // this exclusive local allocation epoch; its padded size fits the
                // selected live page.
                let block = unsafe { _mi_page_malloc_zero_typed(theap, available, padded, zeroed) };
                crate::internal::mi_assert_internal!(
                    block
                        .as_ptr()
                        .addr()
                        .wrapping_add(offset)
                        .is_multiple_of(alignment_raw)
                );
                unsafe { mi_track_malloc(block.as_c_void(), size, zero) };
                return Some(block);
            }
        }
    }

    unsafe { mi_theap_malloc_zero_aligned_at_generic(theap, layout, alignment, offset) }
}

/// # Safety
/// `alignment` must be valid for aligned allocation. Returned memory must be released through this
/// allocator.
#[cfg(any(
    test,
    feature = "bench",
    mi_export_cxx_aliases,
    mi_export_libc_aliases,
    mi_osx_interpose
))]
pub unsafe fn mi_malloc_aligned(size: usize, alignment: usize) -> *mut c_void {
    unsafe { mi_theap_malloc_zero_aligned_at(_mi_theap_default(), size, alignment, 0, false) }
        .map_or(
            core::ptr::null_mut(),
            crate::types::AllocatedBlock::as_c_void,
        )
}

/// # Safety
/// `alignment` must be valid for aligned allocation. Returned memory must be released through this
/// allocator.
pub unsafe fn mi_zalloc_aligned(size: usize, alignment: usize) -> *mut c_void {
    unsafe { mi_theap_malloc_zero_aligned_at(_mi_theap_default(), size, alignment, 0, true) }
        .map_or(
            core::ptr::null_mut(),
            crate::types::AllocatedBlock::as_c_void,
        )
}

/// # Safety
/// `heap` must be a valid heap pointer. `alignment` must be valid for aligned allocation.
pub(crate) unsafe fn mi_heap_zalloc_aligned(
    heap: *mut HeapMeta,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    unsafe { heap_alloc_aligned_with_usable(heap, size, alignment, true) }.map_or(
        core::ptr::null_mut(),
        crate::types::AllocatedBlock::as_c_void,
    )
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
        && (!MI_GUARDED || alignment <= 1 || newsize.is_multiple_of(alignment))
}

unsafe fn theap_realloc_aligned_at(
    theap: *mut ThreadHeap,
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
    offset: usize,
    zero: bool,
    in_place_grow: bool,
) -> Option<crate::types::ReallocOutcome> {
    if can_use_unaligned_realloc(p, newsize, alignment, offset) {
        let layout = crate::allocator::alloc::malloc_layout_or_report(newsize, zero)?;
        return unsafe {
            crate::allocator::alloc::theap_realloc_layout(theap, p, layout, in_place_grow)
        };
    }
    let (layout, alignment_typed) = aligned_layout_or_report(newsize, alignment, offset, zero)?;
    let old = match unsafe { crate::allocator::alloc::mi_realloc_old_from_ptr(p) } {
        crate::allocator::alloc::ReallocTarget::Fresh => {
            let theap = unsafe { raw_theap_to_local(theap) };
            let block = unsafe {
                mi_theap_malloc_zero_aligned_at_req(theap, layout, alignment_typed, offset)
            }?;
            return Some(crate::types::ReallocOutcome::Moved {
                block,
                old_usable: 0,
            });
        }
        crate::allocator::alloc::ReallocTarget::Existing(old) => old,
        crate::allocator::alloc::ReallocTarget::Invalid => return None,
    };
    let theap_ptr = unsafe { crate::allocator::page::_mi_theap_or_default_typed(theap) }?;
    let size = old.usable().get();
    if newsize <= size
        && (in_place_grow || newsize >= (size - (size / 2)))
        && newsize > 0
        && (p as usize).wrapping_add(offset).is_multiple_of(alignment)
        && unsafe {
            crate::allocator::page::mi_page_heap(old.page().as_ptr())
                == crate::allocator::thread_heap::_mi_theap_heap(theap_ptr.as_ptr())
        }
    {
        return Some(crate::types::ReallocOutcome::InPlace {
            block: crate::types::AllocatedBlock::new(
                unsafe { core::ptr::NonNull::new_unchecked(p.cast::<u8>()) },
                size,
            ),
        });
    }

    let theap_local = unsafe { crate::types::ThreadHeapLocal::new_unchecked(theap_ptr) };
    // A zeroed request is allocated without zeroing: the prefix is about to be
    // copied over, and `mi_realloc_zero_rest` zeroes the rest only if needed.
    let block = unsafe {
        mi_theap_malloc_zero_aligned_at_req(theap_local, layout.unzeroed(), alignment_typed, offset)
    }?;
    let copysize = crate::types::PreserveBytes::new(old.usable(), layout.requested()).get();
    if layout.zeroed() == crate::types::Zeroed::Yes {
        // SAFETY: `block` was just allocated unzeroed and its page is untouched since.
        unsafe { crate::allocator::alloc::mi_realloc_zero_rest(block, copysize) };
    } else if newsize == 0 {
        // SAFETY: zero-size requests allocate at least `MIN_ZERO_SIZE` writable bytes.
        unsafe { *block.as_ptr() = 0 };
    }
    unsafe {
        crate::allocator::tracking::mi_track_mem_defined(p, copysize);
        memcpy_fast(block.as_ptr(), p.cast::<u8>(), copysize);
        crate::allocator::free::mi_free(p);
    }
    Some(crate::types::ReallocOutcome::Moved {
        block,
        old_usable: size,
    })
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
) -> Option<crate::types::AllocatedBlock> {
    unsafe { mi_theap_malloc_zero_aligned_at(_mi_theap_default(), size, alignment, 0, zero) }
}

/// Internal isolated-heap aligned allocation returning both pointer and block
/// usable size without a secondary page-map lookup.
///
/// # Safety
/// `heap` must be a live initialized heap owned by the calling thread, and
/// `alignment` must be a non-zero power of two.
#[inline]
pub(crate) unsafe fn heap_alloc_aligned_with_usable(
    heap: *mut HeapMeta,
    size: usize,
    alignment: usize,
    zero: bool,
) -> Option<crate::types::AllocatedBlock> {
    let heap = HeapPtr::new(heap)?;
    let theap = unsafe { _mi_heap_theap(heap.as_ptr()) }?;
    unsafe { mi_theap_malloc_zero_aligned_at(theap.as_ptr(), size, alignment, 0, zero) }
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
    zero: bool,
    in_place_grow: bool,
) -> Option<crate::types::ReallocOutcome> {
    unsafe {
        theap_realloc_aligned_at(
            _mi_theap_default(),
            p,
            newsize,
            alignment,
            0,
            zero,
            in_place_grow,
        )
    }
}

/// Internal isolated-heap aligned reallocation returning pre/post usable sizes.
///
/// # Safety
/// `heap` must be a live initialized heap owned by the calling thread, `p` must
/// be null or a live allocation belonging to `heap`, and `alignment` must be a
/// non-zero power of two.
#[inline]
pub(crate) unsafe fn heap_realloc_aligned_with_usable(
    heap: *mut HeapMeta,
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
    zero: bool,
    in_place_grow: bool,
) -> Option<crate::types::ReallocOutcome> {
    let heap = HeapPtr::new(heap)?;
    let theap = unsafe { _mi_heap_theap(heap.as_ptr()) }?;
    unsafe {
        theap_realloc_aligned_at(
            theap.as_ptr(),
            p,
            newsize,
            alignment,
            0,
            zero,
            in_place_grow,
        )
    }
}

/// # Safety
/// `p` must be null or a pointer previously returned by this allocator, and `alignment` must be
/// valid for aligned allocation.
#[cfg(feature = "bench")]
pub unsafe fn mi_realloc_aligned(p: *mut c_void, newsize: usize, alignment: usize) -> *mut c_void {
    unsafe { theap_realloc_aligned_at(_mi_theap_default(), p, newsize, alignment, 0, false, false) }
        .map_or(
            core::ptr::null_mut(),
            crate::types::ReallocOutcome::as_c_void,
        )
}

/// # Safety
/// Returned memory must be released through this allocator.
#[cfg(any(all(test, not(miri)), mi_export_msvc_aliases))]
pub(crate) unsafe fn mi_malloc_aligned_at(
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    unsafe { mi_theap_malloc_zero_aligned_at(_mi_theap_default(), size, alignment, offset, false) }
        .map_or(
            core::ptr::null_mut(),
            crate::types::AllocatedBlock::as_c_void,
        )
}

/// # Safety
/// `p` must be null or a pointer previously returned by this allocator.
#[cfg(mi_export_msvc_aliases)]
pub(crate) unsafe fn mi_realloc_aligned_at(
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    unsafe {
        theap_realloc_aligned_at(
            _mi_theap_default(),
            p,
            newsize,
            alignment,
            offset,
            false,
            false,
        )
    }
    .map_or(
        core::ptr::null_mut(),
        crate::types::ReallocOutcome::as_c_void,
    )
}

/// # Safety
/// `p` must be null or a pointer previously returned by this allocator.
#[cfg(mi_export_msvc_aliases)]
pub(crate) unsafe fn mi_recalloc_aligned_at(
    p: *mut c_void,
    count: usize,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    let Some(request) = crate::allocator::alloc::calloc_request_or_report(count, size) else {
        return core::ptr::null_mut();
    };
    unsafe {
        theap_realloc_aligned_at(
            _mi_theap_default(),
            p,
            request.total().get(),
            alignment,
            offset,
            true,
            false,
        )
    }
    .map_or(
        core::ptr::null_mut(),
        crate::types::ReallocOutcome::as_c_void,
    )
}
