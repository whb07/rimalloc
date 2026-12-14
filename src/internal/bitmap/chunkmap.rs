use core::sync::atomic::Ordering;

use crate::allocator::stats::{
    MI_CBIN_COUNT, MI_CBIN_HUGE, MI_CBIN_LARGE, MI_CBIN_MEDIUM, MI_CBIN_NONE, MI_CBIN_OTHER,
    MI_CBIN_SMALL, mi_chunkbin_t,
};
use crate::types::MI_ENABLE_LARGE_PAGES;

use super::{
    MI_BCHUNK_BITS, MI_BFIELD_BITS, mi_bbitmap_chunk, mi_bbitmap_chunk_count, mi_bbitmap_t,
    mi_bchunk_all_are_clear_relaxed, mi_bchunk_all_are_set_relaxed, mi_bchunk_clear, mi_bchunk_set,
    mi_bitmap_chunk, mi_bitmap_chunk_count, mi_bitmap_t,
};

#[inline]
pub(super) unsafe fn mi_bitmap_chunkmap_set(bitmap: *const mi_bitmap_t, chunk_idx: usize) {
    crate::internal::mi_debug_assert!(unsafe { mi_bitmap_chunk_count(bitmap) } > chunk_idx);
    mi_bchunk_set(unsafe { &(*bitmap).chunkmap }, chunk_idx, None);
}

#[inline(never)]
pub(super) unsafe fn mi_bitmap_chunkmap_try_clear(
    bitmap: *const mi_bitmap_t,
    chunk_idx: usize,
) -> bool {
    crate::internal::mi_debug_assert!(unsafe { mi_bitmap_chunk_count(bitmap) } > chunk_idx);
    let chunk = unsafe { mi_bitmap_chunk(bitmap, chunk_idx) };
    if !mi_bchunk_all_are_clear_relaxed(chunk) {
        return false;
    }
    let chunkmap = unsafe { &(*bitmap).chunkmap };
    mi_bchunk_clear(chunkmap, chunk_idx, None);
    if !mi_bchunk_all_are_clear_relaxed(chunk) {
        mi_bchunk_set(chunkmap, chunk_idx, None);
        return false;
    }
    true
}

#[inline(never)]
pub(super) unsafe fn mi_bbitmap_set_chunk_bin(
    bbitmap: *const mi_bbitmap_t,
    chunk_idx: usize,
    bin: mi_chunkbin_t,
) {
    crate::internal::mi_debug_assert!(unsafe { mi_bbitmap_chunk_count(bbitmap) } > chunk_idx);
    let mut ibin = MI_CBIN_SMALL;
    while (ibin as i32) < (MI_CBIN_NONE as i32) {
        let bin_map = unsafe { &(*bbitmap).chunkmap_bins[ibin as usize] };
        if ibin == bin {
            mi_bchunk_set(bin_map, chunk_idx, None);
        } else {
            mi_bchunk_clear(bin_map, chunk_idx, None);
        }
        ibin = mi_chunkbin_inc(ibin);
    }
}

#[inline]
unsafe fn mi_bbitmap_chunkmap_set_max(bbitmap: *const mi_bbitmap_t, chunk_idx: usize) {
    let max_accessed = unsafe { &(*bbitmap).chunk_max_accessed };
    if chunk_idx > max_accessed.load(Ordering::Relaxed) {
        max_accessed.fetch_max(chunk_idx, Ordering::Relaxed);
    }
}

#[inline]
pub(super) unsafe fn mi_bbitmap_chunkmap_set(
    bbitmap: *const mi_bbitmap_t,
    chunk_idx: usize,
    check_all_set: bool,
) {
    crate::internal::mi_debug_assert!(unsafe { mi_bbitmap_chunk_count(bbitmap) } > chunk_idx);
    if check_all_set && mi_bchunk_all_are_set_relaxed(unsafe { mi_bbitmap_chunk(bbitmap, chunk_idx) })
    {
        unsafe { mi_bbitmap_set_chunk_bin(bbitmap, chunk_idx, MI_CBIN_NONE) };
    }
    mi_bchunk_set(unsafe { &(*bbitmap).chunkmap }, chunk_idx, None);
    unsafe { mi_bbitmap_chunkmap_set_max(bbitmap, chunk_idx) };
}

#[inline(never)]
pub(super) unsafe fn mi_bbitmap_chunkmap_try_clear(
    bbitmap: *const mi_bbitmap_t,
    chunk_idx: usize,
) -> bool {
    crate::internal::mi_debug_assert!(unsafe { mi_bbitmap_chunk_count(bbitmap) } > chunk_idx);
    let chunk = unsafe { mi_bbitmap_chunk(bbitmap, chunk_idx) };
    if !mi_bchunk_all_are_clear_relaxed(chunk) {
        return false;
    }
    let chunkmap = unsafe { &(*bbitmap).chunkmap };
    mi_bchunk_clear(chunkmap, chunk_idx, None);
    if !mi_bchunk_all_are_clear_relaxed(chunk) {
        mi_bchunk_set(chunkmap, chunk_idx, None);
        return false;
    }
    unsafe { mi_bbitmap_chunkmap_set_max(bbitmap, chunk_idx) };
    true
}

#[inline]
pub(super) fn mi_chunkbin_inc(bbin: mi_chunkbin_t) -> mi_chunkbin_t {
    crate::internal::mi_debug_assert!((bbin as i32) < (MI_CBIN_COUNT as i32));
    match bbin {
        MI_CBIN_SMALL => MI_CBIN_OTHER,
        MI_CBIN_OTHER => MI_CBIN_MEDIUM,
        MI_CBIN_MEDIUM => MI_CBIN_LARGE,
        MI_CBIN_LARGE => MI_CBIN_HUGE,
        MI_CBIN_HUGE => MI_CBIN_NONE,
        MI_CBIN_NONE | MI_CBIN_COUNT => unreachable!(),
    }
}

#[inline]
pub(super) fn mi_chunkbin_of(slice_count: usize) -> mi_chunkbin_t {
    if slice_count == 1 {
        MI_CBIN_SMALL
    } else if slice_count == 8 {
        MI_CBIN_MEDIUM
    } else if MI_ENABLE_LARGE_PAGES != 0 && slice_count == MI_BFIELD_BITS {
        MI_CBIN_LARGE
    } else if slice_count > MI_BCHUNK_BITS {
        MI_CBIN_HUGE
    } else {
        MI_CBIN_OTHER
    }
}
