//! Mechanical translation of `src/alloc-aligned.c`.

#![allow(non_camel_case_types, non_upper_case_globals)]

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
use crate::core_types::{BorrowedHeap, Errno};
use crate::internal::{
    _mi_align_up_ptr, _mi_is_power_of_two, _mi_memcpy, _mi_ptr_page, MI_GUARDED,
    mi_likely, mi_page_set_has_interior_pointers, mi_page_usable_block_size, mi_unlikely,
};
use crate::allocator::init::{_mi_heap_theap, _mi_theap_default, MI_THEAP_INITASNULL};
use crate::types::{
    MI_MAX_ALIGN_SIZE, MI_PAGE_MAX_OVERALLOC_ALIGN, MI_PAGE_MAX_START_BLOCK_ALIGN2,
    MI_SMALL_SIZE_MAX, mi_block_t, mi_heap_t, mi_theap_t,
};

pub(crate) mod thread_heap;

pub(crate) use thread_heap::{
    mi_theap_malloc_zero_aligned_at, mi_theap_malloc_zero_aligned_at_req,
};

#[inline(always)]
unsafe fn raw_theap_to_local_opt(
    theap: *mut mi_theap_t,
) -> Option<crate::core_types::ThreadHeapLocal> {
    if MI_THEAP_INITASNULL && theap.is_null() {
        None
    } else {
        Some(unsafe {
            crate::core_types::ThreadHeapLocal::new_unchecked(
                crate::core_types::ThreadHeapPtr::new_unchecked(theap),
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
    if crate::internal::MI_GUARDED != 0 && alignment > 1 && !size.is_multiple_of(alignment) {
        return false;
    }
    alignment <= MI_MAX_ALIGN_SIZE && alignment <= size
}

#[inline]
fn mi_malloc_is_naturally_aligned(
    size: crate::core_types::RequestedSize,
    alignment: crate::core_types::Alignment,
) -> bool {
    let requested = size;
    let size = requested.get();
    let alignment = alignment.get();
    if alignment > size {
        return false;
    }
    let bsize = mi_good_size_typed(requested).get();
    let ok = (bsize <= MI_PAGE_MAX_START_BLOCK_ALIGN2 && _mi_is_power_of_two(bsize))
        || (alignment == MI_PAGE_OSPAGE_BLOCK_ALIGN2
            && bsize.is_multiple_of(MI_PAGE_OSPAGE_BLOCK_ALIGN2))
        || (alignment <= crate::types::MI_PAGE_ALIGN / 4 && {
            // SAFETY: OS page size is readable atomically or initialized prior to allocation.
            let os_page_size = unsafe { crate::os::_mi_os_page_size_typed().get() };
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
) -> Option<(
    crate::core_types::LayoutRequest,
    crate::core_types::Alignment,
    crate::core_types::AlignmentOffset,
)> {
    let Some(alignment) = crate::core_types::Alignment::new(alignment) else {
        crate::prim::mi_set_errno(crate::types::EINVAL);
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
    let offset = crate::core_types::AlignmentOffset::new(offset);
    let zeroed = if zero {
        crate::core_types::Zeroed::Yes
    } else {
        crate::core_types::Zeroed::No
    };
    match crate::core_types::LayoutRequest::aligned_at(size, alignment.get(), offset, zeroed) {
        Ok(layout) => Some((layout, alignment, offset)),
        Err(_) => {
            crate::prim::mi_set_errno(crate::types::ENOMEM);
            _mi_error_message_fmt(
                Errno::EOVERFLOW,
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
    theap: crate::core_types::ThreadHeapLocal,
    layout: crate::core_types::LayoutRequest,
    alignment: crate::core_types::Alignment,
    offset: crate::core_types::AlignmentOffset,
) -> *mut c_void {
    let size = layout.requested().get();
    let alignment = alignment.get();
    let offset = offset.get();
    let zero = layout.zeroed() == crate::core_types::Zeroed::Yes;
    let theap = theap.ptr().as_ptr();
    crate::internal::mi_assert_internal!(alignment > 0 && alignment < MI_PAGE_MAX_OVERALLOC_ALIGN);
    crate::internal::mi_assert_internal!(offset == 0);
    if mi_unlikely(
        alignment >= MI_PAGE_MAX_OVERALLOC_ALIGN
            || size > (MI_MAX_ALLOC_SIZE - MI_PADDING_SIZE - alignment),
    ) {
        _mi_error_message_fmt(
            Errno::EOVERFLOW,
            format_args!(
                "(guarded) aligned allocation request is too large (size {size}, alignment {alignment})\n"
            ),
        );
        return core::ptr::null_mut();
    }
    let oversize = size + alignment - 1;
    let base = unsafe { _mi_theap_malloc_guarded(theap, oversize, zero) };
    if base.is_null() {
        return core::ptr::null_mut();
    }
    let p = _mi_align_up_ptr(base.cast_const(), alignment);
    unsafe {
        mi_track_align(base, p, p as usize - base as usize, size);
    }
    crate::internal::mi_assert_internal!(unsafe { crate::allocator::free::mi_usable_size(p) } >= size);
    crate::internal::mi_assert_internal!(crate::internal::_mi_is_aligned(p, alignment));
    p
}

#[inline]
/// # Safety
/// `theap` must be initialized and local to the current thread.
/// If `usable` is non-null it must be writable for one `usize`.
pub(crate) unsafe fn mi_theap_malloc_zero_no_guarded(
    theap: crate::core_types::ThreadHeapLocal,
    layout: crate::core_types::LayoutRequest,
    alignment: crate::core_types::Alignment,
    offset: crate::core_types::AlignmentOffset,
    usable: *mut usize,
) -> *mut c_void {
    let size = layout.requested().get();
    let zero = layout.zeroed() == crate::core_types::Zeroed::Yes;
    crate::internal::mi_assert_internal!(alignment.get() > 0);
    crate::internal::mi_assert_internal!(offset.get() < alignment.get());
    unsafe { _mi_theap_malloc_zero(theap.ptr().as_ptr(), size, zero, usable) }
}

/// # Safety
/// `theap` must be `None` only when lazy thread-heap initialization is enabled.
/// `alignment` must be a non-zero power of two, and `usable` must be writable when non-null.
unsafe fn mi_theap_malloc_zero_aligned_at_overalloc(
    theap: Option<crate::core_types::ThreadHeapLocal>,
    layout: crate::core_types::LayoutRequest,
    alignment: crate::core_types::Alignment,
    offset: crate::core_types::AlignmentOffset,
    usable: *mut usize,
) -> *mut c_void {
    let size = layout.requested().get();
    let alignment_raw = alignment.get();
    let offset_raw = offset.get();
    let zero = layout.zeroed() == crate::core_types::Zeroed::Yes;
    crate::internal::mi_assert_internal!(size <= (MI_MAX_ALLOC_SIZE - MI_PADDING_SIZE));
    crate::internal::mi_assert_internal!(alignment_raw != 0 && _mi_is_power_of_two(alignment_raw));

    let p: *mut c_void;
    let oversize: usize;
    if mi_unlikely(alignment_raw > MI_PAGE_MAX_OVERALLOC_ALIGN) {
        if mi_unlikely(offset_raw != 0) {
            _mi_error_message_fmt(
                Errno::EOVERFLOW,
                format_args!(
                    "aligned allocation with a large alignment cannot be used with an alignment offset (size {size}, alignment {alignment_raw}, offset {offset_raw})\n"
                ),
            );
            return core::ptr::null_mut();
        }
        oversize = if size <= MI_SMALL_SIZE_MAX {
            MI_SMALL_SIZE_MAX + 1
        } else {
            size
        };
        let theap = theap
            .map(|theap| theap.ptr().as_ptr())
            .unwrap_or(core::ptr::null_mut());
        p = unsafe { _mi_theap_malloc_zero_ex(theap, oversize, zero, alignment_raw, usable) };
        if p.is_null() {
            return core::ptr::null_mut();
        }
    } else {
        crate::internal::mi_assert_internal!(
            size <= (MI_MAX_ALLOC_SIZE - MI_PADDING_SIZE)
                && alignment_raw <= MI_PAGE_MAX_OVERALLOC_ALIGN
        );
        crate::internal::mi_assert_internal!(size < usize::MAX - alignment_raw);
        oversize = usize::max(size, MI_MAX_ALIGN_SIZE) + alignment_raw - 1;
        let no_guarded_layout = if zero {
            crate::core_types::LayoutRequest::zalloc(oversize)
        } else {
            crate::core_types::LayoutRequest::malloc(oversize)
        };
        let Ok(no_guarded_layout) = no_guarded_layout else {
            crate::internal::mi_assert_internal!(false);
            return core::ptr::null_mut();
        };
        p = if let Some(theap) = theap {
            unsafe {
                mi_theap_malloc_zero_no_guarded(theap, no_guarded_layout, alignment, offset, usable)
            }
        } else {
            unsafe { _mi_theap_malloc_zero(core::ptr::null_mut(), oversize, zero, usable) }
        };
        if p.is_null() {
            return core::ptr::null_mut();
        }
    }

    let align_mask = alignment_raw - 1;
    let poffset = (p as usize + offset_raw) & align_mask;
    let adjust = if poffset == 0 {
        0
    } else {
        alignment_raw - poffset
    };
    crate::internal::mi_assert_internal!(adjust < alignment_raw);
    let aligned_p = (p as usize + adjust) as *mut c_void;

    let page = unsafe { _mi_ptr_page(p) };
    if aligned_p != p {
        unsafe {
            mi_page_set_has_interior_pointers(crate::core_types::PagePtr::new_unchecked(page), true)
        };
        if MI_GUARDED != 0 && adjust >= size_of::<mi_block_t>() {
            let block = p.cast::<mi_block_t>();
            let block = unsafe { crate::core_types::BlockPtr::new_unchecked(block) };
            unsafe {
                crate::core_types::BlockTag::write_aligned_to(block);
            }
        }
        unsafe { _mi_padding_shrink(page, p.cast::<mi_block_t>(), adjust + size) };
    }

    crate::internal::mi_assert_internal!(
        unsafe { mi_page_usable_block_size(page) }.get() >= adjust + size
    );
    crate::internal::mi_assert_internal!(
        ((aligned_p as usize) + offset_raw).is_multiple_of(alignment_raw)
    );
    crate::internal::mi_assert_internal!(
        unsafe { crate::allocator::free::mi_usable_size(aligned_p) } >= size
    );
    crate::internal::mi_assert_internal!(
        unsafe { crate::allocator::free::mi_usable_size(p) }
            == unsafe { crate::allocator::free::mi_usable_size(aligned_p) } + adjust
    );

    if p != aligned_p {
        let usable_size = unsafe { crate::allocator::free::mi_usable_size(aligned_p) };
        unsafe { mi_track_align(p, aligned_p, adjust, usable_size) };
        if !usable.is_null() {
            // SAFETY: caller supplied uniquely writable `usable` storage; update
            // it to reflect the post-alignment remaining capacity.
            unsafe { *usable = usable_size };
        }
    }
    aligned_p
}

/// # Safety
/// `theap` must be `None` only when lazy thread-heap initialization is enabled.
/// `alignment` must be a non-zero power of two, and `usable` must be writable when non-null.
unsafe fn mi_theap_malloc_zero_aligned_at_generic(
    theap: Option<crate::core_types::ThreadHeapLocal>,
    layout: crate::core_types::LayoutRequest,
    alignment: crate::core_types::Alignment,
    offset: crate::core_types::AlignmentOffset,
    usable: *mut usize,
) -> *mut c_void {
    let size = layout.requested().get();
    let alignment_raw = alignment.get();
    let offset_raw = offset.get();
    crate::internal::mi_assert_internal!(alignment_raw != 0 && _mi_is_power_of_two(alignment_raw));
    if mi_unlikely(size > (MI_MAX_ALLOC_SIZE - MI_PADDING_SIZE)) {
        _mi_error_message_fmt(
            Errno::EOVERFLOW,
            format_args!(
                "aligned allocation request is too large (size {size}, alignment {alignment_raw})\n"
            ),
        );
        return core::ptr::null_mut();
    }

    if let Some(local_theap) = theap
        && offset_raw == 0
        && mi_malloc_is_naturally_aligned(layout.requested(), alignment)
    {
        let p = unsafe {
            mi_theap_malloc_zero_no_guarded(local_theap, layout, alignment, offset, usable)
        };
        crate::internal::mi_assert_internal!(
            p.is_null() || (p as usize).is_multiple_of(alignment_raw)
        );
        if mi_likely(((p as usize) & (alignment_raw - 1)) == 0) {
            return p;
        }
        crate::internal::mi_assert!(false);
        unsafe { crate::allocator::free::mi_free(p) };
    }

    unsafe { mi_theap_malloc_zero_aligned_at_overalloc(theap, layout, alignment, offset, usable) }
}

/// # Safety
/// `alignment` must be valid for aligned allocation. Returned memory must be released through this
/// allocator.
pub unsafe extern "C" fn mi_malloc_aligned(size: usize, alignment: usize) -> *mut c_void {
    unsafe {
        mi_theap_malloc_zero_aligned_at(
            _mi_theap_default(),
            size,
            alignment,
            0,
            false,
            core::ptr::null_mut(),
        )
    }
}

/// # Safety
/// `alignment` must be valid for aligned allocation. Returned memory must be released through this
/// allocator.
pub unsafe extern "C" fn mi_zalloc_aligned(size: usize, alignment: usize) -> *mut c_void {
    unsafe {
        mi_theap_malloc_zero_aligned_at(
            _mi_theap_default(),
            size,
            alignment,
            0,
            true,
            core::ptr::null_mut(),
        )
    }
}

unsafe fn mi_heap_malloc_aligned_at_typed(
    heap: BorrowedHeap,
    layout: crate::core_types::LayoutRequest,
    alignment: crate::core_types::Alignment,
    offset: crate::core_types::AlignmentOffset,
) -> *mut c_void {
    let theap = unsafe { raw_theap_to_local_opt(_mi_heap_theap(heap.ptr().as_ptr())) };
    unsafe {
        mi_theap_malloc_zero_aligned_at_req(theap, layout, alignment, offset, core::ptr::null_mut())
    }
}

/// # Safety
/// `heap` must be a valid heap pointer. `alignment` must be valid for aligned allocation.
pub unsafe extern "C" fn mi_heap_malloc_aligned(
    heap: *mut mi_heap_t,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    let Some(heap) = (unsafe { BorrowedHeap::from_allocation_raw(heap) }) else {
        return core::ptr::null_mut();
    };
    let Some((layout, alignment, offset)) = aligned_layout_or_report(size, alignment, 0, false)
    else {
        return core::ptr::null_mut();
    };
    unsafe { mi_heap_malloc_aligned_at_typed(heap, layout, alignment, offset) }
}

/// # Safety
/// `heap` must be a valid heap pointer. `alignment` must be valid for aligned allocation.
pub unsafe extern "C" fn mi_heap_zalloc_aligned(
    heap: *mut mi_heap_t,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    let Some(heap) = (unsafe { BorrowedHeap::from_allocation_raw(heap) }) else {
        return core::ptr::null_mut();
    };
    let Some((layout, alignment, offset)) = aligned_layout_or_report(size, alignment, 0, true)
    else {
        return core::ptr::null_mut();
    };
    unsafe { mi_heap_malloc_aligned_at_typed(heap, layout, alignment, offset) }
}

unsafe fn mi_theap_realloc_zero_aligned_at_req(
    theap: *mut mi_theap_t,
    request: crate::core_types::ReallocRequest,
    alignment: crate::core_types::Alignment,
    offset: crate::core_types::AlignmentOffset,
) -> *mut c_void {
    unsafe {
        mi_theap_realloc_zero_aligned_at_req_usable(
            theap,
            request,
            alignment,
            offset,
            false,
            core::ptr::null_mut(),
            core::ptr::null_mut(),
        )
    }
}

#[inline(always)]
fn can_use_unaligned_realloc(
    p: *const c_void,
    newsize: usize,
    alignment: usize,
    offset: usize,
) -> bool {
    _mi_is_power_of_two(alignment)
        && alignment <= size_of::<usize>()
        && offset == 0
        && (p.is_null() || (p as usize).is_multiple_of(alignment))
        && (MI_GUARDED == 0 || alignment <= 1 || newsize.is_multiple_of(alignment))
}

unsafe fn mi_theap_realloc_zero_aligned_at_req_usable(
    theap: *mut mi_theap_t,
    request: crate::core_types::ReallocRequest,
    alignment: crate::core_types::Alignment,
    offset: crate::core_types::AlignmentOffset,
    in_place_grow: bool,
    usable_pre: *mut usize,
    usable_post: *mut usize,
) -> *mut c_void {
    let layout = request.new_layout();
    let newsize = layout.requested().get();
    let alignment_raw = alignment.get();
    let offset_raw = offset.get();
    let p = request
        .ptr()
        .map(|ptr| ptr.as_ptr())
        .unwrap_or(core::ptr::null_mut());

    crate::internal::mi_assert!(alignment_raw > 0);
    if can_use_unaligned_realloc(p, newsize, alignment_raw, offset_raw) {
        return unsafe {
            crate::allocator::alloc::mi_theap_realloc_request_raw(
                theap,
                request,
                usable_pre,
                usable_post,
                in_place_grow,
            )
        };
    }
    if p.is_null() {
        if !usable_pre.is_null() {
            unsafe { *usable_pre = 0 };
        }
        let theap = unsafe { raw_theap_to_local_opt(theap) };
        return unsafe {
            mi_theap_malloc_zero_aligned_at_req(theap, layout, alignment, offset, usable_post)
        };
    }
    let Some(old) = request.old() else {
        return core::ptr::null_mut();
    };
    let Some(theap_ptr) = (unsafe { crate::allocator::page::_mi_theap_or_default_typed(theap) })
    else {
        return core::ptr::null_mut();
    };
    let size = old.usable().get();
    if !usable_pre.is_null() {
        unsafe { *usable_pre = size };
    }
    if newsize <= size
        && (in_place_grow || newsize >= (size - (size / 2)))
        && newsize > 0
        && (p as usize)
            .wrapping_add(offset_raw)
            .is_multiple_of(alignment_raw)
        && unsafe {
            crate::internal::mi_page_heap(old.page().as_ptr())
                == crate::internal::_mi_theap_heap(theap_ptr.as_ptr())
        }
    {
        if !usable_post.is_null() {
            unsafe { *usable_post = size };
        }
        return p;
    }

    let theap_local = Some(unsafe { crate::core_types::ThreadHeapLocal::new_unchecked(theap_ptr) });
    // Pass `layout` (preserving `Zeroed::Yes`) directly so fresh OS zero pages
    // stay demand-zeroed and reused blocks are zeroed once rather than twice.
    let newp = unsafe {
        mi_theap_malloc_zero_aligned_at_req(theap_local, layout, alignment, offset, usable_post)
    };
    if !newp.is_null() {
        let preserve = crate::core_types::PreserveBytes::new(
            crate::core_types::UsableSize::new(size),
            layout.requested(),
        );
        let copysize = preserve.get();
        unsafe {
            crate::allocator::tracking::mi_track_mem_defined(p, copysize);
            _mi_memcpy(newp, p, copysize);
            crate::allocator::free::mi_free(p);
        }
    }
    newp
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
    usable: &mut usize,
) -> *mut c_void {
    unsafe { mi_theap_malloc_zero_aligned_at(_mi_theap_default(), size, alignment, 0, zero, usable) }
}

/// Internal isolated-heap aligned allocation returning both pointer and block
/// usable size without a secondary page-map lookup.
///
/// # Safety
/// `heap` must be a live initialized heap owned by the calling thread, and
/// `alignment` must be a non-zero power of two.
#[inline]
pub(crate) unsafe fn heap_alloc_aligned_with_usable(
    heap: *mut mi_heap_t,
    size: usize,
    alignment: usize,
    zero: bool,
    usable: &mut usize,
) -> *mut c_void {
    let Some(heap) = (unsafe { BorrowedHeap::from_allocation_raw(heap) }) else {
        return core::ptr::null_mut();
    };
    let theap = unsafe { _mi_heap_theap(heap.ptr().as_ptr()) };
    unsafe { mi_theap_malloc_zero_aligned_at(theap, size, alignment, 0, zero, usable) }
}

#[inline]
unsafe fn theap_realloc_aligned_with_usable(
    theap: *mut mi_theap_t,
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
    zero: bool,
    in_place_grow: bool,
) -> (*mut c_void, usize, usize) {
    let mut usable_pre = 0usize;
    let mut usable_post = 0usize;
    let Some(alignment) = crate::core_types::Alignment::new(alignment) else {
        return (core::ptr::null_mut(), usable_pre, usable_post);
    };
    let offset = crate::core_types::AlignmentOffset::new(0);
    let Ok(layout) = crate::core_types::LayoutRequest::aligned_at(
        newsize,
        alignment.get(),
        offset,
        crate::core_types::Zeroed::from_bool(zero),
    ) else {
        return (core::ptr::null_mut(), usable_pre, usable_post);
    };
    let Some(request) = (unsafe {
        crate::allocator::alloc::mi_realloc_request_from_ptr(p, layout, &mut usable_pre)
    }) else {
        return (core::ptr::null_mut(), usable_pre, usable_post);
    };
    let raw = unsafe {
        mi_theap_realloc_zero_aligned_at_req_usable(
            theap,
            request,
            alignment,
            offset,
            in_place_grow,
            &mut usable_pre,
            &mut usable_post,
        )
    };
    (raw, usable_pre, usable_post)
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
) -> (*mut c_void, usize, usize) {
    unsafe {
        theap_realloc_aligned_with_usable(
            _mi_theap_default(),
            p,
            newsize,
            alignment,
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
    heap: *mut mi_heap_t,
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
    zero: bool,
    in_place_grow: bool,
) -> (*mut c_void, usize, usize) {
    let Some(heap) = (unsafe { BorrowedHeap::from_allocation_raw(heap) }) else {
        return (core::ptr::null_mut(), 0, 0);
    };
    let theap = unsafe { _mi_heap_theap(heap.ptr().as_ptr()) };
    unsafe { theap_realloc_aligned_with_usable(theap, p, newsize, alignment, zero, in_place_grow) }
}

#[inline]
/// # Safety
/// `theap` must be null only when lazy thread-heap initialization is enabled, or otherwise valid.
/// `p` must be null or a pointer previously returned by this allocator, and `alignment` must be
/// valid for aligned allocation.
pub unsafe fn mi_theap_realloc_aligned_at(
    theap: *mut mi_theap_t,
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    if can_use_unaligned_realloc(p, newsize, alignment, offset) {
        let Ok(layout) = crate::core_types::LayoutRequest::malloc(newsize) else {
            return core::ptr::null_mut();
        };
        return unsafe { crate::allocator::alloc::mi_theap_realloc_layout(theap, p, layout) };
    }
    let Some(alignment) = crate::core_types::Alignment::new(alignment) else {
        return core::ptr::null_mut();
    };
    let offset = crate::core_types::AlignmentOffset::new(offset);
    let Ok(layout) = crate::core_types::LayoutRequest::aligned_at(
        newsize,
        alignment.get(),
        offset,
        crate::core_types::Zeroed::No,
    ) else {
        return core::ptr::null_mut();
    };
    let Some(request) = (unsafe {
        crate::allocator::alloc::mi_realloc_request_from_ptr(p, layout, core::ptr::null_mut())
    }) else {
        return core::ptr::null_mut();
    };
    unsafe { mi_theap_realloc_zero_aligned_at_req(theap, request, alignment, offset) }
}

/// # Safety
/// `p` must be null or a pointer previously returned by this allocator, and `alignment` must be
/// valid for aligned allocation.
pub unsafe extern "C" fn mi_realloc_aligned(
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
) -> *mut c_void {
    unsafe { mi_theap_realloc_aligned_at(_mi_theap_default(), p, newsize, alignment, 0) }
}

#[cfg(mi_export_msvc_aliases)]
mod msvc_aliases {
    use core::ffi::c_void;

    use crate::allocator::alloc::calloc_request_or_report;
    use crate::allocator::init::_mi_theap_default;
    use crate::types::mi_theap_t;

    use super::{
        can_use_unaligned_realloc, mi_theap_malloc_zero_aligned_at, mi_theap_realloc_aligned_at,
        mi_theap_realloc_zero_aligned_at_req,
    };

    /// # Safety
    /// `alignment` must be valid for aligned allocation. Returned memory must be released through
    /// this allocator.
    pub(crate) unsafe extern "C" fn mi_malloc_aligned_at(
        size: usize,
        alignment: usize,
        offset: usize,
    ) -> *mut c_void {
        unsafe {
            mi_theap_malloc_zero_aligned_at(
                _mi_theap_default(),
                size,
                alignment,
                offset,
                false,
                core::ptr::null_mut(),
            )
        }
    }

    #[inline]
    unsafe fn mi_theap_recalloc_aligned_at(
        theap: *mut mi_theap_t,
        p: *mut c_void,
        newcount: usize,
        size: usize,
        alignment: usize,
        offset: usize,
    ) -> *mut c_void {
        let Some(request) = calloc_request_or_report(newcount, size) else {
            return core::ptr::null_mut();
        };
        if can_use_unaligned_realloc(p, request.total().get(), alignment, offset) {
            return unsafe {
                crate::allocator::alloc::mi_theap_realloc_layout(theap, p, request.layout())
            };
        }
        let Some(alignment_typed) = crate::core_types::Alignment::new(alignment) else {
            return core::ptr::null_mut();
        };
        let offset = crate::core_types::AlignmentOffset::new(offset);
        let Ok(layout) = crate::core_types::LayoutRequest::aligned_at(
            request.total().get(),
            alignment,
            offset,
            crate::core_types::Zeroed::Yes,
        ) else {
            return core::ptr::null_mut();
        };
        let Some(realloc_request) = (unsafe {
            crate::allocator::alloc::mi_realloc_request_from_ptr(p, layout, core::ptr::null_mut())
        }) else {
            return core::ptr::null_mut();
        };
        unsafe {
            mi_theap_realloc_zero_aligned_at_req(theap, realloc_request, alignment_typed, offset)
        }
    }

    /// # Safety
    /// `p` must be null or a pointer previously returned by this allocator, and `alignment` must be
    /// valid for aligned allocation.
    pub(crate) unsafe extern "C" fn mi_realloc_aligned_at(
        p: *mut c_void,
        newsize: usize,
        alignment: usize,
        offset: usize,
    ) -> *mut c_void {
        unsafe { mi_theap_realloc_aligned_at(_mi_theap_default(), p, newsize, alignment, offset) }
    }

    /// # Safety
    /// `p` must be null or a pointer previously returned by this allocator, and `alignment` must be
    /// valid for aligned allocation.
    pub(crate) unsafe extern "C" fn mi_recalloc_aligned_at(
        p: *mut c_void,
        newcount: usize,
        size: usize,
        alignment: usize,
        offset: usize,
    ) -> *mut c_void {
        unsafe {
            mi_theap_recalloc_aligned_at(_mi_theap_default(), p, newcount, size, alignment, offset)
        }
    }

    /// # Safety
    /// `p` must be null or a pointer previously returned by this allocator, and `alignment` must be
    /// valid for aligned allocation.
    pub(crate) unsafe extern "C" fn mi_recalloc_aligned(
        p: *mut c_void,
        newcount: usize,
        size: usize,
        alignment: usize,
    ) -> *mut c_void {
        unsafe { mi_theap_recalloc_aligned_at(_mi_theap_default(), p, newcount, size, alignment, 0) }
    }
}

#[cfg(mi_export_msvc_aliases)]
pub(crate) use msvc_aliases::{
    mi_malloc_aligned_at, mi_realloc_aligned_at, mi_recalloc_aligned, mi_recalloc_aligned_at,
};

/// # Safety
/// `heap` must be a valid heap pointer. `p` must be null or a pointer previously returned by this
/// allocator, and `alignment` must be valid for aligned allocation.
pub unsafe extern "C" fn mi_heap_realloc_aligned(
    heap: *mut mi_heap_t,
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
) -> *mut c_void {
    let Some(heap) = (unsafe { BorrowedHeap::from_allocation_raw(heap) }) else {
        return core::ptr::null_mut();
    };
    if can_use_unaligned_realloc(p, newsize, alignment, 0) {
        return unsafe {
            mi_theap_realloc_aligned_at(
                _mi_heap_theap(heap.ptr().as_ptr()),
                p,
                newsize,
                alignment,
                0,
            )
        };
    }
    let Some(alignment) = crate::core_types::Alignment::new(alignment) else {
        return core::ptr::null_mut();
    };
    let offset = crate::core_types::AlignmentOffset::new(0);
    let Ok(layout) = crate::core_types::LayoutRequest::aligned_at(
        newsize,
        alignment.get(),
        offset,
        crate::core_types::Zeroed::No,
    ) else {
        return core::ptr::null_mut();
    };
    let Some(request) = (unsafe {
        crate::allocator::alloc::mi_realloc_request_from_ptr(p, layout, core::ptr::null_mut())
    }) else {
        return core::ptr::null_mut();
    };
    let theap = unsafe { _mi_heap_theap(heap.ptr().as_ptr()) };
    unsafe { mi_theap_realloc_zero_aligned_at_req(theap, request, alignment, offset) }
}
