//! Mechanical translation of `src/alloc-aligned.c`.

use core::ffi::c_void;
use core::mem::size_of;

use crate::allocator::alloc::{
    _mi_theap_malloc_guarded, _mi_theap_malloc_zero, _mi_theap_malloc_zero_ex,
};
use crate::allocator::free::_mi_padding_shrink;
use crate::allocator::options::_mi_error_message_fmt;
use crate::allocator::page::{
    MI_MAX_ALLOC_SIZE, MI_PADDING_SIZE, MI_PAGE_OSPAGE_BLOCK_ALIGN2, mi_good_size_typed,
};
use crate::allocator::tracking::mi_track_align;
use crate::types::{AllocFailure, DiagnosticError, HeapPtr};
use crate::allocator::page::{mi_page_set_has_interior_pointers, mi_page_usable_block_size};
use crate::allocator::page_map::_mi_ptr_page;
use crate::internal::{_mi_align_up_ptr, MI_GUARDED};
use crate::pal::memcpy_fast;
use crate::allocator::init::{_mi_heap_theap, _mi_theap_default, MI_THEAP_INITASNULL};
use crate::types::{
    MI_MAX_ALIGN_SIZE, MI_PAGE_MAX_OVERALLOC_ALIGN, MI_PAGE_MAX_START_BLOCK_ALIGN2,
    MI_SMALL_SIZE_MAX, Block, HeapMeta, ThreadHeap,
};

pub(crate) mod thread_heap;

pub(crate) use thread_heap::{
    mi_theap_malloc_zero_aligned_at, mi_theap_malloc_zero_aligned_at_req,
};

