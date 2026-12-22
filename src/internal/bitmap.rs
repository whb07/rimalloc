//! Concurrent hierarchical bitmaps (`Bitmap`) and binned bitmaps (`BinnedBitmap`).
//!
//! Each bitmap consists of a cache-line-aligned fixed header followed immediately
//! in memory by `chunk_count` contiguous [`BitChunk`] elements. Calling
//! [`Bitmap::from_raw`] or [`BinnedBitmap::from_raw`] splits a raw allocation
//! pointer once into disjoint references to the header metadata and trailing
//! chunk slice, allowing every bitmap operation on [`BitmapRef`] and
//! [`BinnedBitmapRef`] to run in 100% safe Rust without shrinking provenance.

use core::ops::ControlFlow;
use core::ptr;
// `--cfg loom` test builds run the real bitmap code, including `bfield` and
// `chunkmap`, under loom (`loom_models.rs`, `scripts/check-concurrency-models.sh`).
#[cfg(not(all(test, loom)))]
use core::sync::atomic::{AtomicUsize, Ordering};
#[cfg(all(test, loom))]
use loom::sync::atomic::{AtomicUsize, Ordering};

use super::alloc_debug_assert;
#[cfg(rimalloc_inspect)]
use crate::allocator::inspect;

mod bfield;
mod chunkmap;
#[cfg(all(test, loom))]
mod loom_models;

use bfield::{
    ChunkSlices, ClearOutcome, CycleBits, FieldMasks, SetBits, atomic_clear_mask,
    atomic_clear_once_set, atomic_is_set, atomic_matches_mask, atomic_popcount_mask,
    atomic_set_all, atomic_set_mask, atomic_try_clear_all, atomic_try_clear_mask,
    atomic_try_clear_mask_of, field_mask, highest_bit, least_bit,
};
use chunkmap::ChunkBin;

pub(crate) const BFIELD_BITS: usize = usize::BITS as usize;
pub(crate) const BFIELD_BITS_SHIFT: usize = BFIELD_BITS.trailing_zeros() as usize;
const BFIELD_LO_BIT8: usize = (!0usize) / 0xFF;
const BFIELD_HI_BIT8: usize = BFIELD_LO_BIT8 << 7;

pub(crate) const BCHUNK_BITS: usize = 64 * core::mem::size_of::<usize>();
pub(crate) const BCHUNK_SIZE: usize = BCHUNK_BITS / 8;
pub(crate) const BCHUNK_FIELDS: usize = BCHUNK_BITS / BFIELD_BITS;

pub(crate) const BITMAP_MAX_CHUNK_COUNT: usize = BCHUNK_BITS;
pub(crate) const BITMAP_MAX_BIT_COUNT: usize = BITMAP_MAX_CHUNK_COUNT * BCHUNK_BITS;

/// Computed byte size and chunk count for a variable-length bitmap allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BitmapLayout {
    pub(crate) bytes: usize,
    pub(crate) chunk_count: usize,
}

/// Decision returned by a [`BitmapRef::try_find_and_claim`] visitor after a
/// candidate bit has been cleared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaimDecision {
    /// The visitor accepted the claimed bit; keep it cleared and stop scanning.
    Claimed,
    /// The visitor declined; restore the bit (and its chunkmap summary bit) and continue.
    DeclineAndRestore,
}

/// Action returned by a [`BitmapRef::drain_aligned_ranges`] visitor for a
/// drained bit run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DrainAction {
    /// Keep the visited run cleared.
    Consumed,
    /// Restore the visited run (and keep its chunk marked non-empty) so a later
    /// pass can retry it.
    Retain,
}

/// One 64-byte cache-line-aligned chunk of `BCHUNK_BITS` atomic bits.
#[repr(C, align(64))]
#[derive(Debug)]
pub(crate) struct BitChunk {
    pub(super) bfields: [AtomicUsize; BCHUNK_FIELDS],
}

impl Default for BitChunk {
    fn default() -> Self {
        Self {
            bfields: core::array::from_fn(|_| AtomicUsize::new(0)),
        }
    }
}

/// Fixed 128-byte header of a compact variable-length bitmap; `chunk_count`
/// trailing [`BitChunk`] elements follow immediately after this header in the
/// same allocation.
#[repr(C, align(64))]
#[derive(Debug)]
pub(crate) struct Bitmap {
    chunk_count: AtomicUsize,
    _padding: [usize; BCHUNK_FIELDS - 1],
    chunkmap: BitChunk,
}

/// Fixed 448-byte header of a compact variable-length binned bitmap;
/// `chunk_count` trailing [`BitChunk`] elements follow immediately after this
/// header in the same allocation.
#[repr(C, align(64))]
#[derive(Debug)]
pub(crate) struct BinnedBitmap {
    chunk_count: AtomicUsize,
    chunk_max_accessed: AtomicUsize,
    bit_count: AtomicUsize,
    _padding: [usize; BCHUNK_FIELDS - 3],
    chunkmap: BitChunk,
    chunkmap_bins: [BitChunk; ChunkBin::COUNT],
}

#[cfg(rimalloc_inspect)]
impl Bitmap {
    pub(crate) const FIELDS: inspect::Fields = inspect::fields!(Bitmap { chunk_count });
}

#[cfg(rimalloc_inspect)]
impl BinnedBitmap {
    pub(crate) const FIELDS: inspect::Fields = inspect::fields!(BinnedBitmap { chunk_count });
}

const _: () = {
    assert!(core::mem::size_of::<BitChunk>() == BCHUNK_SIZE);
    assert!(core::mem::size_of::<Bitmap>() == 2 * BCHUNK_SIZE);
    assert!(core::mem::size_of::<BinnedBitmap>() == (ChunkBin::COUNT + 2) * BCHUNK_SIZE);
};

/// Safe borrowed view over an initialized [`Bitmap`] and its trailing chunks.
#[derive(Clone, Copy)]
pub(crate) struct BitmapRef<'a> {
    pub(super) chunkmap: &'a BitChunk,
    pub(super) chunks: &'a [BitChunk],
}

/// Safe borrowed view over an initialized [`BinnedBitmap`] and its trailing chunks.
#[derive(Clone, Copy)]
pub(crate) struct BinnedBitmapRef<'a> {
    pub(super) base: BitmapRef<'a>,
    pub(super) chunk_max_accessed: &'a AtomicUsize,
    pub(super) bit_count: &'a AtomicUsize,
    pub(super) chunkmap_bins: &'a [BitChunk; ChunkBin::COUNT],
}

impl Bitmap {
    /// Computes the total byte size and chunk count required for `bit_count` bits.
    #[inline]
    pub(crate) const fn layout(bit_count: usize) -> BitmapLayout {
        if bit_count == 0 {
            return BitmapLayout {
                bytes: 0,
                chunk_count: 0,
            };
        }
        let chunk_count = bit_count.div_ceil(BCHUNK_BITS);
        BitmapLayout {
            bytes: (chunk_count + 2) * BCHUNK_SIZE,
            chunk_count,
        }
    }

    /// Initializes a bitmap in place inside caller-provided zeroed storage.
    ///
    /// # Safety
    /// `ptr` must be aligned to `align_of::<Self>()` and point to at least
    /// `Self::layout(bit_count).bytes` bytes of zeroed writable storage.
    pub(crate) unsafe fn init_in_place(ptr: *mut Self, bit_count: usize) {
        let layout = Self::layout(bit_count);
        if layout.bytes == 0 {
            return;
        }
        alloc_debug_assert!(layout.chunk_count <= BITMAP_MAX_CHUNK_COUNT);
        unsafe {
            (*ptr::addr_of!((*ptr).chunk_count)).store(layout.chunk_count, Ordering::Release);
        }
    }

    /// Borrows an initialized [`Bitmap`] allocation as a safe [`BitmapRef`].
    ///
    /// # Safety
    /// `ptr` must point to an initialized [`Bitmap`] header followed in the same
    /// allocation by its initialized `chunk_count` trailing [`BitChunk`]s, which
    /// must remain live for `'a`.
    #[inline]
    pub(crate) unsafe fn from_raw<'a>(ptr: *const Self) -> BitmapRef<'a> {
        unsafe {
            let chunk_count = (*ptr::addr_of!((*ptr).chunk_count)).load(Ordering::Relaxed);
            let chunkmap = &*ptr::addr_of!((*ptr).chunkmap);
            let chunks = core::slice::from_raw_parts(ptr.add(1).cast::<BitChunk>(), chunk_count);
            BitmapRef { chunkmap, chunks }
        }
    }
}

impl BinnedBitmap {
    /// Computes the total byte size and chunk count required for `bit_count` bits.
    #[inline]
    pub(crate) const fn layout(bit_count: usize) -> BitmapLayout {
        if bit_count == 0 {
            return BitmapLayout {
                bytes: 0,
                chunk_count: 0,
            };
        }
        let chunk_count = bit_count.div_ceil(BCHUNK_BITS);
        BitmapLayout {
            bytes: (chunk_count + ChunkBin::COUNT + 2) * BCHUNK_SIZE,
            chunk_count,
        }
    }

    /// Initializes a binned bitmap in place inside caller-provided zeroed storage.
    ///
    /// # Safety
    /// `ptr` must be aligned to `align_of::<Self>()` and point to at least
    /// `Self::layout(bit_count).bytes` bytes of zeroed writable storage.
    pub(crate) unsafe fn init_in_place(ptr: *mut Self, bit_count: usize) {
        let layout = Self::layout(bit_count);
        if layout.bytes == 0 {
            return;
        }
        alloc_debug_assert!(layout.chunk_count <= BITMAP_MAX_CHUNK_COUNT);
        unsafe {
            (*ptr::addr_of!((*ptr).chunk_count)).store(layout.chunk_count, Ordering::Release);
            (*ptr::addr_of!((*ptr).bit_count)).store(bit_count, Ordering::Release);
        }
    }

