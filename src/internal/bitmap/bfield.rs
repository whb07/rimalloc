//! Atomic word-level bitfield operations and range iterators for bitmaps.

use core::hint::spin_loop;
use core::sync::atomic::{AtomicUsize, Ordering};

use super::{BCHUNK_BITS, BCHUNK_FIELDS, BFIELD_BITS, SetOutcome};

/// Outcome of clearing one or more bits in a bitfield word or chunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ClearOutcome {
    pub(super) all_were_set: bool,
    pub(super) maybe_all_clear: bool,
}

/// Iterator over set bit indices in a word, from LSB to MSB.
#[derive(Clone)]
pub(super) struct SetBits(usize);

impl SetBits {
    #[inline]
    pub(super) const fn new(word: usize) -> Self {
        Self(word)
    }
}

impl Iterator for SetBits {
    type Item = usize;

    #[inline]
    fn next(&mut self) -> Option<usize> {
        if self.0 == 0 {
            return None;
        }
        let idx = self.0.trailing_zeros() as usize;
        self.0 &= self.0.wrapping_sub(1);
        Some(idx)
    }
}

/// Iterator over set bit indices in a word, cycling from `(tseq % cycle)` and
/// wrapping around to `0` so concurrent threads spread across chunks.
#[derive(Clone)]
pub(super) struct CycleBits {
    first: usize,
    second: usize,
}

impl CycleBits {
    #[inline]
    pub(super) fn new(word: usize, tseq: usize, cycle: usize) -> Self {
        crate::internal::mi_debug_assert!(cycle > 0);
        crate::internal::mi_debug_assert!(cycle <= BFIELD_BITS);
        if word == 0 {
            return Self {
                first: 0,
                second: 0,
            };
        }
        let start = (tseq as u32 as usize) % cycle;
        crate::internal::mi_debug_assert!(start < cycle);
        let cycle_mask = field_mask(cycle - start, start);
        Self {
            first: word & cycle_mask,
            second: word & !cycle_mask,
        }
    }
}

impl Iterator for CycleBits {
    type Item = usize;

    #[inline]
    fn next(&mut self) -> Option<usize> {
        let active = if self.first != 0 {
            &mut self.first
        } else if self.second != 0 {
            &mut self.second
        } else {
            return None;
        };
        let idx = active.trailing_zeros() as usize;
        *active &= active.wrapping_sub(1);
        Some(idx)
    }
}

/// Splits a chunk-local bit range `cidx..cidx + len` into `(field_idx, mask)`
/// pairs, one per covered `AtomicUsize` word.
#[derive(Clone)]
pub(super) struct FieldMasks {
    field: usize,
    bit_offset: usize,
    remaining: usize,
}

impl FieldMasks {
    #[inline]
    pub(super) fn new(cidx: usize, len: usize) -> Self {
        crate::internal::mi_debug_assert!(cidx + len <= BCHUNK_BITS);
        Self {
            field: cidx / BFIELD_BITS,
            bit_offset: cidx % BFIELD_BITS,
            remaining: len,
        }
    }
}

impl Iterator for FieldMasks {
    type Item = (usize, usize);

    #[inline]
    fn next(&mut self) -> Option<(usize, usize)> {
        if self.remaining == 0 {
            return None;
        }
        let field = self.field;
        let offset = self.bit_offset;
        let count = (BFIELD_BITS - offset).min(self.remaining);
        crate::internal::mi_debug_assert!(offset + count <= BFIELD_BITS);
        crate::internal::mi_debug_assert!(field < BCHUNK_FIELDS);
        let mask = field_mask(count, offset);
        self.field += 1;
        self.bit_offset = 0;
        self.remaining -= count;
        Some((field, mask))
    }
}

/// Splits a bitmap-wide bit range `idx..idx + len` into `(chunk_idx, cidx, count)`
/// slices bounded by chunk boundaries.
#[derive(Clone)]
pub(super) struct ChunkSlices {
    chunk_idx: usize,
    cidx: usize,
    remaining: usize,
}

impl ChunkSlices {
    #[inline]
    pub(super) fn new(idx: usize, len: usize) -> Self {
        Self {
            chunk_idx: idx / BCHUNK_BITS,
            cidx: idx % BCHUNK_BITS,
            remaining: len,
        }
    }
}

impl Iterator for ChunkSlices {
    type Item = (usize, usize, usize);

    #[inline]
    fn next(&mut self) -> Option<(usize, usize, usize)> {
        if self.remaining == 0 {
            return None;
        }
        let chunk_idx = self.chunk_idx;
        let cidx = self.cidx;
        let count = (BCHUNK_BITS - cidx).min(self.remaining);
        self.chunk_idx += 1;
        self.cidx = 0;
        self.remaining -= count;
        Some((chunk_idx, cidx, count))
    }
}

#[inline]
pub(super) const fn least_bit(word: usize) -> Option<usize> {
    if word != 0 {
        Some(word.trailing_zeros() as usize)
    } else {
        None
    }
}

#[inline]
pub(super) const fn highest_bit(word: usize) -> Option<usize> {
    if word != 0 {
        Some((usize::BITS - 1 - word.leading_zeros()) as usize)
    } else {
        None
    }
}