#[inline(always)]
unsafe fn raw_theap_to_local_opt(
    theap: *mut ThreadHeap,
) -> Option<crate::types::ThreadHeapLocal> {
    if MI_THEAP_INITASNULL && theap.is_null() {
        None
    } else {
        Some(unsafe {
            crate::types::ThreadHeapLocal::new_unchecked(
                crate::types::ThreadHeapPtr::new_unchecked(theap),
            )
        })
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
) -> Result<(crate::types::LayoutRequest, crate::types::Alignment, usize), AllocFailure> {
    let Some(alignment) = crate::types::Alignment::new(alignment) else {
        if crate::internal::MI_DEBUG {
            _mi_error_message_fmt(
                DiagnosticError::Overflow,
                format_args!(
                    "aligned allocation requires the alignment to be a power-of-two (size {size}, alignment {alignment})\n"
                ),
            );
        }
        return Err(AllocFailure::InvalidAlignment);
    };
    let zeroed = if zero {
        crate::types::Zeroed::Yes
    } else {
        crate::types::Zeroed::No
    };
    match crate::types::LayoutRequest::aligned_at(size, alignment.get(), offset, zeroed) {
        Ok(layout) => Ok((layout, alignment, offset)),
        Err(_) => {
            _mi_error_message_fmt(
                DiagnosticError::Overflow,
                format_args!(
                    "aligned allocation request is too large (size {size}, alignment {})\n",
                    alignment.get()
                ),
            );
            Err(AllocFailure::Overflow)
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
    offset: usize,
) -> Option<crate::types::AllocatedBlock> {
    let size = layout.requested().get();
    let alignment = alignment.get();
    let zero = layout.zeroed() == crate::types::Zeroed::Yes;
    let theap = theap.ptr().as_ptr();
    crate::internal::mi_assert_internal!(alignment > 0 && alignment < MI_PAGE_MAX_OVERALLOC_ALIGN);
    crate::internal::mi_assert_internal!(offset == 0);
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
    let p = _mi_align_up_ptr(base.cast_const(), alignment);
    unsafe {
        mi_track_align(base, p, p as usize - base as usize, size);
    }
    crate::internal::mi_assert_internal!(unsafe { crate::allocator::free::mi_usable_size(p) } >= size);
    crate::internal::mi_assert_internal!(crate::internal::_mi_is_aligned(p, alignment));
    Some(crate::types::AllocatedBlock::new(
        unsafe { core::ptr::NonNull::new_unchecked(p.cast::<u8>()) },
        0,
    ))
}

#[cfg(feature = "guarded")]
struct GuardedSamplingSuspend {
    theap: *mut ThreadHeap,
    saved_rate: usize,
}

#[cfg(feature = "guarded")]
impl GuardedSamplingSuspend {
    /// Temporarily suppress guarded sampling on `theap` until this guard drops.
    ///
    /// # Safety
    /// `theap` must point to the calling thread's live local thread heap (or an
    /// immutable empty sentinel, whose sample rate is always 0 and never written)
    /// and remain live until the returned guard is dropped.
    #[inline]
    unsafe fn suspend(theap: *mut ThreadHeap) -> Self {
        let saved_rate = unsafe { (*theap).guarded.sample_rate() };
        if saved_rate != 0 {
            unsafe { (*theap).guarded.set_sample_rate(0) };
        }
        Self { theap, saved_rate }
    }
}

#[cfg(feature = "guarded")]
impl Drop for GuardedSamplingSuspend {
    #[inline]
    fn drop(&mut self) {
        if self.saved_rate != 0 {
            // SAFETY: `saved_rate != 0` excludes static sentinels, and the
            // suspending caller keeps the local thread heap live through drop.
            unsafe { (*self.theap).guarded.set_sample_rate(self.saved_rate) };
        }
    }
}

#[inline]
/// # Safety
/// `theap` must be `None` only when lazy thread-heap initialization is enabled,
/// or otherwise point to the current thread's heap or an immutable empty sentinel.
unsafe fn mi_theap_malloc_zero_no_guarded(
    theap: Option<crate::types::ThreadHeapLocal>,
    size: usize,
    zero: bool,
) -> Option<crate::types::AllocatedBlock> {
    let raw_theap = theap.map_or(core::ptr::null_mut(), |t| t.ptr().as_ptr());
    // The caller has already decided this request is not guarded. Its inner
    // allocation is larger and must not be sampled again: the caller aligns
    // inside the block, which a guarded block does not allow. Under `guarded`,
    // resolve any uninitialized/null thread heap before suspending sampling so
    // `_mi_theap_malloc_zero` cannot lazily initialize a new heap with a
    // non-zero `sample_rate` and guard this inner allocation.
    #[cfg(feature = "guarded")]
    let (raw_theap, _suspend) = {
        let resolved = match theap {
            Some(local) => local.ptr(),
            None => unsafe { crate::allocator::page::_mi_theap_or_default_typed(raw_theap) }?,
        };
        let ptr = resolved.as_ptr();
        crate::internal::mi_assert_internal!(unsafe {
            crate::allocator::thread_heap::mi_theap_is_initialized(ptr)
        });
        let suspend = unsafe { GuardedSamplingSuspend::suspend(ptr) };
        (ptr, suspend)
    };
    unsafe { _mi_theap_malloc_zero(raw_theap, size, zero) }
}

/// # Safety
/// `theap` must be `None` only when lazy thread-heap initialization is enabled.
/// `alignment` must be a non-zero power of two.
unsafe fn mi_theap_malloc_zero_aligned_at_overalloc(
    theap: Option<crate::types::ThreadHeapLocal>,
    layout: crate::types::LayoutRequest,
    alignment: crate::types::Alignment,
    offset: usize,
) -> Option<crate::types::AllocatedBlock> {
    let size = layout.requested().get();
    let alignment_raw = alignment.get();
    let offset_raw = offset;
    let zero = layout.zeroed() == crate::types::Zeroed::Yes;
    crate::internal::mi_assert_internal!(size <= (MI_MAX_ALLOC_SIZE - MI_PADDING_SIZE));
    crate::internal::mi_assert_internal!(alignment_raw.is_power_of_two());

    let block = if alignment_raw > MI_PAGE_MAX_OVERALLOC_ALIGN {
        if offset_raw != 0 {
            _mi_error_message_fmt(
                DiagnosticError::Overflow,
                format_args!(
                    "aligned allocation with a large alignment cannot be used with an alignment offset (size {size}, alignment {alignment_raw}, offset {offset_raw})\n"
                ),
            );
            return None;
        }
        let oversize = if size <= MI_SMALL_SIZE_MAX {
            MI_SMALL_SIZE_MAX + 1
        } else {
            size
        };
        let theap = theap
            .map(|theap| theap.ptr().as_ptr())
            .unwrap_or(core::ptr::null_mut());
        unsafe { _mi_theap_malloc_zero_ex(theap, oversize, zero, alignment_raw) }?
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
    let poffset = p.addr().wrapping_add(offset_raw) & align_mask;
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
                .wrapping_add(offset_raw)
                .is_multiple_of(alignment_raw)
        );
        crate::internal::mi_assert_internal!(
            unsafe { crate::allocator::free::mi_usable_size(aligned_p) } >= size
        );
        return Some(block);
    }

    let page = unsafe { _mi_ptr_page(p) };
    unsafe {
        mi_page_set_has_interior_pointers(crate::types::PagePtr::new_unchecked(page), true)
    };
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
            .wrapping_add(offset_raw)
            .is_multiple_of(alignment_raw)
    );
    crate::internal::mi_assert_internal!(
        unsafe { crate::allocator::free::mi_usable_size(aligned_p) } >= size
    );
    crate::internal::mi_assert_internal!(
        unsafe { crate::allocator::free::mi_usable_size(p) }
            == unsafe { crate::allocator::free::mi_usable_size(aligned_p) } + adjust
    );

    let usable_size = unsafe {
        crate::allocator::free::mi_page_usable_size_of_typed(page, p.cast(), false)
    }
    .checked_sub(adjust)
    .map_or(0, crate::types::UsableSize::get);
    unsafe { mi_track_align(p, aligned_p, adjust, usable_size) };
    Some(crate::types::AllocatedBlock::new(
        unsafe { core::ptr::NonNull::new_unchecked(aligned_p.cast::<u8>()) },
        usable_size,
    ))
}

/// # Safety
/// `theap` must be `None` only when lazy thread-heap initialization is enabled.
/// `alignment` must be a non-zero power of two.
unsafe fn mi_theap_malloc_zero_aligned_at_generic(
    theap: Option<crate::types::ThreadHeapLocal>,
    layout: crate::types::LayoutRequest,
    alignment: crate::types::Alignment,
    offset: usize,
) -> Option<crate::types::AllocatedBlock> {
    let size = layout.requested().get();
    let alignment_raw = alignment.get();
    let offset_raw = offset;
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

    if let Some(local_theap) = theap
        && offset_raw == 0
        && mi_malloc_is_naturally_aligned(layout.requested(), alignment)
    {
        let zero = layout.zeroed() == crate::types::Zeroed::Yes;
        let block = unsafe { mi_theap_malloc_zero_no_guarded(Some(local_theap), size, zero) }?;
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

/// Allocates `size` bytes aligned to `alignment` without mutating `errno`,
/// returning a typed [`AllocFailure`] on error so C/POSIX entry points can
/// translate failures at the raw ABI boundary.
///
/// # Safety
/// Returned memory must be released through this allocator.
#[cfg(any(
    test,
    mi_export_libc_aliases,
    mi_osx_interpose,
    mi_export_msvc_aliases
))]
unsafe fn try_malloc_aligned_at_default(
    size: usize,
    alignment: usize,
    offset: usize,
) -> Result<core::ptr::NonNull<u8>, AllocFailure> {
    let (layout, alignment, offset) = aligned_layout_or_report(size, alignment, offset, false)?;
    let theap = unsafe { raw_theap_to_local_opt(_mi_theap_default()) };
    unsafe { mi_theap_malloc_zero_aligned_at_req(theap, layout, alignment, offset) }
        .map(|block| block.ptr)
        .ok_or(AllocFailure::OutOfMemory)
}

