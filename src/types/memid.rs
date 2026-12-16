//! Memory-origin identifiers (`MemId`): a single 24-byte native Rust enum.

use core::num::NonZeroU32;
use core::ptr::NonNull;

use crate::allocator::arena_meta::MetaPage;

use super::arena::SliceRange;
use super::ptr::{ArenaPtr, OsMemPtr};

/// Compact 1-byte flags carried by non-sentinel [`MemId`] variants.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct MemFlags(u8);

impl MemFlags {
    const PINNED: u8 = 1 << 0;
    const INITIALLY_COMMITTED: u8 = 1 << 1;
    const INITIALLY_ZERO: u8 = 1 << 2;

    #[inline(always)]
    pub(crate) const fn new(
        committed: InitiallyCommitted,
        zero: InitiallyZero,
        pinned: Pinned,
    ) -> Self {
        let mut bits = 0u8;
        if pinned.0 {
            bits |= Self::PINNED;
        }
        if committed.0 {
            bits |= Self::INITIALLY_COMMITTED;
        }
        if zero.0 {
            bits |= Self::INITIALLY_ZERO;
        }
        Self(bits)
    }

    #[inline(always)]
    pub(crate) const fn is_pinned(self) -> bool {
        (self.0 & Self::PINNED) != 0
    }

    #[inline(always)]
    pub(crate) const fn initially_committed(self) -> bool {
        (self.0 & Self::INITIALLY_COMMITTED) != 0
    }

    #[inline(always)]
    pub(crate) const fn initially_zero(self) -> bool {
        (self.0 & Self::INITIALLY_ZERO) != 0
    }

    #[inline(always)]
    pub(crate) fn set_initially_committed(&mut self, committed: bool) {
        if committed {
            self.0 |= Self::INITIALLY_COMMITTED;
        } else {
            self.0 &= !Self::INITIALLY_COMMITTED;
        }
    }

    #[inline(always)]
    pub(crate) fn set_initially_zero(&mut self, zero: bool) {
        if zero {
            self.0 |= Self::INITIALLY_ZERO;
        } else {
            self.0 &= !Self::INITIALLY_ZERO;
        }
    }
}

/// Identifies where an allocator backing region originated (OS, arena, meta,
/// static, external, or none) together with its commit/zero/pin flags.
///
/// Uses `#[repr(u8)]` with `None = 0` so zeroed backing memory is a valid
/// `MemId::None`, while fitting in 24 bytes with zero `unsafe` union reads.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum MemId {
    #[default]
    None = 0,
    #[cfg(any(test, rimalloc_pal = "hooks"))]
    External {
        flags: MemFlags,
        base: Option<OsMemPtr>,
        size: ReservedBytes,
    } = 1,
    Static = 2,
    Meta {
        flags: MemFlags,
        meta_page: NonNull<MetaPage>,
        block_index: BlockIndex,
        block_count: NonZeroU32,
    } = 3,
    Os {
        flags: MemFlags,
        /// Uncommitted trailing pages left past the committed aligned subrange
        /// on backends that over-reserve without partial unmap (Windows).
        uncommitted_tail_pages: u32,
        base: Option<OsMemPtr>,
        size: ReservedBytes,
    } = 4,
    Arena {
        flags: MemFlags,
        arena: ArenaPtr,
        range: SliceRange,
    } = 5,
}

const _: () = assert!(size_of::<MemId>() == 24);

impl MemId {
    #[inline(always)]
    pub(crate) const fn none() -> Self {
        Self::None
    }

    #[inline(always)]
    pub(crate) const fn static_mem() -> Self {
        Self::Static
    }

    #[inline(always)]
    pub(crate) const fn os(
        base: Option<OsMemPtr>,
        size: ReservedBytes,
        committed: InitiallyCommitted,
        zero: InitiallyZero,
        pinned: Pinned,
    ) -> Self {
        Self::os_with_uncommitted_tail(base, size, committed, zero, pinned, 0)
    }

    #[inline(always)]
    pub(crate) const fn os_with_uncommitted_tail(
        base: Option<OsMemPtr>,
        size: ReservedBytes,
        committed: InitiallyCommitted,
        zero: InitiallyZero,
        pinned: Pinned,
        uncommitted_tail_pages: u32,
    ) -> Self {
        Self::Os {
            flags: MemFlags::new(committed, zero, pinned),
            uncommitted_tail_pages,
            base,
            size,
        }
    }

    #[cfg(any(test, rimalloc_pal = "hooks"))]
    #[inline(always)]
    pub(crate) const fn external(
        base: Option<OsMemPtr>,
        size: ReservedBytes,
        committed: InitiallyCommitted,
        zero: InitiallyZero,
        pinned: Pinned,
    ) -> Self {
        Self::External {
            flags: MemFlags::new(committed, zero, pinned),
            base,
            size,
        }
    }

    #[inline(always)]
    pub(crate) const fn arena(
        arena: ArenaPtr,
        range: SliceRange,
        committed: InitiallyCommitted,
        zero: InitiallyZero,
        pinned: Pinned,
    ) -> Self {
        Self::Arena {
            flags: MemFlags::new(committed, zero, pinned),
            arena,
            range,
        }
    }