#[inline]
pub(super) fn field_mask(bit_count: usize, shift: usize) -> usize {
    crate::internal::mi_debug_assert!(bit_count > 0);
    crate::internal::mi_debug_assert!(shift < BFIELD_BITS);
    crate::internal::mi_debug_assert!(bit_count + shift <= BFIELD_BITS);
    let mask0 = if bit_count < BFIELD_BITS {
        (1usize << bit_count) - 1
    } else {
        !0usize
    };
    mask0 << shift
}

#[inline]
pub(super) fn atomic_set_bit(b: &AtomicUsize, idx: usize) -> bool {
    crate::internal::mi_debug_assert!(idx < BFIELD_BITS);
    let mask = 1usize << idx;
    let old = b.fetch_or(mask, Ordering::AcqRel);
    (old & mask) == 0
}

#[inline]
pub(super) fn atomic_clear_bit(b: &AtomicUsize, idx: usize) -> ClearOutcome {
    crate::internal::mi_debug_assert!(idx < BFIELD_BITS);
    let mask = 1usize << idx;
    let old = b.fetch_and(!mask, Ordering::AcqRel);
    ClearOutcome {
        all_were_set: (old & mask) == mask,
        maybe_all_clear: (old & !mask) == 0,
    }
}

#[inline]
pub(super) fn atomic_clear_once_set(b: &AtomicUsize, idx: usize) {
    crate::internal::mi_debug_assert!(idx < BFIELD_BITS);
    let mask = 1usize << idx;
    let mut old = b.load(Ordering::Relaxed);
    loop {
        if (old & mask) == 0 {
            old = b.load(Ordering::Acquire);
            while (old & mask) == 0 {
                spin_loop();
                old = b.load(Ordering::Acquire);
            }
        }
        match b.compare_exchange_weak(old, old & !mask, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return,
            Err(next) => old = next,
        }
    }
}

#[inline]
pub(super) fn atomic_set_mask(b: &AtomicUsize, mask: usize) -> SetOutcome {
    crate::internal::mi_debug_assert!(mask != 0);
    let old = b.fetch_or(mask, Ordering::AcqRel);
    let overlap = old & mask;
    SetOutcome {
        all_newly_set: overlap == 0,
        already_set: overlap.count_ones() as usize,
    }
}

#[inline]
pub(super) fn atomic_clear_mask(b: &AtomicUsize, mask: usize) -> ClearOutcome {
    crate::internal::mi_debug_assert!(mask != 0);
    let old = b.fetch_and(!mask, Ordering::AcqRel);
    ClearOutcome {
        all_were_set: (old & mask) == mask,
        maybe_all_clear: (old & !mask) == 0,
    }
}

#[inline]
pub(super) fn atomic_set_all(b: &AtomicUsize) {
    let _ = b.swap(!0usize, Ordering::Release);
}

/// Attempts to atomically clear all bits in `mask`, starting from an already-loaded
/// `expect` snapshot. Returns `Some(field_now_clear)` on success, or `None` if
/// any bit in `mask` was already clear.
#[inline]
pub(super) fn atomic_try_clear_mask_of(
    b: &AtomicUsize,
    mask: usize,
    mut expect: usize,
) -> Option<bool> {
    crate::internal::mi_debug_assert!(mask != 0);
    loop {
        if (expect & mask) != mask {
            return None;
        }
        let next = expect & !mask;
        match b.compare_exchange_weak(expect, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return Some(next == 0),
            Err(actual) => expect = actual,
        }
    }
}

#[inline]
pub(super) fn atomic_try_clear_mask(b: &AtomicUsize, mask: usize) -> Option<bool> {
    crate::internal::mi_debug_assert!(mask != 0);
    let expect = b.load(Ordering::Relaxed);
    atomic_try_clear_mask_of(b, mask, expect)
}

#[inline]
pub(super) fn atomic_try_clear_all(b: &AtomicUsize) -> Option<bool> {
    b.compare_exchange(!0usize, 0, Ordering::AcqRel, Ordering::Acquire)
        .ok()
        .map(|_| true)
}

#[inline]
pub(super) fn atomic_is_set(b: &AtomicUsize, idx: usize) -> bool {
    crate::internal::mi_debug_assert!(idx < BFIELD_BITS);
    (b.load(Ordering::Acquire) & (1usize << idx)) != 0
}

#[inline]
pub(super) fn atomic_matches_bit(b: &AtomicUsize, idx: usize, expected_set: bool) -> bool {
    atomic_is_set(b, idx) == expected_set
}

#[inline]
pub(super) fn atomic_matches_mask(b: &AtomicUsize, mask: usize, expected_set: bool) -> bool {
    crate::internal::mi_debug_assert!(mask != 0);
    let bits = b.load(Ordering::Acquire) & mask;
    if expected_set {
        bits == mask
    } else {
        bits == 0
    }
}

#[inline]
pub(super) fn atomic_popcount_mask(b: &AtomicUsize, mask: usize) -> usize {
    (b.load(Ordering::Acquire) & mask).count_ones() as usize
}
