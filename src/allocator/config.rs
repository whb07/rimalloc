//! Pure allocator geometry, size-class, page-map, and build-mode constants.
//!
//! This module sits at the bottom of `crate::allocator` and has zero upward
//! dependencies on runtime subsystems, breaking circular constant imports
//! between arenas, pages, stats, options, OS memory, and the page map.

#![deny(unsafe_code)]

use core::mem::size_of;

use crate::internal::bitmap::{BCHUNK_BITS, BITMAP_MAX_BIT_COUNT};
use crate::internal::{DEBUG_MODE, TRACK_ASAN, TRACK_VALGRIND};

pub(crate) const INTPTR_SIZE: usize = size_of::<usize>();

pub(crate) const KIB: usize = 1024;
pub(crate) const MIB: usize = KIB * KIB;
pub(crate) const GIB: usize = MIB * KIB;

/// Maximum virtual address bits in a user-space pointer, as in `mimalloc/bits.h`.
pub(crate) const MAX_VA_BITS: usize = crate::pal::MAX_VABITS;

pub(crate) const MAX_ALIGN_SIZE: usize = 16;

// Build-mode feature flags derived from `cfg!` and `crate::internal`.
pub(crate) const STATS_ENABLED: bool = DEBUG_MODE || cfg!(feature = "bench-diagnostics");
pub(crate) const PADDING_ENABLED: bool =
    cfg!(feature = "secure") || DEBUG_MODE || TRACK_VALGRIND || TRACK_ASAN;
pub(crate) const PADDING_CHECK: bool = PADDING_ENABLED && (cfg!(feature = "secure") || DEBUG_MODE);
pub(crate) const ENCODE_FREELIST: bool = cfg!(feature = "secure") || DEBUG_MODE;

/// Size of `BlockPadding` (`{ canary: u32, delta: u32 }`), verified by static assertion in `padding`.
pub(crate) const BLOCK_PADDING_SIZE: usize = 2 * size_of::<u32>();
pub(crate) const PADDING_SIZE: usize = if PADDING_ENABLED {
    BLOCK_PADDING_SIZE
} else {
    0
};
const PADDING_WORDS: usize = if PADDING_SIZE == 0 {
    0
} else {
    PADDING_SIZE.div_ceil(INTPTR_SIZE)
};

// Arena geometry constants.
pub(crate) const ARENA_SLICE_SIZE: usize = 8192 * INTPTR_SIZE;
pub(crate) const ARENA_SLICE_SHIFT: usize = ARENA_SLICE_SIZE.trailing_zeros() as usize;
pub(crate) const ARENA_SLICE_ALIGN: usize = ARENA_SLICE_SIZE;
pub(crate) const ARENA_BCHUNK_BITS: usize = BCHUNK_BITS;
pub(crate) const ARENA_MIN_SIZE: usize = ARENA_BCHUNK_BITS * ARENA_SLICE_SIZE;
pub(crate) const ARENA_MAX_CHUNK_OBJ_SIZE: usize = ARENA_MIN_SIZE;
pub(crate) const META_PAGE_SIZE: usize = ARENA_SLICE_SIZE;
pub(crate) const PAGE_BLOCK_START_MAX_OFFSET: usize = 8 * (usize::BITS as usize);

const ARENA_MIN_OBJ_SLICES: usize = 1;
pub(crate) const ARENA_MIN_OBJ_SIZE: usize = ARENA_MIN_OBJ_SLICES * ARENA_SLICE_SIZE;
pub(crate) const MAX_ARENAS: usize = 160;
pub(crate) const ARENA_MAX_SIZE: usize = BITMAP_MAX_BIT_COUNT * ARENA_SLICE_SIZE;

// Page geometry & size-class constants.
pub(crate) const PAGE_MIN_COMMIT_SIZE: usize = ARENA_SLICE_SIZE;
pub(crate) const PAGE_MAX_OVERALLOC_ALIGN: usize = ARENA_SLICE_SIZE;
pub(crate) const PAGE_ALIGN: usize = ARENA_SLICE_ALIGN;
pub(crate) const PAGE_MAX_START_BLOCK_ALIGN2: usize = 4 * KIB;

const SMALL_WORDS_MAX: usize = 128;
pub(crate) const SMALL_SIZE_MAX: usize = SMALL_WORDS_MAX * INTPTR_SIZE;
pub(crate) const BIN_HUGE: usize = 73;
pub(crate) const BIN_FULL: usize = BIN_HUGE + 1;
pub(crate) const BIN_COUNT: usize = BIN_FULL + 1;
pub(crate) const ARENA_BIN_COUNT: usize = BIN_COUNT;
pub(crate) const PAGES_DIRECT: usize = SMALL_WORDS_MAX + PADDING_WORDS + 1;

pub(crate) const SMALL_PAGE_SIZE: usize = ARENA_SLICE_SIZE;
pub(crate) const MEDIUM_PAGE_SIZE: usize = 8 * SMALL_PAGE_SIZE;
pub(crate) const LARGE_PAGE_SIZE: usize = INTPTR_SIZE * MEDIUM_PAGE_SIZE;
pub(crate) const LARGE_MAX_OBJ_SIZE: usize = LARGE_PAGE_SIZE / 8;
pub(crate) const LARGE_MAX_OBJ_WORDS: usize = LARGE_MAX_OBJ_SIZE / INTPTR_SIZE;

// Packed `Page::xthread_id` flag bits and abandoned-mapped sentinel.
pub(crate) const PAGE_IN_FULL_QUEUE: usize = 0x01;
pub(crate) const PAGE_HAS_INTERIOR_POINTERS: usize = 0x02;
pub(crate) const PAGE_FLAG_MASK: usize = 0x03;
pub(crate) const THREADID_ABANDONED_MAPPED: usize = PAGE_FLAG_MASK + 1;

// Page-map geometry constants.
pub(crate) const PAGE_MAP_SUB_SHIFT: usize = 13;
pub(crate) const PAGE_MAP_SUB_COUNT: usize = 1usize << PAGE_MAP_SUB_SHIFT;
const PAGE_MAP_SHIFT: usize = MAX_VA_BITS - PAGE_MAP_SUB_SHIFT - ARENA_SLICE_SHIFT;
pub(crate) const PAGE_MAP_MAX_COUNT: usize = 1usize << PAGE_MAP_SHIFT;

// Debug poison fill bytes.
pub(crate) const DEBUG_UNINIT_BYTE: u8 = 0xD0;
pub(crate) const DEBUG_FREED_BYTE: u8 = 0xDF;
pub(crate) const DEBUG_PADDING_BYTE: u8 = 0xDE;

#[inline]
pub(crate) const fn slices_for_size(size: usize) -> usize {
    size.div_ceil(ARENA_SLICE_SIZE)
}

#[inline]
pub(crate) const fn size_of_slices(bcount: usize) -> usize {
    bcount * ARENA_SLICE_SIZE
}