    #[inline(always)]
    pub(crate) const fn meta(
        meta_page: NonNull<MetaPage>,
        block_index: BlockIndex,
        block_count: NonZeroU32,
    ) -> Self {
        Self::Meta {
            flags: MemFlags::new(InitiallyCommitted(true), InitiallyZero(true), Pinned(true)),
            meta_page,
            block_index,
            block_count,
        }
    }

    #[inline(always)]
    const fn flags(self) -> MemFlags {
        match self {
            Self::None | Self::Static => MemFlags(0),
            #[cfg(any(test, rimalloc_pal = "hooks"))]
            Self::External { flags, .. } => flags,
            Self::Meta { flags, .. } | Self::Os { flags, .. } | Self::Arena { flags, .. } => flags,
        }
    }

    #[inline(always)]
    fn flags_mut(&mut self) -> Option<&mut MemFlags> {
        match self {
            Self::None | Self::Static => None,
            #[cfg(any(test, rimalloc_pal = "hooks"))]
            Self::External { flags, .. } => Some(flags),
            Self::Meta { flags, .. } | Self::Os { flags, .. } | Self::Arena { flags, .. } => {
                Some(flags)
            }
        }
    }

    #[inline(always)]
    pub(crate) const fn is_pinned(self) -> bool {
        self.flags().is_pinned()
    }

    #[inline(always)]
    pub(crate) const fn initially_committed(self) -> bool {
        self.flags().initially_committed()
    }

    #[inline(always)]
    pub(crate) const fn initially_zero(self) -> bool {
        self.flags().initially_zero()
    }

    #[inline(always)]
    pub(crate) fn set_initially_committed(&mut self, committed: bool) {
        if let Some(flags) = self.flags_mut() {
            flags.set_initially_committed(committed);
        }
    }

    #[inline(always)]
    pub(crate) fn set_initially_zero(&mut self, zero: bool) {
        if let Some(flags) = self.flags_mut() {
            flags.set_initially_zero(zero);
        }
    }

    #[cfg(rimalloc_os_process)]
    #[inline(always)]
    pub(crate) const fn is_os(self) -> bool {
        matches!(self, Self::Os { .. })
    }

    #[inline(always)]
    pub(crate) const fn is_arena(self) -> bool {
        matches!(self, Self::Arena { .. })
    }

    #[cfg(test)]
    #[inline(always)]
    pub(crate) const fn is_static(self) -> bool {
        matches!(self, Self::Static)
    }

    #[inline(always)]
    pub(crate) const fn is_refcounted(self) -> bool {
        matches!(
            self,
            Self::Meta { .. } | Self::Os { .. } | Self::Arena { .. }
        )
    }

    #[inline(always)]
    pub(crate) const fn as_os(self) -> Option<OsMemId> {
        match self {
            Self::Os {
                flags,
                uncommitted_tail_pages,
                base,
                size,
            } => Some(OsMemId {
                base,
                size,
                uncommitted_tail_pages,
                initially_committed: InitiallyCommitted(flags.initially_committed()),
                initially_zero: InitiallyZero(flags.initially_zero()),
                pinned: Pinned(flags.is_pinned()),
            }),
            _ => None,
        }
    }

    #[inline(always)]
    pub(crate) const fn as_arena(self) -> Option<ArenaMemId> {
        match self {
            Self::Arena { arena, range, .. } => Some(ArenaMemId { arena, range }),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BlockIndex(pub(crate) u32);

#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub(crate) struct ReservedBytes(pub(crate) usize);

impl ReservedBytes {
    #[inline(always)]
    pub(crate) const fn new(size: usize) -> Self {
        Self(size)
    }

    #[inline(always)]
    pub(crate) const fn get(self) -> usize {
        self.0
    }
}

#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub(crate) struct CommittedBytes(pub(crate) usize);

impl CommittedBytes {
    #[inline(always)]
    pub(crate) const fn new(size: usize) -> Self {
        Self(size)
    }

    #[inline(always)]
    pub(crate) const fn get(self) -> usize {
        self.0
    }

    #[inline(always)]
    pub(crate) const fn is_zero(self) -> bool {
        self.0 == 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct InitiallyCommitted(pub(crate) bool);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct InitiallyZero(pub(crate) bool);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Pinned(pub(crate) bool);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OsMemId {
    pub(crate) base: Option<OsMemPtr>,
    pub(crate) size: ReservedBytes,
    pub(crate) uncommitted_tail_pages: u32,
    pub(crate) initially_committed: InitiallyCommitted,
    pub(crate) initially_zero: InitiallyZero,
    pub(crate) pinned: Pinned,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ArenaMemId {
    arena: ArenaPtr,
    range: SliceRange,
}

impl ArenaMemId {
    #[inline(always)]
    pub(crate) const fn arena(self) -> ArenaPtr {
        self.arena
    }

    #[inline(always)]
    pub(crate) const fn range(self) -> SliceRange {
        self.range
    }
}

#[cfg(test)]
mod tests;
