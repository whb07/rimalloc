//! Chunk-level summary bitmaps (`chunkmap`) and size-class bin classification.

use core::sync::atomic::Ordering;

use crate::types::MI_ENABLE_LARGE_PAGES;

use super::{BCHUNK_BITS, BFIELD_BITS, BinnedBitmapRef, BitmapRef};

/// Size-class bin assigned to chunks in a [`super::BinnedBitmap`].
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ChunkBin {
    Small = 0,
    Other = 1,
    Medium = 2,
    Large = 3,
    Huge = 4,
}

impl ChunkBin {
    pub(crate) const COUNT: usize = 5;
    pub(crate) const ALL: [Self; Self::COUNT] = [
        Self::Small,
        Self::Other,
        Self::Medium,
        Self::Large,
        Self::Huge,
    ];

    #[inline]
    pub(crate) const fn index(self) -> usize {
        self as usize
    }

    #[inline]
    pub(crate) const fn for_slice_count(slice_count: usize) -> Self {
        if slice_count == 1 {
            Self::Small
        } else if slice_count == 8 {
            Self::Medium
        } else if MI_ENABLE_LARGE_PAGES != 0 && slice_count == BFIELD_BITS {
            Self::Large
        } else if slice_count > BCHUNK_BITS {
            Self::Huge
        } else {
            Self::Other
        }
    }
}

impl BitmapRef<'_> {
    #[inline]
    pub(super) fn mark_chunk_nonempty(&self, chunk_idx: usize) {
        crate::internal::mi_debug_assert!(chunk_idx < self.chunks.len());
        self.chunkmap.set_bit(chunk_idx);
    }

    #[inline(never)]
    pub(super) fn try_mark_chunk_empty(&self, chunk_idx: usize) -> bool {
        crate::internal::mi_debug_assert!(chunk_idx < self.chunks.len());
        let chunk = &self.chunks[chunk_idx];
        if !chunk.all_clear_relaxed() {
            return false;
        }
        self.chunkmap.clear_bit(chunk_idx);
        if !chunk.all_clear_relaxed() {
            self.chunkmap.set_bit(chunk_idx);
            return false;
        }
        true
    }
}

impl BinnedBitmapRef<'_> {
    #[inline(never)]
    pub(super) fn set_chunk_bin(&self, chunk_idx: usize, bin: Option<ChunkBin>) {
        crate::internal::mi_debug_assert!(chunk_idx < self.chunks.len());
        for ibin in ChunkBin::ALL {
            let bin_map = &self.chunkmap_bins[ibin.index()];
            if Some(ibin) == bin {
                bin_map.set_bit(chunk_idx);
            } else {
                bin_map.clear_bit(chunk_idx);
            }
        }
    }

    #[inline]
    fn record_max_accessed(&self, chunk_idx: usize) {
        if chunk_idx > self.chunk_max_accessed.load(Ordering::Relaxed) {
            self.chunk_max_accessed
                .fetch_max(chunk_idx, Ordering::Relaxed);
        }
    }

    #[inline]
    pub(super) fn mark_chunk_nonempty(&self, chunk_idx: usize, reset_bin_if_full: bool) {
        crate::internal::mi_debug_assert!(chunk_idx < self.chunks.len());
        if reset_bin_if_full && self.chunks[chunk_idx].all_set_relaxed() {
            self.set_chunk_bin(chunk_idx, None);
        }
        self.chunkmap.set_bit(chunk_idx);
        self.record_max_accessed(chunk_idx);
    }

    #[inline(never)]
    pub(super) fn try_mark_chunk_empty(&self, chunk_idx: usize) -> bool {
        crate::internal::mi_debug_assert!(chunk_idx < self.chunks.len());
        let chunk = &self.chunks[chunk_idx];
        if !chunk.all_clear_relaxed() {
            return false;
        }
        self.chunkmap.clear_bit(chunk_idx);
        if !chunk.all_clear_relaxed() {
            self.chunkmap.set_bit(chunk_idx);
            return false;
        }
        self.record_max_accessed(chunk_idx);
        true
    }
}