    /// Borrows an initialized [`BinnedBitmap`] allocation as a safe [`BinnedBitmapRef`].
    ///
    /// # Safety
    /// `ptr` must point to an initialized [`BinnedBitmap`] header followed in the
    /// same allocation by its initialized `chunk_count` trailing [`BitChunk`]s,
    /// which must remain live for `'a`.
    #[inline]
    pub(crate) unsafe fn from_raw<'a>(ptr: *const Self) -> BinnedBitmapRef<'a> {
        unsafe {
            let chunk_count = (*ptr::addr_of!((*ptr).chunk_count)).load(Ordering::Relaxed);
            let chunk_max_accessed = &*ptr::addr_of!((*ptr).chunk_max_accessed);
            let bit_count = &*ptr::addr_of!((*ptr).bit_count);
            let chunkmap = &*ptr::addr_of!((*ptr).chunkmap);
            let chunkmap_bins = &*ptr::addr_of!((*ptr).chunkmap_bins);
            let chunks = core::slice::from_raw_parts(ptr.add(1).cast::<BitChunk>(), chunk_count);
            BinnedBitmapRef {
                base: BitmapRef { chunkmap, chunks },
                chunk_max_accessed,
                bit_count,
                chunkmap_bins,
            }
        }
    }
}

#[cfg(test)]
#[repr(C, align(64))]
pub(crate) struct TestBitmap<const CHUNKS: usize = 4> {
    header: Bitmap,
    chunks: [BitChunk; CHUNKS],
}

#[cfg(test)]
impl<const CHUNKS: usize> TestBitmap<CHUNKS> {
    pub(crate) fn zeroed() -> Self {
        Self {
            header: Bitmap {
                chunk_count: AtomicUsize::new(0),
                _padding: [0; BCHUNK_FIELDS - 1],
                chunkmap: BitChunk::default(),
            },
            chunks: core::array::from_fn(|_| BitChunk::default()),
        }
    }

    pub(crate) fn init(&self, bit_count: usize) -> BitmapRef<'_> {
        let layout = Bitmap::layout(bit_count);
        assert!(layout.chunk_count <= CHUNKS);
        self.header
            .chunk_count
            .store(layout.chunk_count, Ordering::Release);
        self.as_ref()
    }

    pub(crate) fn as_ref(&self) -> BitmapRef<'_> {
        let chunk_count = self.header.chunk_count.load(Ordering::Relaxed);
        BitmapRef {
            chunkmap: &self.header.chunkmap,
            chunks: &self.chunks[..chunk_count],
        }
    }

    pub(crate) fn as_mut_ptr(&mut self) -> *mut Bitmap {
        // Cast from the outer `TestBitmap` so provenance covers both the header
        // and the trailing chunks.
        ptr::from_mut(self).cast::<Bitmap>()
    }

    pub(crate) fn chunkmap(&self) -> &BitChunk {
        &self.header.chunkmap
    }
}

#[cfg(test)]
#[repr(C, align(64))]
pub(crate) struct TestBinnedBitmap<const CHUNKS: usize = 4> {
    header: BinnedBitmap,
    chunks: [BitChunk; CHUNKS],
}

#[cfg(test)]
impl<const CHUNKS: usize> TestBinnedBitmap<CHUNKS> {
    pub(crate) fn zeroed() -> Self {
        Self {
            header: BinnedBitmap {
                chunk_count: AtomicUsize::new(0),
                chunk_max_accessed: AtomicUsize::new(0),
                bit_count: AtomicUsize::new(0),
                _padding: [0; BCHUNK_FIELDS - 3],
                chunkmap: BitChunk::default(),
                chunkmap_bins: core::array::from_fn(|_| BitChunk::default()),
            },
            chunks: core::array::from_fn(|_| BitChunk::default()),
        }
    }

    pub(crate) fn init(&self, bit_count: usize) -> BinnedBitmapRef<'_> {
        let layout = BinnedBitmap::layout(bit_count);
        assert!(layout.chunk_count <= CHUNKS);
        self.header
            .chunk_count
            .store(layout.chunk_count, Ordering::Release);
        self.header.bit_count.store(bit_count, Ordering::Release);
        self.as_ref()
    }

    pub(crate) fn as_ref(&self) -> BinnedBitmapRef<'_> {
        let chunk_count = self.header.chunk_count.load(Ordering::Relaxed);
        BinnedBitmapRef {
            base: BitmapRef {
                chunkmap: &self.header.chunkmap,
                chunks: &self.chunks[..chunk_count],
            },
            chunk_max_accessed: &self.header.chunk_max_accessed,
            bit_count: &self.header.bit_count,
            chunkmap_bins: &self.header.chunkmap_bins,
        }
    }

    pub(crate) fn as_mut_ptr(&mut self) -> *mut BinnedBitmap {
        ptr::from_mut(self).cast::<BinnedBitmap>()
    }

    pub(crate) fn chunkmap(&self) -> &BitChunk {
        &self.header.chunkmap
    }
}

// ============================================================================
// BitChunk operations (100% safe)
// ============================================================================

enum TryClear {
    /// Successfully cleared; inner bool is `maybe_all_clear`.
    Cleared(bool),
    /// Failed without mutating any bits.
    Contended,
    /// Cleared at least one word before failing on a later word, then restored
    /// the earlier word(s). Callers must re-mark the chunk non-empty in
    /// `chunkmap` so a concurrent scanner that saw the transiently empty chunk
    /// cannot strand it.
    RolledBack,
}

enum ChunkFindClear {
    Found { cidx: usize, rolled_back: bool },
    NotFound { rolled_back: bool },
}

impl BitChunk {
    #[inline]
    fn set_bit(&self, cidx: usize) -> bool {
        alloc_debug_assert!(cidx < BCHUNK_BITS);
        atomic_set_mask(
            &self.bfields[cidx / BFIELD_BITS],
            1usize << (cidx % BFIELD_BITS),
        )
    }

    #[inline]
    fn set_range_up_to_field(&self, cidx: usize, n: usize) -> bool {
        alloc_debug_assert!(cidx < BCHUNK_BITS);
        alloc_debug_assert!(n > 0 && n <= BFIELD_BITS);
        let field = cidx / BFIELD_BITS;
        let idx = cidx % BFIELD_BITS;
        if idx + n <= BFIELD_BITS {
            atomic_set_mask(&self.bfields[field], field_mask(n, idx))
        } else {
            let first = BFIELD_BITS - idx;
            alloc_debug_assert!(first < n);
            alloc_debug_assert!(field + 1 < BCHUNK_FIELDS);
            let newly_set1 = atomic_set_mask(&self.bfields[field], field_mask(first, idx));
            let newly_set2 = atomic_set_mask(&self.bfields[field + 1], field_mask(n - first, 0));
            newly_set1 && newly_set2
        }
    }

    #[inline(never)]
    fn set_range_multi(&self, cidx: usize, n: usize) -> bool {
        alloc_debug_assert!(n > 0 && cidx + n <= BCHUNK_BITS);
        let mut all_newly_set = true;
        for (field, mask) in FieldMasks::new(cidx, n) {
            all_newly_set &= atomic_set_mask(&self.bfields[field], mask);
        }
        all_newly_set
    }

    #[inline]
    fn set_range(&self, cidx: usize, n: usize) -> bool {
        alloc_debug_assert!(n > 0 && n <= BCHUNK_BITS);
        if n == 1 {
            self.set_bit(cidx)
        } else if n <= BFIELD_BITS {
            self.set_range_up_to_field(cidx, n)
        } else {
            self.set_range_multi(cidx, n)
        }
    }

    #[inline]
    fn clear_bit(&self, cidx: usize) -> ClearOutcome {
        alloc_debug_assert!(cidx < BCHUNK_BITS);
        atomic_clear_mask(
            &self.bfields[cidx / BFIELD_BITS],
            1usize << (cidx % BFIELD_BITS),
        )
    }

    #[inline(never)]
    fn clear_range_multi(&self, cidx: usize, n: usize) -> ClearOutcome {
        alloc_debug_assert!(n > 0 && cidx + n <= BCHUNK_BITS);
        let mut all_were_set = true;
        let mut maybe_all_clear = true;
        for (field, mask) in FieldMasks::new(cidx, n) {
            let out = atomic_clear_mask(&self.bfields[field], mask);
            all_were_set &= out.all_were_set;
            maybe_all_clear &= out.maybe_all_clear;
        }
        ClearOutcome {
            all_were_set,
            maybe_all_clear,
        }
    }

    #[inline]
    fn clear_range(&self, cidx: usize, n: usize) -> ClearOutcome {
        alloc_debug_assert!(n > 0 && n <= BCHUNK_BITS);
        if n == 1 {
            self.clear_bit(cidx)
        } else {
            self.clear_range_multi(cidx, n)
        }
    }

    #[inline]
    fn popcount_range(&self, cidx: usize, n: usize) -> usize {
        alloc_debug_assert!(n > 0 && cidx + n <= BCHUNK_BITS);
        let field = cidx / BFIELD_BITS;
        let idx = cidx % BFIELD_BITS;
        if n == 1 {
            usize::from(atomic_is_set(&self.bfields[field], idx))
        } else if idx + n <= BFIELD_BITS {
            atomic_popcount_mask(&self.bfields[field], field_mask(n, idx))
        } else {
            FieldMasks::new(cidx, n)
                .map(|(f, mask)| atomic_popcount_mask(&self.bfields[f], mask))
                .sum()
        }
    }

    #[inline]
    fn all_in_state(&self, cidx: usize, n: usize, expected_set: bool) -> bool {
        alloc_debug_assert!(n > 0 && cidx + n <= BCHUNK_BITS);
        let field = cidx / BFIELD_BITS;
        let idx = cidx % BFIELD_BITS;
        if n == 1 {
            atomic_is_set(&self.bfields[field], idx) == expected_set
        } else if idx + n <= BFIELD_BITS {
            atomic_matches_mask(&self.bfields[field], field_mask(n, idx), expected_set)
        } else {
            FieldMasks::new(cidx, n)
                .all(|(f, mask)| atomic_matches_mask(&self.bfields[f], mask, expected_set))
        }
    }

