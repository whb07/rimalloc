//! Memory-origin identifiers (`MemId`): a single 24-byte native Rust enum.

#![deny(unsafe_code)]

use core::num::NonZeroU32;
use core::ptr::NonNull;

use crate::allocator::arena::meta::MetaPage;
use crate::allocator::arena::{ArenaRef, SliceRange};
use crate::allocator::ptr::OsMemPtr;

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
        arena: ArenaRef,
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
        arena: ArenaRef,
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
    arena: ArenaRef,
    range: SliceRange,
}

impl ArenaMemId {
    #[inline(always)]
    pub(crate) const fn arena(self) -> ArenaRef {
        self.arena
    }

    #[inline(always)]
    pub(crate) const fn range(self) -> SliceRange {
        self.range
    }
}

#[cfg(test)]
#[allow(unsafe_code)]
mod tests {
    use super::*;
    use core::mem::MaybeUninit;

    #[test]
    fn memid_layout_and_zeroed_representation() {
        assert_eq!(core::mem::size_of::<MemId>(), 24);
        assert_eq!(core::mem::align_of::<MemId>(), 8);
        // SAFETY: `MemId` is `#[repr(u8)]` with `None = 0`, so all-zero bytes
        // form a valid `MemId::None`.
        let zeroed: MemId = unsafe { MaybeUninit::zeroed().assume_init() };
        assert_eq!(zeroed, MemId::None);
        assert!(!zeroed.is_pinned());
        assert!(!zeroed.initially_committed());
        assert!(!zeroed.initially_zero());
    }

    #[test]
    fn os_memid_round_trips_flags_and_fields() {
        let mut byte = 0u8;
        let base = OsMemPtr::from_non_null(NonNull::from_mut(&mut byte));
        let normal = MemId::os(
            Some(base),
            ReservedBytes::new(2048),
            InitiallyCommitted(false),
            InitiallyZero(true),
            Pinned(false),
        );

        let view = normal.as_os().expect("expected OS memid");
        assert_eq!(view.base.map(OsMemPtr::as_ptr), Some(base.as_ptr()));
        assert_eq!(view.size.get(), 2048);
        assert!(!view.initially_committed.0);
        assert!(view.initially_zero.0);
        assert!(!view.pinned.0);
        assert!(!normal.initially_committed());
        assert!(normal.initially_zero());
        assert!(!normal.is_pinned());
    }

    #[test]
    fn external_and_meta_memids_round_trip() {
        let mut byte = 0u8;
        let base = OsMemPtr::from_non_null(NonNull::from_mut(&mut byte));
        let external = MemId::external(
            Some(base),
            ReservedBytes::new(8192),
            InitiallyCommitted(false),
            InitiallyZero(true),
            Pinned(false),
        );

        let MemId::External {
            base: ext_base,
            size,
            ..
        } = external
        else {
            panic!("expected external memid");
        };
        assert_eq!(ext_base.map(OsMemPtr::as_ptr), Some(base.as_ptr()));
        assert_eq!(size.get(), 8192);

        let mut meta_byte = 0u8;
        let meta_page = NonNull::from_mut(&mut meta_byte).cast::<MetaPage>();
        let meta = MemId::meta(meta_page, BlockIndex(7), NonZeroU32::new(3).unwrap());

        let MemId::Meta {
            meta_page: got_page,
            block_index,
            block_count,
            ..
        } = meta
        else {
            panic!("expected meta memid");
        };
        assert_eq!(got_page, meta_page);
        assert_eq!(block_index.0, 7);
        assert_eq!(block_count.get(), 3);
        assert!(meta.is_pinned());
        assert!(meta.initially_committed());
        assert!(meta.initially_zero());
    }

    #[test]
    fn arena_memid_round_trips_slice_metadata() {
        let mut arena = MaybeUninit::<crate::allocator::arena::Arena>::zeroed();
        unsafe { crate::allocator::arena::set_slice_count_for_test(arena.as_mut_ptr(), 32) }
        let arena_ptr =
            unsafe { ArenaRef::from_published(NonNull::new_unchecked(arena.as_mut_ptr())) };
        let range = SliceRange::new(11, 5, arena_ptr.slice_count()).unwrap();
        let memid = MemId::arena(
            arena_ptr,
            range,
            InitiallyCommitted(true),
            InitiallyZero(false),
            Pinned(true),
        );

        let view = memid.as_arena().expect("expected arena memid");
        assert_eq!(view.arena().as_ptr(), arena_ptr.as_ptr());
        assert_eq!(view.range().start_usize(), 11);
        assert_eq!(view.range().count_usize(), 5);
        assert!(memid.is_pinned());
        assert!(memid.initially_committed());
        assert!(!memid.initially_zero());
    }
}
