//! DT-11: Arena and slice domain types.

use super::memid::MemId;
use super::ptr::ArenaPtr;
use super::scalar::SliceCount;

#[derive(Clone, Copy)]
pub(crate) struct ArenaAllocation {
    arena: ArenaPtr,
    range: SliceRange,
    memid: MemId,
}

impl ArenaAllocation {
    #[inline(always)]
    pub(crate) const fn new(arena: ArenaPtr, range: SliceRange, memid: MemId) -> Self {
        Self {
            arena,
            range,
            memid,
        }
    }

    #[inline(always)]
    pub(crate) fn arena(self) -> ArenaPtr {
        self.arena
    }

    #[inline(always)]
    pub(crate) fn range(self) -> SliceRange {
        self.range
    }

    #[inline(always)]
    pub(crate) fn memid_mut(&mut self) -> &mut MemId {
        &mut self.memid
    }

    #[inline(always)]
    pub(crate) fn memid(self) -> MemId {
        self.memid
    }
}

/// Error when creating an arena slice range.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SliceError {
    Overflow,
    OutOfBounds,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SliceRange {
    start: u32,
    count: SliceCount,
}

impl SliceRange {
    pub(crate) fn new(
        start: usize,
        count: usize,
        arena_slices: SliceCount,
    ) -> Result<Self, SliceError> {
        let start_u32: u32 = start.try_into().map_err(|_| SliceError::Overflow)?;
        let count = SliceCount::from_usize(count).ok_or(SliceError::Overflow)?;
        let end = start_u32
            .checked_add(count.get())
            .ok_or(SliceError::Overflow)?;
        if end > arena_slices.get() {
            return Err(SliceError::OutOfBounds);
        }

        Ok(Self {
            start: start_u32,
            count,
        })
    }

    pub(crate) fn single_at_offset(self, offset: usize) -> Result<Self, SliceError> {
        if offset >= self.count_usize() {
            return Err(SliceError::OutOfBounds);
        }

        Ok(Self {
            // `SliceRange` invariants guarantee `start + count <= u32::MAX`,
            // and `offset < count`.
            start: self.start + offset as u32,
            count: unsafe { SliceCount::new_unchecked(1) },
        })
    }

    #[inline(always)]
    pub(crate) const fn start_usize(self) -> usize {
        self.start as usize
    }

    pub(crate) fn count(self) -> SliceCount {
        self.count
    }

    #[inline(always)]
    pub(crate) const fn count_usize(self) -> usize {
        self.count.get() as usize
    }

    #[inline(always)]
    pub(crate) const fn end_usize(self) -> usize {
        self.start_usize() + self.count_usize()
    }

    #[cfg(test)]
    pub(crate) fn checked_add_offset(self, offset: usize) -> Result<usize, SliceError> {
        let index = self
            .start_usize()
            .checked_add(offset)
            .ok_or(SliceError::Overflow)?;
        let index_u32: u32 = index.try_into().map_err(|_| SliceError::Overflow)?;
        Ok(index_u32 as usize)
    }
}

#[repr(transparent)]
#[derive(Clone, Copy)]
pub(crate) struct MatchNuma(bool);

impl MatchNuma {
    #[inline(always)]
    pub(crate) const fn new(match_numa: bool) -> Self {
        Self(match_numa)
    }

    #[inline(always)]
    pub(crate) const fn get(self) -> bool {
        self.0
    }
}

#[repr(transparent)]
#[derive(Clone, Copy)]
pub(crate) struct AllowPinned(bool);

impl AllowPinned {
    #[inline(always)]
    pub(crate) const fn new(allow_pinned: bool) -> Self {
        Self(allow_pinned)
    }

    #[inline(always)]
    pub(crate) const fn get(self) -> bool {
        self.0
    }
}

#[cfg(test)]
mod tests;