    #[inline]
    fn try_clear_up_to_field(&self, cidx: usize, n: usize) -> TryClear {
        alloc_debug_assert!(cidx < BCHUNK_BITS);
        alloc_debug_assert!(n > 0 && n <= BFIELD_BITS);
        let field = cidx / BFIELD_BITS;
        let idx = cidx % BFIELD_BITS;
        if idx + n <= BFIELD_BITS {
            match atomic_try_clear_mask(&self.bfields[field], field_mask(n, idx)) {
                Some(field_clear) => TryClear::Cleared(field_clear),
                None => TryClear::Contended,
            }
        } else {
            let first = BFIELD_BITS - idx;
            alloc_debug_assert!(first < n);
            alloc_debug_assert!(field + 1 < BCHUNK_FIELDS);
            let mask1 = field_mask(first, idx);
            let Some(field1_clear) = atomic_try_clear_mask(&self.bfields[field], mask1) else {
                return TryClear::Contended;
            };
            let Some(field2_clear) =
                atomic_try_clear_mask(&self.bfields[field + 1], field_mask(n - first, 0))
            else {
                let _ = atomic_set_mask(&self.bfields[field], mask1);
                return TryClear::RolledBack;
            };
            TryClear::Cleared(field1_clear && field2_clear)
        }
    }

    #[inline(never)]
    fn try_clear_multi(&self, cidx: usize, n: usize) -> TryClear {
        alloc_debug_assert!(n > 0 && cidx + n <= BCHUNK_BITS);
        let mut maybe_all_clear = true;
        for (cleared_fields, (field, mask)) in FieldMasks::new(cidx, n).enumerate() {
            let res = if mask == !0usize {
                atomic_try_clear_all(&self.bfields[field])
            } else {
                atomic_try_clear_mask(&self.bfields[field], mask)
            };
            match res {
                Some(field_clear) => maybe_all_clear &= field_clear,
                None => {
                    for (restore_field, restore_mask) in
                        FieldMasks::new(cidx, n).take(cleared_fields)
                    {
                        if restore_mask == !0usize {
                            atomic_set_all(&self.bfields[restore_field]);
                        } else {
                            let _ = atomic_set_mask(&self.bfields[restore_field], restore_mask);
                        }
                    }
                    return if cleared_fields > 0 {
                        TryClear::RolledBack
                    } else {
                        TryClear::Contended
                    };
                }
            }
        }
        TryClear::Cleared(maybe_all_clear)
    }

    #[inline]
    fn try_clear_range(&self, cidx: usize, n: usize) -> TryClear {
        alloc_debug_assert!(n > 0);
        if n <= BFIELD_BITS {
            self.try_clear_up_to_field(cidx, n)
        } else {
            self.try_clear_multi(cidx, n)
        }
    }

    #[inline]
    fn try_find_and_clear_one(&self) -> Option<usize> {
        for (i, field) in self.bfields.iter().enumerate() {
            let word = field.load(Ordering::Acquire);
            if let Some(idx) = least_bit(word)
                && atomic_try_clear_mask_of(field, 1usize << idx, word).is_some()
            {
                let cidx = (i * BFIELD_BITS) + idx;
                alloc_debug_assert!(cidx < BCHUNK_BITS);
                return Some(cidx);
            }
        }
        None
    }

    #[inline(never)]
    fn try_find_and_clear_8(&self) -> Option<usize> {
        for (i, field) in self.bfields.iter().enumerate() {
            let word = field.load(Ordering::Relaxed);
            let has_set8 = (((!word).wrapping_sub(BFIELD_LO_BIT8)) & (word & BFIELD_HI_BIT8)) >> 7;
            if let Some(idx) = least_bit(has_set8) {
                alloc_debug_assert!(idx <= BFIELD_BITS - 8);
                alloc_debug_assert!(idx.is_multiple_of(8));
                if atomic_try_clear_mask_of(field, 0xFFusize << idx, word).is_some() {
                    let cidx = (i * BFIELD_BITS) + idx;
                    alloc_debug_assert!(cidx + 8 <= BCHUNK_BITS);
                    return Some(cidx);
                }
            }
        }
        None
    }

    #[inline(never)]
    fn try_find_and_clear_up_to_field(&self, n: usize) -> ChunkFindClear {
        if n == 0 || n > BFIELD_BITS {
            return ChunkFindClear::NotFound { rolled_back: false };
        }
        let mut rolled_back = false;
        let mask = field_mask(n, 0);
        for i in 0..BCHUNK_FIELDS {
            let mut word0 = self.bfields[i].load(Ordering::Relaxed);
            let mut word = word0;
            while let Some(idx) = least_bit(word) {
                if idx + n > BFIELD_BITS {
                    break;
                }
                let bmask = mask << idx;
                alloc_debug_assert!(bmask >> idx == mask);
                if (word & bmask) == bmask {
                    if atomic_try_clear_mask_of(&self.bfields[i], bmask, word0).is_some() {
                        let cidx = (i * BFIELD_BITS) + idx;
                        alloc_debug_assert!(cidx + n <= BCHUNK_BITS);
                        return ChunkFindClear::Found { cidx, rolled_back };
                    }
                    word0 = self.bfields[i].load(Ordering::Acquire);
                    word = word0;
                } else {
                    word &= word.wrapping_add(1usize << idx);
                }
            }

            if word != 0 && i + 1 < BCHUNK_FIELDS {
                let post = (!word).leading_zeros() as usize;
                if post > 0 {
                    let pre =
                        (!self.bfields[i + 1].load(Ordering::Relaxed)).trailing_zeros() as usize;
                    if post + pre >= n {
                        let cidx = (i * BFIELD_BITS) + (BFIELD_BITS - post);
                        match self.try_clear_up_to_field(cidx, n) {
                            TryClear::Cleared(_) => {
                                alloc_debug_assert!(cidx + n <= BCHUNK_BITS);
                                return ChunkFindClear::Found { cidx, rolled_back };
                            }
                            TryClear::RolledBack => rolled_back = true,
                            TryClear::Contended => {}
                        }
                    }
                }
            }
        }
        ChunkFindClear::NotFound { rolled_back }
    }

    #[inline(never)]
    fn try_find_and_clear_in_chunk(&self, n: usize) -> ChunkFindClear {
        if n == 0 || n > BCHUNK_BITS {
            return ChunkFindClear::NotFound { rolled_back: false };
        }
        let mut rolled_back = false;
        let skip_count = (n - 1) / BFIELD_BITS;
        let limit = BCHUNK_FIELDS - skip_count;
        let mut i = 0usize;
        while i < limit {
            let mut m = n;
            let b = self.bfields[i].load(Ordering::Relaxed);
            let mut ones = (!b).leading_zeros() as usize;
            let cidx = (i * BFIELD_BITS) + (BFIELD_BITS - ones);
            if ones >= m {
                m = 0;
            } else if ones > 0 {
                m -= ones;
                let mut j = 1usize;
                while i + j < BCHUNK_FIELDS {
                    let next = self.bfields[i + j].load(Ordering::Relaxed);
                    ones = (!next).trailing_zeros() as usize;
                    if ones >= m {
                        m = 0;
                        break;
                    } else if ones == BFIELD_BITS {
                        j += 1;
                        m -= BFIELD_BITS;
                    } else {
                        i = i + j - 1;
                        break;
                    }
                }
            }
            if m == 0 {
                match self.try_clear_range(cidx, n) {
                    TryClear::Cleared(_) => {
                        alloc_debug_assert!(cidx + n <= BCHUNK_BITS);
                        return ChunkFindClear::Found { cidx, rolled_back };
                    }
                    TryClear::RolledBack => rolled_back = true,
                    TryClear::Contended => {}
                }
            }
            i += 1;
        }
        ChunkFindClear::NotFound { rolled_back }
    }

    #[inline]
    fn clear_once_set(&self, cidx: usize) {
        alloc_debug_assert!(cidx < BCHUNK_BITS);
        atomic_clear_once_set(&self.bfields[cidx / BFIELD_BITS], cidx % BFIELD_BITS);
    }

    #[inline]
    fn all_clear_relaxed(&self) -> bool {
        self.bfields.iter().all(|f| f.load(Ordering::Relaxed) == 0)
    }

    #[inline]
    fn all_set_relaxed(&self) -> bool {
        self.bfields
            .iter()
            .all(|f| f.load(Ordering::Relaxed) == !0usize)
    }

    #[cfg(test)]
    #[inline]
    fn popcount(&self) -> usize {
        self.bfields
            .iter()
            .map(|f| f.load(Ordering::Relaxed).count_ones() as usize)
            .sum()
    }
}

// ============================================================================
// BitmapRef operations (100% safe)
// ============================================================================

