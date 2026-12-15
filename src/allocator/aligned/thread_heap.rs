use crate::allocator::alloc::_mi_page_malloc_zero_typed;
use crate::allocator::thread_heap::mi_theap_malloc_use_guarded;
use crate::allocator::tracking::mi_track_malloc;
use crate::core_types::AllocatedBlock;
use crate::types::{MI_SMALL_SIZE_MAX, mi_theap_t};

use super::{
    MI_GUARDED, MI_PAGE_MAX_OVERALLOC_ALIGN, aligned_layout_or_report,
    mi_theap_malloc_guarded_aligned, mi_theap_malloc_zero_aligned_at_generic,
    raw_theap_to_local_opt,
};

/// # Safety
/// `theap` must be null only when lazy thread-heap initialization is enabled, or otherwise valid.
/// `alignment` must be a non-zero power of two.
pub(crate) unsafe fn mi_theap_malloc_zero_aligned_at(
    theap: *mut mi_theap_t,
    size: usize,
    alignment: usize,
    offset: usize,
    zero: bool,
) -> Option<AllocatedBlock> {
    let (layout, alignment, offset) = aligned_layout_or_report(size, alignment, offset, zero).ok()?;
    let theap = unsafe { raw_theap_to_local_opt(theap) };
    unsafe { mi_theap_malloc_zero_aligned_at_req(theap, layout, alignment, offset) }
}

/// # Safety
/// `theap` must be `None` only when lazy thread-heap initialization is enabled.
pub(crate) unsafe fn mi_theap_malloc_zero_aligned_at_req(
    theap: Option<crate::core_types::ThreadHeapLocal>,
    layout: crate::core_types::LayoutRequest,
    alignment: crate::core_types::Alignment,
    offset: crate::core_types::AlignmentOffset,
) -> Option<AllocatedBlock> {
    let size = layout.requested().get();
    let alignment_raw = alignment.get();
    let offset_raw = offset.get();
    let zero = layout.zeroed() == crate::core_types::Zeroed::Yes;

    if let Some(local_theap) = theap
        && MI_GUARDED
        && offset_raw == 0
        && alignment_raw < MI_PAGE_MAX_OVERALLOC_ALIGN
        && unsafe { mi_theap_malloc_use_guarded(local_theap, layout.effective()) }
    {
        return unsafe { mi_theap_malloc_guarded_aligned(local_theap, layout, alignment, offset) };
    }

    if let Some(local_theap) = theap
        && size <= MI_SMALL_SIZE_MAX
        && alignment_raw <= size
    {
        let align_mask = alignment_raw - 1;
        let padded = layout.padded();
        let available = unsafe {
            crate::allocator::thread_heap::_mi_theap_get_free_small_page_typed(local_theap, padded)
        };
        if let Some(available) = available {
            let page_ptr = available.page();
            let free = unsafe { page_ptr.free_raw() };
            if free.addr().wrapping_add(offset_raw) & align_mask == 0 {
                // SAFETY: `available` came from `local_theap`'s direct cache in
                // this exclusive local allocation epoch; its padded size fits the
                // selected live page.
                let block = unsafe {
                    _mi_page_malloc_zero_typed(
                        local_theap,
                        available,
                        padded,
                        crate::core_types::Zeroed::from_bool(zero),
                    )
                };
                crate::internal::mi_assert_internal!(
                    block
                        .as_ptr()
                        .addr()
                        .wrapping_add(offset_raw)
                        .is_multiple_of(alignment_raw)
                );
                unsafe { mi_track_malloc(block.as_c_void(), size, zero) };
                return Some(block);
            }
        }
    }

    unsafe { mi_theap_malloc_zero_aligned_at_generic(theap, layout, alignment, offset) }
}