#[cfg(any(
    test,
    mi_export_libc_aliases,
    mi_osx_interpose,
    mi_export_msvc_aliases
))]
pub(crate) unsafe fn try_malloc_aligned(
    size: usize,
    alignment: usize,
) -> Result<core::ptr::NonNull<u8>, AllocFailure> {
    unsafe { try_malloc_aligned_at_default(size, alignment, 0) }
}

/// # Safety
/// `alignment` must be valid for aligned allocation. Returned memory must be released through this
/// allocator.
#[cfg(any(test, feature = "bench", mi_export_cxx_aliases))]
pub unsafe fn mi_malloc_aligned(size: usize, alignment: usize) -> *mut c_void {
    unsafe { mi_theap_malloc_zero_aligned_at(_mi_theap_default(), size, alignment, 0, false) }
        .map_or(core::ptr::null_mut(), crate::types::AllocatedBlock::as_c_void)
}

/// # Safety
/// `alignment` must be valid for aligned allocation. Returned memory must be released through this
/// allocator.
pub unsafe fn mi_zalloc_aligned(size: usize, alignment: usize) -> *mut c_void {
    unsafe { mi_theap_malloc_zero_aligned_at(_mi_theap_default(), size, alignment, 0, true) }
        .map_or(core::ptr::null_mut(), crate::types::AllocatedBlock::as_c_void)
}