impl BitmapRef<'_> {
    #[inline]
    pub(crate) const fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    #[inline]
    pub(crate) const fn max_bits(&self) -> usize {
        self.chunks.len() * BCHUNK_BITS
    }

    #[inline]
    /// An `idx..idx + n` past `max_bits` is a caller bug: debug builds assert,
    /// and release builds clamp it, or return `None` when nothing is in range,
    /// which makes the range operation report `false`.
    fn clamp_range(&self, idx: usize, n: usize) -> Option<usize> {
        alloc_debug_assert!(n > 0);
        let max_bits = self.max_bits();
        alloc_debug_assert!(idx + n <= max_bits);
        if idx >= max_bits {
            None
        } else {
            Some(n.min(max_bits - idx))
        }
    }

    /// Non-concurrent bulk set used right after initialization.
    pub(crate) fn init_set_range(&self, idx: usize, mut n: usize) {
        alloc_debug_assert!(n > 0 && idx + n <= self.max_bits());
        let mut chunk_idx = idx / BCHUNK_BITS;
        let cidx = idx % BCHUNK_BITS;
        let ccount = (cidx + n).div_ceil(BCHUNK_BITS);
        self.chunkmap.set_range(chunk_idx, ccount);

        let first_len = (BCHUNK_BITS - cidx).min(n);
        self.chunks[chunk_idx].set_range(cidx, first_len);
        chunk_idx += 1;
        n -= first_len;

        let mid_chunks = n / BCHUNK_BITS;
        if mid_chunks > 0 {
            for chunk in &self.chunks[chunk_idx..chunk_idx + mid_chunks] {
                for field in &chunk.bfields {
                    field.store(!0usize, Ordering::Relaxed);
                }
            }
            chunk_idx += mid_chunks;
            n -= mid_chunks * BCHUNK_BITS;
        }

        if n > 0 {
            alloc_debug_assert!(n < BCHUNK_BITS);
            self.chunks[chunk_idx].set_range(0, n);
        }
    }

    /// Sets a single bit; returns `true` if it transitioned from 0 to 1.
    #[inline]
    pub(crate) fn set_bit(&self, idx: usize) -> bool {
        self.set_range(idx, 1)
    }

    /// Sets `n` bits starting at `idx`; returns `true` iff every bit was clear.
    pub(crate) fn set_range(&self, idx: usize, n: usize) -> bool {
        let Some(n) = self.clamp_range(idx, n) else {
            return false;
        };
        let mut all_newly_set = true;
        for (chunk_idx, cidx, len) in ChunkSlices::new(idx, n) {
            all_newly_set &= self.chunks[chunk_idx].set_range(cidx, len);
            self.mark_chunk_nonempty(chunk_idx);
        }
        all_newly_set
    }

    /// Clears a single bit; returns `true` if it transitioned from 1 to 0.
    #[inline]
    pub(crate) fn clear_bit(&self, idx: usize) -> bool {
        self.clear_range(idx, 1)
    }

    /// Clears `n` bits starting at `idx`; returns `true` iff every bit was set.
    pub(crate) fn clear_range(&self, idx: usize, n: usize) -> bool {
        let Some(n) = self.clamp_range(idx, n) else {
            return false;
        };
        let mut all_were_set = true;
        for (chunk_idx, cidx, len) in ChunkSlices::new(idx, n) {
            let out = self.chunks[chunk_idx].clear_range(cidx, len);
            all_were_set &= out.all_were_set;
            if out.maybe_all_clear {
                self.try_mark_chunk_empty(chunk_idx);
            }
        }
        all_were_set
    }

    /// Spins until bit `idx` becomes set by another thread, then clears it.
    pub(crate) fn clear_once_set(&self, idx: usize) {
        alloc_debug_assert!(idx < self.max_bits());
        self.chunks[idx / BCHUNK_BITS].clear_once_set(idx % BCHUNK_BITS);
    }

    /// Counts set bits in `idx..idx + n`.
    pub(crate) fn popcount_range(&self, idx: usize, n: usize) -> usize {
        let Some(n) = self.clamp_range(idx, n) else {
            return 0;
        };
        ChunkSlices::new(idx, n)
            .map(|(chunk_idx, cidx, len)| self.chunks[chunk_idx].popcount_range(cidx, len))
            .sum()
    }

    /// Counts the bits set both here and in `other`.
    pub(crate) fn popcount_shared(&self, other: &BinnedBitmapRef<'_>) -> usize {
        let mut total = 0;
        let _ = self.for_each_nonempty_chunk(|chunk_idx, chunk| {
            if let Some(other) = other.base.chunks.get(chunk_idx) {
                for (a, b) in chunk.bfields.iter().zip(&other.bfields) {
                    let both = a.load(Ordering::Relaxed) & b.load(Ordering::Relaxed);
                    total += both.count_ones() as usize;
                }
            }
            ControlFlow::Continue(())
        });
        total
    }

    fn all_in_state(&self, idx: usize, n: usize, expected_set: bool) -> bool {
        let Some(n) = self.clamp_range(idx, n) else {
            return false;
        };
        ChunkSlices::new(idx, n).all(|(chunk_idx, cidx, len)| {
            self.chunks[chunk_idx].all_in_state(cidx, len, expected_set)
        })
    }

    #[inline]
    pub(crate) fn is_set(&self, idx: usize) -> bool {
        self.all_set(idx, 1)
    }

    #[inline]
    pub(crate) fn all_set(&self, idx: usize, n: usize) -> bool {
        self.all_in_state(idx, n, true)
    }

    #[inline]
    pub(crate) fn all_clear(&self, idx: usize, n: usize) -> bool {
        self.all_in_state(idx, n, false)
    }

    #[inline]
    pub(crate) fn is_all_clear(&self) -> bool {
        self.chunks
            .iter()
            .all(|chunk| chunk.all_in_state(0, BCHUNK_BITS, false))
    }

    #[cfg(test)]
    pub(crate) fn popcount(&self) -> usize {
        let mut total = 0usize;
        let chunkmap_words = self.chunk_count().div_ceil(BFIELD_BITS);
        for i in 0..chunkmap_words {
            let cmap_entry = self.chunkmap.bfields[i].load(Ordering::Relaxed);
            for cmap_idx in SetBits::new(cmap_entry) {
                let chunk_idx = (i * BFIELD_BITS) + cmap_idx;
                total += self.chunks[chunk_idx].popcount();
            }
        }
        total
    }

    /// Finds a set bit, atomically clears it, and offers it to `claim`.
    pub(crate) fn try_find_and_claim(
        &self,
        tseq: usize,
        mut claim: impl FnMut(usize) -> ClaimDecision,
    ) -> Option<usize> {
        let chunkmap_words = self.chunk_count().div_ceil(BFIELD_BITS);
        for i in 0..chunkmap_words {
            let cmap_entry = self.chunkmap.bfields[i].load(Ordering::Relaxed);
            let Some(hi) = highest_bit(cmap_entry) else {
                continue;
            };
            for eidx in CycleBits::new(cmap_entry, tseq % 8, hi + 1) {
                let chunk_idx = (i * BFIELD_BITS) + eidx;
                alloc_debug_assert!(chunk_idx < self.chunk_count());
                let _irq_guard = crate::pal::IrqGuard::enter();
                if let Some(cidx) = self.chunks[chunk_idx].try_find_and_clear_one() {
                    let bit_idx = (chunk_idx * BCHUNK_BITS) + cidx;
                    alloc_debug_assert!(bit_idx < self.max_bits());
                    match claim(bit_idx) {
                        ClaimDecision::Claimed => return Some(bit_idx),
                        ClaimDecision::DeclineAndRestore => {
                            // Restore both the chunk bit and its chunkmap summary bit so a
                            // concurrent empty-chunk clear cannot hide this bit from scans.
                            let was_clear = self.set_bit(bit_idx);
                            alloc_debug_assert!(was_clear);
                        }
                    }
                } else {
                    self.try_mark_chunk_empty(chunk_idx);
                }
            }
        }
        None
    }

    /// Calls `f(run_start, run_len)` for each maximal contiguous run of bits in
    /// `idx..idx + n` whose state equals `target_set`.
    pub(crate) fn for_each_run(
        &self,
        idx: usize,
        n: usize,
        target_set: bool,
        mut f: impl FnMut(usize, usize) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        if n == 0 {
            return ControlFlow::Continue(());
        }
        let end = idx + n;
        alloc_debug_assert!(end <= self.max_bits());
        let mut cur = idx;
        let mut run_start: Option<usize> = None;
        while cur < end {
            let chunk_idx = cur / BCHUNK_BITS;
            let cidx = cur % BCHUNK_BITS;
            let field_idx = cidx / BFIELD_BITS;
            let bit_offset = cidx % BFIELD_BITS;
            let bits_in_word = (BFIELD_BITS - bit_offset).min(end - cur);
            let raw = self.chunks[chunk_idx].bfields[field_idx].load(Ordering::Relaxed);
            let matching = if target_set { raw } else { !raw };
            let mut rem = matching >> bit_offset;
            let mut pos = 0usize;
            while pos < bits_in_word {
                let left = bits_in_word - pos;
                if let Some(start) = run_start {
                    let ones = (!rem).trailing_zeros() as usize;
                    let step = ones.min(left);
                    pos += step;
                    if step < left {
                        f(start, cur + pos - start)?;
                        run_start = None;
                        rem >>= step;
                    }
                } else {
                    let zeros = rem.trailing_zeros() as usize;
                    let step = zeros.min(left);
                    pos += step;
                    if step < left {
                        run_start = Some(cur + pos);
                        rem >>= step;
                    }
                }
            }
            cur += bits_in_word;
        }
        if let Some(start) = run_start {
            f(start, end - start)?;
        }
        ControlFlow::Continue(())
    }

    #[inline]
    fn for_each_nonempty_chunk(
        &self,
        mut f: impl FnMut(usize, &BitChunk) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let chunkmap_words = self.chunk_count().div_ceil(BFIELD_BITS);
        for i in 0..chunkmap_words {
            let cmap_entry = self.chunkmap.bfields[i].load(Ordering::Relaxed);
            for cmap_idx in SetBits::new(cmap_entry) {
                let chunk_idx = (i * BFIELD_BITS) + cmap_idx;
                f(chunk_idx, &self.chunks[chunk_idx])?;
            }
        }
        ControlFlow::Continue(())
    }

    /// Visits every currently set bit index in ascending order.
    pub(crate) fn for_each_set(
        &self,
        mut visit: impl FnMut(usize) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        self.for_each_nonempty_chunk(|chunk_idx, chunk| {
            for (j, field) in chunk.bfields.iter().enumerate() {
                let base_idx = (chunk_idx * BCHUNK_BITS) + (j * BFIELD_BITS);
                for bidx in SetBits::new(field.load(Ordering::Relaxed)) {
                    visit(base_idx + bidx)?;
                }
            }
            ControlFlow::Continue(())
        })
    }

    /// Atomically drains each non-empty word across non-empty chunks, passing
    /// `(base_idx, word)` to `f`. `f` returns `Continue(restore)` or
    /// `Break(restore)` with the mask of bits to restore into the word; any
    /// restored bits re-mark the chunk non-empty, while clean chunks invoke
    /// `try_mark_chunk_empty`.
    #[inline]
    fn drain_words(
        &self,
        mut f: impl FnMut(usize, usize) -> ControlFlow<usize, usize>,
    ) -> ControlFlow<()> {
        self.for_each_nonempty_chunk(|chunk_idx, chunk| {
            let mut any_restored = false;
            for (j, field) in chunk.bfields.iter().enumerate() {
                if field.load(Ordering::Relaxed) == 0 {
                    continue;
                }
                let word = field.swap(0, Ordering::AcqRel);
                if word == 0 {
                    continue;
                }
                let base_idx = (chunk_idx * BCHUNK_BITS) + (j * BFIELD_BITS);
                match f(base_idx, word) {
                    ControlFlow::Continue(restore) => {
                        if restore != 0 {
                            any_restored = true;
                            field.fetch_or(restore, Ordering::AcqRel);
                        }
                    }
                    ControlFlow::Break(restore) => {
                        if restore != 0 {
                            field.fetch_or(restore, Ordering::AcqRel);
                        }
                        if restore != 0 || any_restored {
                            self.mark_chunk_nonempty(chunk_idx);
                        }
                        return ControlFlow::Break(());
                    }
                }
            }
            if any_restored {
                self.mark_chunk_nonempty(chunk_idx);
            } else {
                self.try_mark_chunk_empty(chunk_idx);
            }
            ControlFlow::Continue(())
        })
    }

    /// Atomically drains each word and visits maximal contiguous runs of set
    /// bits within each word. Restores unvisited bits if `visit` breaks early.
    pub(crate) fn drain_set_ranges(
        &self,
        mut visit: impl FnMut(usize, usize) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        self.drain_words(|base_idx, mut b| {
            let mut rngcount = 0usize;
            let bpopcount = b.count_ones() as usize;
            while let Some(bidx) = least_bit(b) {
                let rng = (!(b >> bidx)).trailing_zeros() as usize;
                rngcount += rng;
                let idx = base_idx + bidx;
                alloc_debug_assert!((1..=BFIELD_BITS).contains(&rng));
                alloc_debug_assert!((idx % BFIELD_BITS) + rng <= BFIELD_BITS);
                alloc_debug_assert!(idx / BCHUNK_BITS < self.chunk_count());
                b &= !field_mask(rng, bidx);
                if visit(idx, rng).is_break() {
                    return ControlFlow::Break(b);
                }
            }
            alloc_debug_assert!(rngcount == bpopcount);
            ControlFlow::Continue(0)
        })
    }

    /// Atomically drains aligned power-of-two runs of at least `min_slices`
    /// contiguous set bits (`min_slices >= 2`).
    ///
    /// `min_slices` is normalized to a power of two in `2..=BFIELD_BITS` so the
    /// stride always divides [`BFIELD_BITS`] evenly and never strands trailing
    /// bits of a word. Call [`Self::drain_set_ranges`] when `min_slices <= 1`.
    pub(crate) fn drain_aligned_ranges(
        &self,
        min_slices: usize,
        mut visit: impl FnMut(usize, usize) -> ControlFlow<(), DrainAction>,
    ) -> ControlFlow<()> {
        alloc_debug_assert!(min_slices >= 2);
        let stride = min_slices.clamp(2, BFIELD_BITS).next_power_of_two();
        let align_mask = !(stride - 1);
        alloc_debug_assert!(BFIELD_BITS.is_multiple_of(stride));
        let base_mask = field_mask(stride, 0);
        self.drain_words(|base_idx, mut rem| {
            let mut skipped = 0usize;
            while rem != 0 {
                let shift = (rem.trailing_zeros() as usize) & align_mask;
                let rngmask = base_mask << shift;
                let bits = rem & rngmask;
                rem &= !rngmask;
                if bits == rngmask {
                    match visit(base_idx + shift, stride) {
                        ControlFlow::Continue(DrainAction::Consumed) => {}
                        ControlFlow::Continue(DrainAction::Retain) => {
                            skipped |= rngmask;
                        }
                        ControlFlow::Break(()) => {
                            alloc_debug_assert!((rem & skipped) == 0);
                            return ControlFlow::Break(rem | skipped);
                        }
                    }
                } else {
                    skipped |= bits;
                }
            }
            ControlFlow::Continue(skipped)
        })
    }
}

