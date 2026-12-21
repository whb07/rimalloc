use core::mem::size_of;

use crate::allocator::config::{BIN_COUNT, BIN_HUGE, LARGE_MAX_OBJ_WORDS, PAGES_DIRECT};
use crate::allocator::os;
use crate::allocator::page::model::SharedPage;
use crate::allocator::scalar::{Bin, BlockSize, DirectBin, PaddedSize, RequestedSize, UsableSize};
use crate::internal::{align_up, alloc_debug_assert, words_for_bytes};
use crate::pal::Pal;

#[inline(always)]
pub(crate) fn direct_bin_from_size(size: usize) -> DirectBin {
    let idx = words_for_bytes(size);
    alloc_debug_assert!(idx < PAGES_DIRECT);
    alloc_debug_assert!(u16::try_from(idx).is_ok());
    unsafe { DirectBin::new_unchecked(idx as u16) }
}

#[inline(always)]
pub(crate) fn direct_bin_from_padded(padded: PaddedSize) -> DirectBin {
    direct_bin_from_size(padded.get())
}

/// Word count for each normal page-queue bin plus the huge sentinel bin.
const PAGE_QUEUE_WORD_SIZES: [usize; BIN_HUGE + 1] = [
    1,
    1,
    2,
    3,
    4,
    5,
    6,
    7,
    8,
    10,
    12,
    14,
    16,
    20,
    24,
    28,
    32,
    40,
    48,
    56,
    64,
    80,
    96,
    112,
    128,
    160,
    192,
    224,
    256,
    320,
    384,
    448,
    512,
    640,
    768,
    896,
    1024,
    1280,
    1536,
    1792,
    2048,
    2560,
    3072,
    3584,
    4096,
    5120,
    6144,
    7168,
    8192,
    10240,
    12288,
    14336,
    16384,
    20480,
    24576,
    28672,
    32768,
    40960,
    49152,
    57344,
    65536,
    81920,
    98304,
    114_688,
    131_072,
    163_840,
    196_608,
    229_376,
    262_144,
    327_680,
    393_216,
    458_752,
    524_288,
    LARGE_MAX_OBJ_WORDS + 1,
];

#[inline(always)]
pub(crate) const fn bin_index_for_wsize(mut wsize: usize) -> usize {
    if wsize <= 8 {
        return if wsize <= 1 { 1 } else { (wsize + 1) & !1 };
    }

    if wsize > LARGE_MAX_OBJ_WORDS {
        return BIN_HUGE;
    }

    wsize -= 1;
    let b = wsize.ilog2() as usize;
    ((b << 2) + ((wsize >> (b - 2)) & 0x03)) - 3
}

#[inline(always)]
pub(crate) fn bin_index_for_size(size: usize) -> usize {
    let bin = bin_index_for_wsize(words_for_bytes(size));
    alloc_debug_assert!(bin > 0 && bin <= BIN_HUGE);
    bin
}

#[inline(always)]
fn bin_from_raw_size(size: usize) -> Bin {
    let bin = bin_index_for_size(size);
    alloc_debug_assert!(u16::try_from(bin).is_ok());
    alloc_debug_assert!(bin < BIN_COUNT);
    unsafe { Bin::new_unchecked(bin as u16) }
}

#[inline(always)]
pub(crate) fn bin_from_padded(padded: PaddedSize) -> Bin {
    bin_from_raw_size(padded.get())
}

#[inline(always)]
pub(crate) fn bin_from_block_size(block_size: BlockSize) -> Bin {
    bin_from_raw_size(block_size.get())
}

#[inline(always)]
pub(crate) fn bin_from_usable(usable: UsableSize) -> Bin {
    bin_from_raw_size(usable.get())
}

/// Compile-time block size in bytes for `bin` (`0..=BIN_HUGE`), used by static
/// queue-table construction.
#[inline]
pub(crate) const fn bin_block_size_const(bin: usize) -> usize {
    assert!(bin <= BIN_HUGE);
    PAGE_QUEUE_WORD_SIZES[bin] * size_of::<usize>()
}

/// Runtime block size in bytes for `bin` (`0..=BIN_HUGE`), using
/// `alloc_debug_assert!` so a tripped debug check aborts cleanly without
/// unwinding across an allocator/FFI boundary.
#[inline]
pub(crate) fn bin_block_size(bin: usize) -> usize {
    alloc_debug_assert!(bin <= BIN_HUGE);
    PAGE_QUEUE_WORD_SIZES[bin] * size_of::<usize>()
}

/// First direct-cache word slot covered by `bin` (inclusive up to `direct_idx`).
#[inline]
pub(crate) fn direct_cache_start(bin: usize, direct_idx: usize) -> usize {
    if direct_idx <= 1 {
        return 0;
    }
    alloc_debug_assert!(bin > 0 && bin < BIN_HUGE);
    let mut prev = bin - 1;
    while prev > 0 && bin_index_for_wsize(PAGE_QUEUE_WORD_SIZES[prev]) == bin {
        prev -= 1;
    }
    let start = 1 + PAGE_QUEUE_WORD_SIZES[prev];
    start.min(direct_idx)
}

pub(crate) fn rounded_alloc_size_typed<P: Pal>(size: RequestedSize) -> usize {
    let sz = size.get();
    if sz == 0 {
        return size_of::<usize>();
    }
    if sz > super::MAX_ALLOC_SIZE {
        return sz;
    }
    let Ok(padded) = size.checked_padded() else {
        return sz;
    };
    if sz <= super::LARGE_MAX_OBJ_SIZE {
        bin_block_size(bin_from_padded(padded).as_usize())
    } else {
        align_up(padded.get(), os::page_size::<P>())
    }
}

#[cfg(any(rimalloc_export_libc_aliases, rimalloc_osx_interpose))]
pub(crate) fn rounded_alloc_size<P: Pal>(size: usize) -> usize {
    rounded_alloc_size_typed::<P>(RequestedSize::new(size))
}

impl SharedPage {
    /// Classify a page into its owning thread-heap queue bin. The in-full
    /// flag is read first: a full page is not classified by size.
    #[inline]
    pub(crate) fn bin(&self) -> Bin {
        if self.is_in_full() {
            Bin::FULL
        } else if self.is_huge() {
            Bin::HUGE
        } else {
            bin_from_block_size(self.block_size())
        }
    }

    #[inline(never)]
    pub(crate) fn stats_bin(&self) -> usize {
        let bin = if self.is_huge() {
            BIN_HUGE
        } else {
            bin_from_block_size(self.block_size()).as_usize()
        };
        alloc_debug_assert!(bin <= BIN_HUGE);
        bin
    }
}
