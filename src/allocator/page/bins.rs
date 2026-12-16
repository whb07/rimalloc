use core::mem::size_of;

use crate::allocator::config::{BIN_FULL, LARGE_MAX_OBJ_WORDS, PAGES_DIRECT};
use crate::allocator::page::PagePtr;
use crate::allocator::scalar::{DirectBin, PaddedSize};
use crate::allocator::stats::BIN_HUGE;
use crate::internal::{alloc_debug_assert, words_for_bytes};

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
    let bin = bin_index_for_wsize(crate::internal::words_for_bytes(size));
    alloc_debug_assert!(bin > 0 && bin <= BIN_HUGE);
    bin
}

#[inline(always)]
fn bin_from_raw_size(size: usize) -> crate::allocator::scalar::Bin {
    let bin = bin_index_for_size(size);
    alloc_debug_assert!(u16::try_from(bin).is_ok());
    alloc_debug_assert!(bin < crate::allocator::config::BIN_COUNT);
    unsafe { crate::allocator::scalar::Bin::new_unchecked(bin as u16) }
}

#[inline(always)]
pub(crate) fn bin_from_padded(
    padded: crate::allocator::scalar::PaddedSize,
) -> crate::allocator::scalar::Bin {
    bin_from_raw_size(padded.get())
}

#[inline(always)]
pub(crate) fn bin_from_block_size(
    block_size: crate::allocator::scalar::BlockSize,
) -> crate::allocator::scalar::Bin {
    bin_from_raw_size(block_size.get())
}

#[inline(always)]
pub(crate) fn bin_from_usable(
    usable: crate::allocator::scalar::UsableSize,
) -> crate::allocator::scalar::Bin {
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
    if start < direct_idx {
        start
    } else {
        direct_idx
    }
}

#[inline(always)]
fn rounded_size_small(padded: crate::allocator::scalar::PaddedSize) -> usize {
    bin_block_size(bin_from_padded(padded).as_usize())
}

pub(crate) fn rounded_alloc_size_typed(size: crate::allocator::scalar::RequestedSize) -> usize {
    if size.get() == 0 {
        return size_of::<usize>();
    }
    let sz = size.effective_size();
    let size = crate::allocator::scalar::RequestedSize::new(sz);
    if sz <= super::LARGE_MAX_OBJ_SIZE {
        let Ok(padded) = size.checked_padded() else {
            return sz;
        };
        rounded_size_small(padded)
    } else if sz <= super::MAX_ALLOC_SIZE {
        let Ok(padded) = size.checked_padded() else {
            return sz;
        };
        let os_page_size = crate::allocator::os::os_page_size_typed().get();
        crate::internal::align_up(padded.get(), os_page_size)
    } else {
        sz
    }
}

#[cfg(any(rimalloc_export_libc_aliases, rimalloc_osx_interpose))]
pub(crate) fn rounded_alloc_size(size: usize) -> usize {
    rounded_alloc_size_typed(crate::allocator::scalar::RequestedSize::new(size))
}

impl PagePtr {
    /// Classify a page into its owning thread-heap queue bin.
    ///
    /// # Safety
    /// `self` must be nonnull and point to live initialized allocator page
    /// metadata. Its full flag and the geometry, MemId, reserved count, and block
    /// size used by huge/normal classification must remain readable and stable for
    /// the reads reached by the full-then-huge short circuit. A normal page's block
    /// size must be nonzero. Page teardown, classification/geometry mutation, and
    /// incompatible diagnostic callback reentry are excluded; any diagnostic
    /// callback and opaque argument reached by an assertion must remain valid and
    /// must not unwind.
    #[inline]
    pub(crate) unsafe fn bin(self) -> crate::allocator::scalar::Bin {
        // SAFETY: the caller keeps this live page's initialized full flag stable for the first
        // classification read, which intentionally precedes all huge-page metadata reads.
        let bin = if unsafe { self.is_in_full() } {
            BIN_FULL
        } else if unsafe {
            // SAFETY: after the full-page fast path, the caller keeps the page's initialized
            // geometry, MemId, reserved count, and block size live and stable for huge
            // classification.
            self.is_huge()
        } {
            BIN_HUGE
        } else {
            // SAFETY: the remaining normal page has a live initialized nonzero block size stable
            // for this read and unchecked typed materialization.
            let block_size = unsafe { self.block_size() };
            bin_from_block_size(block_size).as_usize()
        };
        alloc_debug_assert!(bin <= BIN_FULL);
        alloc_debug_assert!(u16::try_from(bin).is_ok());
        // SAFETY: `BIN_FULL` is the last valid bin, and the assertion above proves `bin` fits the
        // fixed queue table and the `u16` representation.
        unsafe { crate::allocator::scalar::Bin::new_unchecked(bin as u16) }
    }

    /// # Safety
    /// `self` must point to page metadata owned by this allocator.
    #[inline(never)]
    pub(crate) unsafe fn stats_bin(self) -> usize {
        unsafe {
            let bin = if self.is_huge() {
                BIN_HUGE
            } else {
                bin_from_block_size(self.block_size()).as_usize()
            };
            alloc_debug_assert!(bin <= BIN_HUGE);
            bin
        }
    }
}