/// # Safety
/// `heap` must be a valid heap pointer. `alignment` must be valid for aligned allocation.
pub(crate) unsafe fn mi_heap_zalloc_aligned(
    heap: *mut HeapMeta,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    unsafe { heap_alloc_aligned_with_usable(heap, size, alignment, true) }
        .map_or(core::ptr::null_mut(), crate::types::AllocatedBlock::as_c_void)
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
) -> Result<crate::types::ReallocOutcome, AllocFailure> {
    if can_use_unaligned_realloc(p, newsize, alignment, offset) {
        let layout = crate::allocator::alloc::malloc_layout_or_report(newsize, zero)
            .ok_or(AllocFailure::Overflow)?;
        return unsafe {
            crate::allocator::alloc::theap_realloc_layout(theap, p, layout, in_place_grow)
        }
        .ok_or(AllocFailure::OutOfMemory);
    }
    let alignment_typed =
        crate::types::Alignment::new(alignment).ok_or(AllocFailure::InvalidAlignment)?;
    let layout = crate::types::LayoutRequest::aligned_at(
        newsize,
        alignment_typed.get(),
        offset,
        crate::types::Zeroed::from_bool(zero),
    )
    .map_err(|_| AllocFailure::Overflow)?;
    let old = match unsafe { crate::allocator::alloc::mi_realloc_old_from_ptr(p) } {
        crate::allocator::alloc::ReallocTarget::Fresh => {
            let theap = unsafe { raw_theap_to_local_opt(theap) };
            let block = unsafe {
                mi_theap_malloc_zero_aligned_at_req(theap, layout, alignment_typed, offset)
            }
            .ok_or(AllocFailure::OutOfMemory)?;
            return Ok(crate::types::ReallocOutcome::Moved {
                block,
                old_usable: 0,
            });
        }
        crate::allocator::alloc::ReallocTarget::Existing(old) => old,
        crate::allocator::alloc::ReallocTarget::Invalid => return Err(AllocFailure::OutOfMemory),
    };
    let theap_ptr = unsafe { crate::allocator::page::_mi_theap_or_default_typed(theap) }
        .ok_or(AllocFailure::OutOfMemory)?;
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
        return Ok(crate::types::ReallocOutcome::InPlace {
            block: crate::types::AllocatedBlock::new(
                unsafe { core::ptr::NonNull::new_unchecked(p.cast::<u8>()) },
                size,
            ),
        });
    }

    let theap_local = Some(unsafe { crate::types::ThreadHeapLocal::new_unchecked(theap_ptr) });
    // A zeroed request is allocated without zeroing: the prefix is about to be
    // copied over, and `mi_realloc_zero_rest` zeroes the rest only if needed.
    let block = unsafe {
        mi_theap_malloc_zero_aligned_at_req(theap_local, layout.unzeroed(), alignment_typed, offset)
    }
    .ok_or(AllocFailure::OutOfMemory)?;
    let preserve = crate::types::PreserveBytes::new(
        crate::types::UsableSize::new(size),
        layout.requested(),
    );
    let copysize = preserve.get();
    if layout.zeroed() == crate::types::Zeroed::Yes {
        // SAFETY: `block` was just allocated unzeroed and its page is untouched since.
        unsafe { crate::allocator::alloc::mi_realloc_zero_rest(block, copysize) };
    }
    unsafe {
        crate::allocator::tracking::mi_track_mem_defined(p, copysize);
        memcpy_fast(block.as_ptr(), p.cast::<u8>(), copysize);
        crate::allocator::free::mi_free(p);
    }
    Ok(crate::types::ReallocOutcome::Moved {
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
    .ok()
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
    .ok()
}

/// # Safety
/// `p` must be null or a pointer previously returned by this allocator, and `alignment` must be
/// valid for aligned allocation.
#[cfg(feature = "bench")]
pub unsafe fn mi_realloc_aligned(
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
) -> *mut c_void {
    unsafe { theap_realloc_aligned_at(_mi_theap_default(), p, newsize, alignment, 0, false, false) }
        .ok()
        .map_or(
            core::ptr::null_mut(),
            crate::types::ReallocOutcome::as_c_void,
        )
}

#[cfg(mi_export_msvc_aliases)]
mod msvc_aliases {
    use core::ffi::c_void;
    use core::ptr::NonNull;

    use crate::allocator::alloc::calloc_request_or_report;
    use crate::allocator::init::_mi_theap_default;
    use crate::types::{AllocFailure, Alignment, ThreadHeap};

    use super::{theap_realloc_aligned_at, try_malloc_aligned_at_default};

    /// # Safety
    /// Returned memory must be released through this allocator.
    pub(crate) unsafe fn try_malloc_aligned_at(
        size: usize,
        alignment: usize,
        offset: usize,
    ) -> Result<NonNull<u8>, AllocFailure> {
        unsafe { try_malloc_aligned_at_default(size, alignment, offset) }
    }

    #[inline]
    unsafe fn try_theap_recalloc_aligned_at(
        theap: *mut ThreadHeap,
        p: *mut c_void,
        newcount: usize,
        size: usize,
        alignment: usize,
        offset: usize,
    ) -> Result<NonNull<u8>, AllocFailure> {
        let _ = Alignment::new(alignment).ok_or(AllocFailure::InvalidAlignment)?;
        let request = calloc_request_or_report(newcount, size).ok_or(AllocFailure::Overflow)?;
        unsafe {
            theap_realloc_aligned_at(
                theap,
                p,
                request.total().get(),
                alignment,
                offset,
                true,
                false,
            )
        }
        .map(|outcome| outcome.block().ptr)
    }

    /// # Safety
    /// `p` must be null or a pointer previously returned by this allocator.
    pub(crate) unsafe fn try_realloc_aligned_at(
        p: *mut c_void,
        newsize: usize,
        alignment: usize,
        offset: usize,
    ) -> Result<NonNull<u8>, AllocFailure> {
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
        .map(|outcome| outcome.block().ptr)
    }

    /// # Safety
    /// `p` must be null or a pointer previously returned by this allocator.
    pub(crate) unsafe fn try_realloc_aligned(
        p: *mut c_void,
        newsize: usize,
        alignment: usize,
    ) -> Result<NonNull<u8>, AllocFailure> {
        unsafe { try_realloc_aligned_at(p, newsize, alignment, 0) }
    }

    /// # Safety
    /// `p` must be null or a pointer previously returned by this allocator.
    pub(crate) unsafe fn try_recalloc_aligned_at(
        p: *mut c_void,
        newcount: usize,
        size: usize,
        alignment: usize,
        offset: usize,
    ) -> Result<NonNull<u8>, AllocFailure> {
        unsafe {
            try_theap_recalloc_aligned_at(_mi_theap_default(), p, newcount, size, alignment, offset)
        }
    }

    /// # Safety
    /// `p` must be null or a pointer previously returned by this allocator.
    pub(crate) unsafe fn try_recalloc_aligned(
        p: *mut c_void,
        newcount: usize,
        size: usize,
        alignment: usize,
    ) -> Result<NonNull<u8>, AllocFailure> {
        unsafe {
            try_theap_recalloc_aligned_at(_mi_theap_default(), p, newcount, size, alignment, 0)
        }
    }
}

#[cfg(mi_export_msvc_aliases)]
pub(crate) use msvc_aliases::{
    try_malloc_aligned_at, try_realloc_aligned, try_realloc_aligned_at, try_recalloc_aligned,
    try_recalloc_aligned_at,
};