// ============================================================================
// BinnedBitmapRef operations (100% safe)
// ============================================================================

impl BinnedBitmapRef<'_> {
    #[inline]
    pub(crate) const fn chunk_count(&self) -> usize {
        self.base.chunk_count()
    }

    #[inline]
    pub(crate) const fn max_bits(&self) -> usize {
        self.base.max_bits()
    }

    /// Non-concurrent bulk set used right after initialization.
    #[inline]
    pub(crate) fn init_set_range(&self, idx: usize, n: usize) {
        self.base.init_set_range(idx, n);
    }

    /// Sets `n` bits starting at `idx`; returns `true` iff every bit was previously clear.
    pub(crate) fn set_range(&self, idx: usize, n: usize) -> bool {
        let Some(n) = self.base.clamp_range(idx, n) else {
            return false;
        };
        let mut all_newly_set = true;
        for (chunk_idx, cidx, len) in ChunkSlices::new(idx, n) {
            all_newly_set &= self.base.chunks[chunk_idx].set_range(cidx, len);
            self.mark_chunk_nonempty(chunk_idx, true);
        }
        all_newly_set
    }

    /// Atomically clears `idx..idx + n` within a single chunk if all bits are set.
    pub(crate) fn try_clear_in_chunk(&self, idx: usize, n: usize) -> bool {
        alloc_debug_assert!(n > 0 && n <= BCHUNK_BITS);
        alloc_debug_assert!(idx + n <= self.max_bits());
        let chunk_idx = idx / BCHUNK_BITS;
        let cidx = idx % BCHUNK_BITS;
        alloc_debug_assert!(cidx + n <= BCHUNK_BITS);
        alloc_debug_assert!(chunk_idx < self.chunk_count());
        if cidx + n > BCHUNK_BITS {
            return false;
        }
        match self.base.chunks[chunk_idx].try_clear_range(cidx, n) {
            TryClear::Cleared(maybe_all_clear) => {
                if maybe_all_clear {
                    self.try_mark_chunk_empty(chunk_idx);
                }
                true
            }
            TryClear::RolledBack => {
                // Re-mark the chunk non-empty in case a concurrent scanner saw
                // the transiently cleared bits and cleared `chunkmap`.
                self.mark_chunk_nonempty(chunk_idx, false);
                false
            }
            TryClear::Contended => false,
        }
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn all_set(&self, idx: usize, n: usize) -> bool {
        self.base.all_set(idx, n)
    }

    #[inline]
    pub(crate) fn all_clear(&self, idx: usize, n: usize) -> bool {
        self.base.all_clear(idx, n)
    }

    #[inline]
    fn try_find_and_clear_in_chunks(
        &self,
        tseq: usize,
        n: usize,
        on_find: impl Fn(&BitChunk, usize) -> ChunkFindClear,
    ) -> Option<usize> {
        let chunk_count = self.chunk_count();
        if chunk_count == 0 {
            return None;
        }
        let cmap_max_count = chunk_count.div_ceil(BFIELD_BITS);
        let chunk_acc = self.chunk_max_accessed.load(Ordering::Relaxed);
        let cmap_acc = chunk_acc / BFIELD_BITS;
        let cmap_acc_bits = 1 + (chunk_acc % BFIELD_BITS);
        let cmap_mask = field_mask(cmap_max_count, 0);
        let cmap_cycle = cmap_acc + 1;
        let target_bin = ChunkBin::for_slice_count(n);
        let mut higher_cmap_mask = 0usize;

        let try_claim_in_bin = |cmap_idx: usize,
                                cmap_entry_cycle: usize,
                                ibin: Option<ChunkBin>,
                                cmap_bin: usize|
         -> Option<usize> {
            for eidx in CycleBits::new(cmap_bin, tseq, cmap_entry_cycle) {
                let chunk_idx = (cmap_idx * BFIELD_BITS) + eidx;
                if chunk_idx >= chunk_count {
                    continue;
                }
                match on_find(&self.base.chunks[chunk_idx], n) {
                    ChunkFindClear::Found { cidx, rolled_back } => {
                        if rolled_back {
                            self.mark_chunk_nonempty(chunk_idx, false);
                        }
                        if cidx == 0 && ibin.is_none() {
                            let valid_bits = self.bit_count.load(Ordering::Relaxed);
                            if valid_bits == 0 || (chunk_idx + 1) * BCHUNK_BITS <= valid_bits {
                                self.set_chunk_bin(chunk_idx, Some(target_bin));
                            }
                        }
                        let bit_idx = (chunk_idx * BCHUNK_BITS) + cidx;
                        alloc_debug_assert!(bit_idx + n <= self.max_bits());
                        return Some(bit_idx);
                    }
                    ChunkFindClear::NotFound { rolled_back } => {
                        if rolled_back {
                            self.mark_chunk_nonempty(chunk_idx, false);
                        } else {
                            self.try_mark_chunk_empty(chunk_idx);
                        }
                    }
                }
            }
            None
        };

        for cmap_idx in CycleBits::new(cmap_mask, tseq, cmap_cycle) {
            let cmap_entry = self.base.chunkmap.bfields[cmap_idx].load(Ordering::Relaxed);
            if cmap_entry == 0 {
                continue;
            }
            let cmap_entry_cycle = if cmap_idx != cmap_acc {
                BFIELD_BITS
            } else {
                cmap_acc_bits
            };
            let mut bin_masks = [0usize; ChunkBin::COUNT];
            let mut unassigned = cmap_entry;
            for ibin in ChunkBin::ALL {
                let raw_bin =
                    self.chunkmap_bins[ibin.index()].bfields[cmap_idx].load(Ordering::Relaxed);
                let masked = raw_bin & cmap_entry;
                bin_masks[ibin.index()] = masked;
                if ibin > target_bin && masked != 0 {
                    higher_cmap_mask |= 1usize << cmap_idx;
                }
                unassigned &= !raw_bin;
            }
            for &ibin in &ChunkBin::ALL[..=target_bin.index()] {
                if let Some(idx) = try_claim_in_bin(
                    cmap_idx,
                    cmap_entry_cycle,
                    Some(ibin),
                    bin_masks[ibin.index()],
                ) {
                    return Some(idx);
                }
            }
            if let Some(idx) = try_claim_in_bin(cmap_idx, cmap_entry_cycle, None, unassigned) {
                return Some(idx);
            }
        }

        if higher_cmap_mask != 0 {
            // Fallback pass: if neither `<= target_bin` nor unassigned chunks had room
            // (e.g. in a fixed-region, RAM-capped, or exclusive arena whose chunks were
            // previously tagged with a larger size-class bin), scan only `cmap_idx` words
            // that observed `ibin > target_bin` chunks.
            for cmap_idx in CycleBits::new(higher_cmap_mask, tseq, cmap_cycle) {
                let cmap_entry = self.base.chunkmap.bfields[cmap_idx].load(Ordering::Relaxed);
                if cmap_entry == 0 {
                    continue;
                }
                let cmap_entry_cycle = if cmap_idx != cmap_acc {
                    BFIELD_BITS
                } else {
                    cmap_acc_bits
                };
                for &ibin in &ChunkBin::ALL[target_bin.index() + 1..] {
                    let cmap_bin = self.chunkmap_bins[ibin.index()].bfields[cmap_idx]
                        .load(Ordering::Relaxed)
                        & cmap_entry;
                    if let Some(idx) =
                        try_claim_in_bin(cmap_idx, cmap_entry_cycle, Some(ibin), cmap_bin)
                    {
                        return Some(idx);
                    }
                }
            }
        }
        None
    }

    #[inline]
    fn try_clear_multi_chunk(&self, chunk_idx: usize, n: usize) -> bool {
        alloc_debug_assert!((chunk_idx * BCHUNK_BITS) + n <= self.max_bits());
        let mut remaining = n;
        let mut cleared = 0usize;
        while remaining > 0 {
            let step = remaining.min(BCHUNK_BITS);
            match self.base.chunks[chunk_idx + cleared].try_clear_range(0, step) {
                TryClear::Cleared(_) => {}
                res => {
                    if matches!(res, TryClear::RolledBack) {
                        self.mark_chunk_nonempty(chunk_idx + cleared, false);
                    }
                    for restore in (0..cleared).rev() {
                        self.base.chunks[chunk_idx + restore].set_range(0, BCHUNK_BITS);
                        // Re-publish chunkmap bit in case a concurrent scanner
                        // marked the transiently empty chunk empty in `chunkmap`.
                        self.mark_chunk_nonempty(chunk_idx + restore, true);
                    }
                    return false;
                }
            }
            remaining -= step;
            cleared += 1;
        }
        true
    }

    #[inline(never)]
    fn try_find_and_clear_multi_chunk(&self, n: usize) -> Option<usize> {
        alloc_debug_assert!(n > 0);
        let chunk_max = self.chunk_count();
        let chunk_req = n.div_ceil(BCHUNK_BITS);
        if chunk_max < chunk_req {
            return None;
        }
        let mut chunk_idx = 0usize;
        while chunk_idx <= chunk_max - chunk_req {
            let mut count = 0usize;
            while chunk_idx + count < chunk_max && count < chunk_req {
                if !self.base.chunks[chunk_idx + count].all_set_relaxed() {
                    break;
                }
                count += 1;
            }
            if count == chunk_req && self.try_clear_multi_chunk(chunk_idx, n) {
                for i in 0..count {
                    self.set_chunk_bin(chunk_idx + i, Some(ChunkBin::Huge));
                }
                let bit_idx = chunk_idx * BCHUNK_BITS;
                alloc_debug_assert!(bit_idx + n <= self.max_bits());
                return Some(bit_idx);
            }
            chunk_idx += if count == chunk_req { 1 } else { count + 1 };
        }
        None
    }

    /// Finds `n` contiguous set bits, atomically clears them, and returns the
    /// starting bit index.
    #[inline]
    pub(crate) fn try_find_and_clear(&self, tseq: usize, n: usize) -> Option<usize> {
        let found = match n {
            0 => None,
            1 => self.try_find_and_clear_in_chunks(tseq, 1, |c, _| {
                c.try_find_and_clear_one().map_or(
                    ChunkFindClear::NotFound { rolled_back: false },
                    |cidx| ChunkFindClear::Found {
                        cidx,
                        rolled_back: false,
                    },
                )
            }),
            8 => self.try_find_and_clear_in_chunks(tseq, 8, |c, _| {
                c.try_find_and_clear_8().map_or(
                    ChunkFindClear::NotFound { rolled_back: false },
                    |cidx| ChunkFindClear::Found {
                        cidx,
                        rolled_back: false,
                    },
                )
            }),
            n if n <= BFIELD_BITS => {
                self.try_find_and_clear_in_chunks(tseq, n, BitChunk::try_find_and_clear_up_to_field)
            }
            n if n <= BCHUNK_BITS => {
                self.try_find_and_clear_in_chunks(tseq, n, BitChunk::try_find_and_clear_in_chunk)
            }
            n => self.try_find_and_clear_multi_chunk(n),
        };
        #[cfg(feature = "bench-diagnostics")]
        crate::allocator::bench_diagnostics::bitmap_find_clear(found.is_some());
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitmap_set_clear_tracks_existing_bits() {
        let storage = TestBitmap::<2>::zeroed();
        let bitmap = storage.init(1024);
        assert!(bitmap.is_all_clear());

        assert!(bitmap.set_range(10, 3));
        assert!(bitmap.all_set(10, 3));
        assert_eq!(bitmap.popcount(), 3);

        assert!(!bitmap.set_range(11, 2));
        assert_eq!(bitmap.popcount(), 3);

        assert!(bitmap.clear_range(11, 2));
        assert!(bitmap.is_set(10));
        assert!(bitmap.all_clear(11, 2));
        assert_eq!(bitmap.popcount(), 1);
    }

    #[test]
    fn bitmap_traversal_visits_bits_and_ranges() {
        let storage = TestBitmap::<2>::zeroed();
        let bitmap = storage.init(1024);
        assert!(bitmap.set_range(2, 3));

        let mut visits = std::vec::Vec::new();
        let flow = bitmap.for_each_set(|idx| {
            visits.push(idx);
            ControlFlow::Continue(())
        });
        assert!(flow.is_continue());
        assert_eq!(visits, std::vec![2, 3, 4]);

        let range_storage = TestBitmap::<2>::zeroed();
        let range_bitmap = range_storage.init(1024);
        assert!(range_bitmap.set_range(16, 4));

        let mut ranges = std::vec::Vec::new();
        let flow = range_bitmap.drain_set_ranges(|start, len| {
            ranges.push((start, len));
            ControlFlow::Continue(())
        });
        assert!(flow.is_continue());
        assert!(range_bitmap.is_all_clear());
        assert_eq!(ranges, std::vec![(16, 4)]);
    }

    #[test]
    fn bbitmap_find_and_clear_claims_one_range() {
        let storage = TestBinnedBitmap::<2>::zeroed();
        let bitmap = storage.init(1024);
        assert!(bitmap.set_range(0, 4));

        assert_eq!(bitmap.try_find_and_clear(0, 1), Some(0));

        let remaining = (0..4).filter(|&i| bitmap.all_set(i, 1)).count();
        assert_eq!(remaining, 3);
    }

    #[test]
    fn bbitmap_find_and_clear_rejects_empty_request() {
        let storage = TestBinnedBitmap::<2>::zeroed();
        let bitmap = storage.init(1024);
        assert!(bitmap.set_range(0, 4));

        assert_eq!(bitmap.try_find_and_clear(0, 0), None);
        assert!(bitmap.all_set(0, 4));
    }

    /// Property regression: `try_find_and_claim` must keep `chunkmap`
    /// synchronized with every chunk when the visitor declines and restores a bit.
    #[test]
    fn prop_try_find_and_claim_visit_keeps_chunkmap_consistent() {
        use rand::rngs::StdRng;
        use rand::{Rng, SeedableRng};

        let seeds = if cfg!(miri) { 2 } else { 32 };
        let steps = if cfg!(miri) { 16 } else { 64 };
        for seed in 0..seeds {
            let mut rng = StdRng::seed_from_u64(0xB17A_0001 ^ seed);
            let chunk_count = rng.gen_range(1..=4usize);
            let total_bits = chunk_count * BCHUNK_BITS;

            let storage = TestBitmap::<4>::zeroed();
            let bitmap = storage.init(total_bits);
            let mut model = std::vec![false; total_bits];

            for _ in 0..steps {
                match rng.gen_range(0..3) {
                    0 => {
                        let bit = rng.gen_range(0..total_bits);
                        bitmap.set_bit(bit);
                        model[bit] = true;
                    }
                    1 => {
                        let bit = rng.gen_range(0..total_bits);
                        bitmap.clear_bit(bit);
                        model[bit] = false;
                    }
                    _ => {
                        let tseq = rng.gen_range(0..total_bits);
                        let accept = rng.gen_bool(0.5);
                        let mut visited = std::vec::Vec::new();
                        let found = bitmap.try_find_and_claim(tseq, |idx| {
                            visited.push(idx);
                            if accept {
                                ClaimDecision::Claimed
                            } else {
                                ClaimDecision::DeclineAndRestore
                            }
                        });
                        let any_set = model.iter().any(|&b| b);
                        if accept {
                            assert_eq!(found.is_some(), any_set);
                        } else {
                            assert!(found.is_none());
                        }
                        for idx in visited {
                            assert!(model[idx], "visited clear bit {idx}");
                            if accept {
                                model[idx] = false;
                            }
                        }
                    }
                }

                // Invariant: `chunkmap` bit `c` must be set whenever chunk `c` has any set bit,
                // and every model-set bit must remain set in the bitmap.
                for (c, chunk_model) in model.chunks(BCHUNK_BITS).enumerate() {
                    let chunk_has_set = chunk_model.iter().any(|&b| b);
                    let chunkmap_bit = storage.chunkmap().all_in_state(c, 1, true);
                    if chunk_has_set {
                        assert!(
                            chunkmap_bit,
                            "seed={seed}: chunk {c} has set bits but chunkmap bit is clear"
                        );
                    }
                    for (off, &expected) in chunk_model.iter().enumerate() {
                        let bit = c * BCHUNK_BITS + off;
                        assert_eq!(bitmap.is_set(bit), expected);
                    }
                }
            }
        }
    }

    #[test]
    fn bbitmap_unsafe_set_n_sets_final_chunkmap_bit_when_tail_fits_in_cidx() {
        let storage = TestBinnedBitmap::<2>::zeroed();
        let slice_count = BCHUNK_BITS + 2; // 514 slices on 64-bit
        let info_slices = 2;
        let bbitmap = storage.init(slice_count);
        bbitmap.init_set_range(info_slices, slice_count - info_slices);

        // Chunk 1 (slices 512..514) must be marked in `chunkmap` and claimable.
        assert!(storage.chunkmap().all_in_state(1, 1, true));

        // Claim all slices in chunk 0 first, then verify chunk 1's 2 slices are discoverable.
        let mut claimed = 0usize;
        for _ in 0..(slice_count - info_slices) {
            let idx = bbitmap.try_find_and_clear(0, 1).unwrap_or_else(|| {
                panic!(
                    "expected to claim all {} free slices, stopped at {claimed}",
                    slice_count - info_slices
                )
            });
            assert!(idx >= info_slices && idx < slice_count);
            claimed += 1;
        }
        assert_eq!(claimed, slice_count - info_slices);
    }

    #[test]
    fn partial_trailing_chunk_is_not_stranded_after_medium_alloc() {
        let storage = TestBinnedBitmap::<2>::zeroed();
        let slice_count = BCHUNK_BITS + 16; // 528 slices -> chunk 1 has 16 valid bits
        let bbitmap = storage.init(slice_count);
        // Populate only chunk 1 (slices 512..528) so allocations hit chunk 1 at cidx == 0.
        bbitmap.init_set_range(BCHUNK_BITS, 16);

        let medium_idx = bbitmap.try_find_and_clear(0, 8).unwrap();
        assert_eq!(medium_idx, BCHUNK_BITS);

        // Free those 8 slices back; chunk 1 must remain reachable by ChunkBin::Small (n = 1).
        bbitmap.set_range(medium_idx, 8);

        let small_idx = bbitmap
            .try_find_and_clear(0, 1)
            .expect("partial trailing chunk must remain reachable by Small after medium free");
        assert!(small_idx >= BCHUNK_BITS && small_idx < slice_count);
    }

    #[test]
    fn bitmap_for_each_run_spans_words_and_chunks() {
        let storage = TestBitmap::<2>::zeroed();
        let bitmap = storage.init(BCHUNK_BITS * 2);
        // Set runs crossing a 64-bit bfield boundary (60..70) and a 512-bit chunk boundary (508..518).
        bitmap.set_range(60, 10);
        bitmap.set_range(508, 10);

        let mut set_runs = std::vec::Vec::new();
        let flow = bitmap.for_each_run(58, 464, true, |s, len| {
            set_runs.push((s, len));
            ControlFlow::Continue(())
        });
        assert!(flow.is_continue());
        assert_eq!(set_runs, std::vec![(60, 10), (508, 10)]);

        let mut clear_runs = std::vec::Vec::new();
        let flow = bitmap.for_each_run(58, 464, false, |s, len| {
            clear_runs.push((s, len));
            ControlFlow::Continue(())
        });
        assert!(flow.is_continue());
        assert_eq!(clear_runs, std::vec![(58, 2), (70, 438), (518, 4)]);

        // Verify early termination breaks and stops scanning.
        let mut seen = 0usize;
        let flow = bitmap.for_each_run(58, 464, true, |_, _| {
            seen += 1;
            ControlFlow::Break(())
        });
        assert!(flow.is_break());
        assert_eq!(seen, 1);
    }

    #[test]
    fn init_in_place_zero_bits_does_not_touch_memory() {
        let bitmap_ptr = core::ptr::NonNull::<Bitmap>::dangling().as_ptr();
        let bbitmap_ptr = core::ptr::NonNull::<BinnedBitmap>::dangling().as_ptr();
        // SAFETY: `bit_count == 0` has a 0-byte layout and must return early
        // without dereferencing the pointer.
        unsafe {
            Bitmap::init_in_place(bitmap_ptr, 0);
            BinnedBitmap::init_in_place(bbitmap_ptr, 0);
        }
    }

    #[test]
    fn drain_ranges_restore_only_unvisited_bits_and_clear_empty_chunkmap() {
        for aligned in [false, true] {
            let storage = TestBitmap::<2>::zeroed();
            let bitmap = storage.init(BCHUNK_BITS * 2);
            // Set two disjoint aligned runs in chunk 0.
            bitmap.set_range(0, 2);
            bitmap.set_range(4, 2);
            assert!(bitmap.chunkmap.all_in_state(0, 1, true));

            let mut visited = std::vec::Vec::new();
            let flow = if aligned {
                bitmap.drain_aligned_ranges(2, |idx, len| {
                    visited.push((idx, len));
                    ControlFlow::Break(())
                })
            } else {
                bitmap.drain_set_ranges(|idx, len| {
                    visited.push((idx, len));
                    ControlFlow::Break(())
                })
            };
            assert!(flow.is_break());
            assert_eq!(visited, std::vec![(0, 2)]);
            // The already-visited range [0..2) must remain cleared; the unvisited
            // range [4..6) must be restored for the next drain pass.
            assert!(bitmap.all_clear(0, 2));
            assert!(bitmap.all_set(4, 2));

            let mut rest = std::vec::Vec::new();
            let flow = if aligned {
                bitmap.drain_aligned_ranges(2, |idx, len| {
                    rest.push((idx, len));
                    ControlFlow::Continue(DrainAction::Consumed)
                })
            } else {
                bitmap.drain_set_ranges(|idx, len| {
                    rest.push((idx, len));
                    ControlFlow::Continue(())
                })
            };
            assert!(flow.is_continue());
            assert_eq!(rest, std::vec![(4, 2)]);
            assert!(bitmap.all_clear(0, BCHUNK_BITS));
            assert!(
                !bitmap.chunkmap.all_in_state(0, 1, true),
                "draining chunk 0 empty (aligned={aligned}) must clear chunkmap bit"
            );
        }
    }

    #[test]
    fn drain_aligned_ranges_normalizes_non_power_of_two_without_stranding_or_dropping_retained() {
        for min_slices in [3usize, 5, 33, 63, 65] {
            let expected_stride = min_slices.min(BFIELD_BITS).next_power_of_two();
            let storage = TestBitmap::<1>::zeroed();
            let bitmap = storage.init(BCHUNK_BITS);
            bitmap.set_range(0, BFIELD_BITS);

            let mut visited = std::vec::Vec::new();
            let flow = bitmap.drain_aligned_ranges(min_slices, |idx, len| {
                visited.push((idx, len));
                ControlFlow::Continue(DrainAction::Consumed)
            });
            assert!(flow.is_continue());
            assert_eq!(visited.len(), BFIELD_BITS / expected_stride);
            for (k, &(idx, len)) in visited.iter().enumerate() {
                assert_eq!(idx, k * expected_stride);
                assert_eq!(len, expected_stride);
            }
            assert!(bitmap.all_clear(0, BFIELD_BITS));
            assert!(!bitmap.chunkmap.all_in_state(0, 1, true));
        }

        // Retaining a contended 2 MiB (32-slice) run preserves its bits and
        // chunkmap bit while consuming the adjacent run.
        let storage = TestBitmap::<1>::zeroed();
        let bitmap = storage.init(BCHUNK_BITS);
        bitmap.set_range(0, BFIELD_BITS);
        let mut first_pass = std::vec::Vec::new();
        let flow = bitmap.drain_aligned_ranges(32, |idx, len| {
            first_pass.push((idx, len));
            if idx == 0 {
                ControlFlow::Continue(DrainAction::Retain)
            } else {
                ControlFlow::Continue(DrainAction::Consumed)
            }
        });
        assert!(flow.is_continue());
        assert_eq!(first_pass, std::vec![(0, 32), (32, 32)]);
        assert!(bitmap.all_set(0, 32));
        assert!(bitmap.all_clear(32, 32));
        assert!(bitmap.chunkmap.all_in_state(0, 1, true));

        let mut second_pass = std::vec::Vec::new();
        let flow = bitmap.drain_aligned_ranges(32, |idx, len| {
            second_pass.push((idx, len));
            ControlFlow::Continue(DrainAction::Consumed)
        });
        assert!(flow.is_continue());
        assert_eq!(second_pass, std::vec![(0, 32)]);
        assert!(bitmap.all_clear(0, BFIELD_BITS));
        assert!(!bitmap.chunkmap.all_in_state(0, 1, true));
    }

    /// Property test: randomized `set_range`, `clear_range`, `drain_set_ranges`, and
    /// `drain_aligned_ranges` (including arbitrary early `Break(())` stops) must stay
    /// bit-for-bit identical to a reference model and keep `chunkmap` exact.
    #[test]
    fn prop_drain_ranges_preserve_chunkmap_and_exact_bit_model() {
        use rand::rngs::StdRng;
        use rand::{Rng, SeedableRng};

        let seeds = if cfg!(miri) { 2 } else { 24 };
        let steps = if cfg!(miri) { 12 } else { 48 };
        for seed in 0..seeds {
            let mut rng = StdRng::seed_from_u64(0xD8A1_0001 ^ seed);
            let chunk_count = rng.gen_range(1..=3usize);
            let total_bits = chunk_count * BCHUNK_BITS;

            let storage = TestBitmap::<3>::zeroed();
            let bitmap = storage.init(total_bits);
            let mut model = std::vec![false; total_bits];

            for _ in 0..steps {
                match rng.gen_range(0..4) {
                    0 => {
                        let start = rng.gen_range(0..total_bits);
                        let max_len = (total_bits - start).min(80);
                        let len = rng.gen_range(1..=max_len);
                        bitmap.set_range(start, len);
                        for slot in &mut model[start..start + len] {
                            *slot = true;
                        }
                    }
                    1 => {
                        let start = rng.gen_range(0..total_bits);
                        let max_len = (total_bits - start).min(80);
                        let len = rng.gen_range(1..=max_len);
                        bitmap.clear_range(start, len);
                        for slot in &mut model[start..start + len] {
                            *slot = false;
                        }
                    }
                    2 => {
                        let break_after = if rng.gen_bool(0.5) {
                            Some(rng.gen_range(0..=4usize))
                        } else {
                            None
                        };
                        let mut seen = 0usize;
                        let _ = bitmap.drain_set_ranges(|idx, len| {
                            assert!(len > 0);
                            for (off, slot) in model[idx..idx + len].iter_mut().enumerate() {
                                assert!(*slot, "drained clear bit {}", idx + off);
                                *slot = false;
                            }
                            seen += 1;
                            if break_after.is_some_and(|limit| seen > limit) {
                                ControlFlow::Break(())
                            } else {
                                ControlFlow::Continue(())
                            }
                        });
                    }
                    _ => {
                        let min_slices = [2usize, 3, 4, 5, 8, 16, 33][rng.gen_range(0..7)];
                        let expected_stride = min_slices.min(BFIELD_BITS).next_power_of_two();
                        let break_after = if rng.gen_bool(0.5) {
                            Some(rng.gen_range(0..=4usize))
                        } else {
                            None
                        };
                        let mut seen = 0usize;
                        let _ = bitmap.drain_aligned_ranges(min_slices, |idx, len| {
                            assert_eq!(len, expected_stride);
                            seen += 1;
                            let action = if break_after.is_some_and(|limit| seen > limit) {
                                ControlFlow::Break(())
                            } else if rng.gen_bool(0.25) {
                                ControlFlow::Continue(DrainAction::Retain)
                            } else {
                                ControlFlow::Continue(DrainAction::Consumed)
                            };
                            let retain =
                                matches!(action, ControlFlow::Continue(DrainAction::Retain));
                            for (off, slot) in model[idx..idx + len].iter_mut().enumerate() {
                                assert!(*slot, "visited clear bit {}", idx + off);
                                if !retain {
                                    *slot = false;
                                }
                            }
                            action
                        });
                    }
                }

                for (c, chunk_model) in model.chunks(BCHUNK_BITS).enumerate() {
                    let has_set = chunk_model.iter().any(|&b| b);
                    let chunkmap_bit = storage.chunkmap().all_in_state(c, 1, true);
                    if has_set {
                        assert!(
                            chunkmap_bit,
                            "seed={seed}: chunk {c} has set bits after drain but chunkmap bit is clear"
                        );
                    }
                    for (off, &expected) in chunk_model.iter().enumerate() {
                        assert_eq!(bitmap.is_set(c * BCHUNK_BITS + off), expected);
                    }
                }
            }
        }
    }

    /// Property test: `BinnedBitmap` randomized `set_range`, `try_clear_in_chunk`, and
    /// `try_find_and_clear` across single-word, cross-word, and multi-chunk widths must
    /// keep `chunkmap` synchronized with every chunk and match the reference model.
    #[test]
    fn prop_bbitmap_try_find_and_clear_keeps_chunkmap_consistent() {
        use rand::rngs::StdRng;
        use rand::{Rng, SeedableRng};

        let seeds = if cfg!(miri) { 2 } else { 24 };
        let steps = if cfg!(miri) { 16 } else { 64 };
        for seed in 0..seeds {
            let mut rng = StdRng::seed_from_u64(0xBB17_0001 ^ seed);
            let chunk_count = rng.gen_range(1..=3usize);
            let total_bits = chunk_count * BCHUNK_BITS;

            let storage = TestBinnedBitmap::<3>::zeroed();
            let bbitmap = storage.init(total_bits);
            let mut model = std::vec![false; total_bits];

            for _ in 0..steps {
                match rng.gen_range(0..4) {
                    0 => {
                        let start = rng.gen_range(0..total_bits);
                        let max_len = (total_bits - start).min(BCHUNK_BITS);
                        let len = rng.gen_range(1..=max_len);
                        bbitmap.set_range(start, len);
                        for slot in &mut model[start..start + len] {
                            *slot = true;
                        }
                    }
                    1 => {
                        let chunk = rng.gen_range(0..chunk_count);
                        let off = rng.gen_range(0..BCHUNK_BITS);
                        let max_len = (BCHUNK_BITS - off).min(72);
                        let len = rng.gen_range(1..=max_len);
                        let idx = chunk * BCHUNK_BITS + off;
                        let expect_ok = model[idx..idx + len].iter().all(|&b| b);
                        let ok = bbitmap.try_clear_in_chunk(idx, len);
                        assert_eq!(ok, expect_ok);
                        if ok {
                            for slot in &mut model[idx..idx + len] {
                                *slot = false;
                            }
                        }
                    }
                    _ => {
                        let width = match rng.gen_range(0..5) {
                            0 => 1,
                            1 => 8,
                            2 => rng.gen_range(2..=BFIELD_BITS),
                            3 => rng.gen_range(BFIELD_BITS + 1..=BCHUNK_BITS),
                            _ => rng.gen_range(1..=total_bits.min(BCHUNK_BITS + 64)),
                        };
                        let tseq = rng.gen_range(0..total_bits);
                        if let Some(idx) = bbitmap.try_find_and_clear(tseq, width) {
                            assert!(idx + width <= total_bits);
                            for slot in &mut model[idx..idx + width] {
                                assert!(*slot, "claimed clear bit");
                                *slot = false;
                            }
                        } else {
                            // When `try_find_and_clear` fails for width <= BCHUNK_BITS
                            // (or multi-chunk), verify no chunk had an unfound contiguous
                            // run of `width` bits inside a chunk (when width <= BCHUNK_BITS).
                            if width <= BCHUNK_BITS {
                                for chunk_model in model.chunks(BCHUNK_BITS) {
                                    let mut run = 0usize;
                                    for &bit in chunk_model {
                                        run = if bit { run + 1 } else { 0 };
                                        assert!(
                                            run < width,
                                            "seed={seed}: missed contiguous run of width {width}"
                                        );
                                    }
                                }
                            }
                        }
                    }
                }

                for (c, chunk_model) in model.chunks(BCHUNK_BITS).enumerate() {
                    if chunk_model.iter().any(|&b| b) {
                        assert!(
                            storage.chunkmap().all_in_state(c, 1, true),
                            "seed={seed}: chunk {c} has set bits but chunkmap bit is clear"
                        );
                    }
                }
            }
        }
    }

    /// Concurrency regression property for `ChunkFindClear::Found { rolled_back }` and
    /// `try_mark_chunk_empty`: racing cross-word `try_find_and_clear`, `try_clear_in_chunk`,
    /// and `set_range` on a single chunk must never strand set bits with `chunkmap == 0`.
    #[cfg(not(miri))]
    #[test]
    fn prop_concurrent_bbitmap_rollback_and_empty_never_strand_bits() {
        use std::sync::Barrier;

        for round in 0..8usize {
            let storage = TestBinnedBitmap::<1>::zeroed();
            let total_bits = BCHUNK_BITS;
            let bm = storage.init(total_bits);
            let barrier = Barrier::new(3);

            std::thread::scope(|s| {
                s.spawn(|| {
                    barrier.wait();
                    for step in 0..400usize {
                        let width = [5usize, 7, 13, 65][(round + step) % 4];
                        if let Some(idx) = bm.try_find_and_clear(step, width) {
                            bm.set_range(idx, width);
                        }
                    }
                });

                s.spawn(|| {
                    barrier.wait();
                    for step in 0..400usize {
                        // Contend on the exact word boundary bits 60..65 and word 3.
                        if bm.try_clear_in_chunk(64, 1) {
                            bm.set_range(64, 1);
                        }
                        if step % 2 == 0 && bm.try_clear_in_chunk(60, 4) {
                            bm.set_range(60, 4);
                        }
                    }
                });

                s.spawn(|| {
                    barrier.wait();
                    for _ in 0..400usize {
                        bm.set_range(60, 5);
                        bm.set_range(192, 5);
                        bm.set_range(256, 65);
                    }
                });
            });

            // After all threads settle, if any bit in chunk 0 is set, chunkmap bit 0 MUST be set,
            // and draining all 1-bit claims must find every single set bit.
            let remaining = (0..total_bits).filter(|&i| bm.all_set(i, 1)).count();
            if remaining > 0 {
                assert!(
                    storage.chunkmap().all_in_state(0, 1, true),
                    "round={round}: {remaining} bits stranded with chunkmap[0] == 0"
                );
                let mut drained = 0usize;
                while bm.try_find_and_clear(0, 1).is_some() {
                    drained += 1;
                }
                assert_eq!(drained, remaining);
            }
        }
    }
}
