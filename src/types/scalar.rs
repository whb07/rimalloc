//! Scalar domain wrappers for allocator sizes, counts, indexes, and bins.
//!
//! These crate-private newtypes are zero-cost layout boundaries: checked
//! constructors validate raw inputs, while unchecked constructors are reserved
//! for call sites that have already proved the scalar domain.

use core::num::{NonZeroU16, NonZeroU32, NonZeroUsize};

/// Domain-specific error for allocation size overflows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum AllocSizeError {
    Overflow,
}

/// Severity/category for internal allocator diagnostic error messages.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum DiagnosticError {
    /// Memory corruption, double-free, or broken invariant (aborts in debug/secure).
    Corruption,
    /// Invalid caller pointer or argument.
    InvalidInput,
    /// Allocation size or alignment overflow.
    Overflow,
    /// Out of memory.
    OutOfMemory,
    /// Recoverable diagnostic condition (e.g. double-free skip, arena mismatch).
    Recoverable,
}

/// User-requested allocation size (may be zero).
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub(crate) struct RequestedSize(usize);

impl RequestedSize {
    pub(crate) const MIN_ZERO_SIZE: usize = core::mem::size_of::<usize>();

    #[inline(always)]
    pub(crate) const fn new(size: usize) -> Self {
        Self(size)
    }
    #[inline(always)]
    pub(crate) const fn get(self) -> usize {
        self.0
    }
    #[inline(always)]
    pub(crate) const fn effective_size(self) -> usize {
        if self.0 == 0 {
            Self::MIN_ZERO_SIZE
        } else {
            self.0
        }
    }
    #[inline]
    pub(crate) fn checked_padded(self) -> Result<PaddedSize, AllocSizeError> {
        self.0
            .checked_add(crate::types::PADDING_SIZE)
            .and_then(NonZeroUsize::new)
            .map(PaddedSize)
            .ok_or(AllocSizeError::Overflow)
    }

    /// Padded size without overflow checking (branchless in release).
    ///
    /// # Safety
    ///
    /// The caller must guarantee `self.get() + PADDING_SIZE` does not overflow
    /// and is non-zero. On the small allocation path this holds because
    /// `size <= SMALL_SIZE_MAX` (≤ 1024) and `size > 0`; on other paths where
    /// zero or overflow is possible, use `checked_padded` instead.
    #[inline(always)]
    pub(crate) unsafe fn padded_unchecked(self) -> PaddedSize {
        crate::internal::alloc_debug_assert!(
            matches!(
                self.0.checked_add(crate::types::PADDING_SIZE),
                Some(sum) if sum > 0
            ),
            "requested size + padding must be non-zero and not overflow"
        );
        unsafe { PaddedSize::new_unchecked(self.0.wrapping_add(crate::types::PADDING_SIZE)) }
    }
}

/// Effective size after mimalloc zero-size normalization (never zero in Rust paths).
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub(crate) struct EffectiveSize(NonZeroUsize);

impl EffectiveSize {
    /// # Safety
    /// `size` must be non-zero.
    #[inline(always)]
    pub(crate) const unsafe fn new_unchecked(size: usize) -> Self {
        Self(unsafe { NonZeroUsize::new_unchecked(size) })
    }
    #[inline(always)]
    pub(crate) const fn get(self) -> usize {
        self.0.get()
    }
}

/// Padded request (requested + PADDING_SIZE). Never zero.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub(crate) struct PaddedSize(NonZeroUsize);

impl PaddedSize {
    /// # Safety
    /// `size` must be non-zero.
    #[inline(always)]
    pub(crate) const unsafe fn new_unchecked(size: usize) -> Self {
        Self(unsafe { NonZeroUsize::new_unchecked(size) })
    }
    #[inline(always)]
    pub(crate) const fn get(self) -> usize {
        self.0.get()
    }
}

/// Usable size visible to the user (excludes padding).
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub(crate) struct UsableSize(usize);

impl UsableSize {
    #[inline(always)]
    pub(crate) const fn new(size: usize) -> Self {
        Self(size)
    }
    #[inline(always)]
    pub(crate) const fn get(self) -> usize {
        self.0
    }
    #[inline]
    pub(crate) fn checked_sub(self, sub: usize) -> Result<Self, AllocSizeError> {
        self.0
            .checked_sub(sub)
            .map(Self)
            .ok_or(AllocSizeError::Overflow)
    }
}

/// Raw page block size (includes padding). Never zero.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub(crate) struct BlockSize(NonZeroUsize);

impl BlockSize {
    #[inline(always)]
    pub(crate) const fn from_padded(size: PaddedSize) -> Self {
        Self(size.0)
    }

    /// # Safety
    /// `size` must be non-zero.
    #[inline(always)]
    pub(crate) const unsafe fn new_unchecked(size: usize) -> Self {
        Self(unsafe { NonZeroUsize::new_unchecked(size) })
    }
    #[inline(always)]
    pub(crate) const fn get(self) -> usize {
        self.0.get()
    }
    /// Subtract padding to get the user-visible usable size.
    ///
    /// Uses `wrapping_sub` (branchless in release) rather than `checked_sub` to
    /// honor the spec's zero-added-branches mandate for the free path (spec §1
    /// invariant 17). Correctness relies on the invariant below; a release build
    /// cannot detect a violation, so this is only sound when the caller upholds it.
    ///
    /// # Safety (invariant)
    ///
    /// For any initialized page, `page_block_size` returns a value that already
    /// includes `PADDING_SIZE` (padding is reserved when the page is sized), so
    /// `block_size >= PADDING_SIZE` always holds. The `debug_assert!` catches
    /// corruption in debug builds. If this invariant cannot be guaranteed at a
    /// call site, the caller must validate before constructing the `BlockSize`.
    #[inline(always)]
    pub(crate) fn usable(self) -> UsableSize {
        crate::internal::alloc_debug_assert!(
            self.get().checked_sub(crate::types::PADDING_SIZE).is_some(),
            "Block size must be at least as large as padding size"
        );
        UsableSize(self.get().wrapping_sub(crate::types::PADDING_SIZE))
    }
}

/// Alignment requirement (power of two, non-zero).
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub(crate) struct Alignment(NonZeroUsize);

impl Alignment {
    /// Safely creates an `Alignment`, verifying it is a non-zero power of two.
    #[inline(always)]
    pub(crate) fn new(align: usize) -> Option<Self> {
        if align.is_power_of_two() {
            Some(unsafe { Self::new_unchecked(align) })
        } else {
            None
        }
    }
    /// # Safety
    /// `align` must be a non-zero power of two.
    #[inline(always)]
    pub(crate) const unsafe fn new_unchecked(align: usize) -> Self {
        Self(unsafe { NonZeroUsize::new_unchecked(align) })
    }
    #[inline(always)]
    pub(crate) const fn get(self) -> usize {
        self.0.get()
    }
}

/// Non-zero dynamic thread-local storage key (slot index + generation version).
///
/// `Option<ThreadLocalKey>` uses `NonZeroUsize` niche optimization (`None == 0`)
/// and has the exact layout of `usize`.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) struct ThreadLocalKey(NonZeroUsize);

impl ThreadLocalKey {
    /// # Safety
    /// `raw` must be non-zero.
    #[inline(always)]
    pub(crate) const unsafe fn new_unchecked(raw: usize) -> Self {
        Self(unsafe { NonZeroUsize::new_unchecked(raw) })
    }

    #[inline(always)]
    pub(crate) const fn get(self) -> usize {
        self.0.get()
    }
}

/// Mode for reclaiming abandoned pages during cross-thread free.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum PageReclaimOnFree {
    /// Never reclaim abandoned pages on free (`page_reclaim_on_free < 0`).
    Disabled,
    /// Reclaim only pages originally owned by the freeing thread (`0` or `>= 2`).
    SameThreadOnly,
    /// Also reclaim pages owned by other threads (`1`).
    CrossThread,
}

impl PageReclaimOnFree {
    #[inline(always)]
    pub(crate) const fn from_raw(value: i64) -> Self {
        if value < 0 {
            Self::Disabled
        } else if value == 1 {
            Self::CrossThread
        } else {
            Self::SameThreadOnly
        }
    }

    #[inline(always)]
    pub(crate) const fn is_enabled(self) -> bool {
        !matches!(self, Self::Disabled)
    }

    #[inline(always)]
    pub(crate) const fn is_cross_thread_allowed(self) -> bool {
        matches!(self, Self::CrossThread)
    }
}

/// Maximum number of pages a queue may hold when reclaiming an abandoned page.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum PageReclaimLimit {
    /// No queue-length cap (`< 0`).
    Unlimited,
    /// Reclaim only while the target queue holds at most this many pages.
    Bounded(usize),
}

impl PageReclaimLimit {
    #[inline(always)]
    pub(crate) const fn from_raw(value: i64) -> Self {
        if value < 0 {
            Self::Unlimited
        } else {
            Self::Bounded(value as usize)
        }
    }
}

/// Number of used blocks in a page.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub(crate) struct UsedBlockCount(u16);

impl UsedBlockCount {
    #[inline(always)]
    pub(crate) const fn new(count: u16) -> Self {
        Self(count)
    }

    #[inline(always)]
    pub(crate) const fn get(self) -> u16 {
        self.0
    }

    #[inline(always)]
    pub(crate) const fn increment_wrapping(self) -> Self {
        Self(self.0.wrapping_add(1))
    }

    #[inline(always)]
    pub(crate) fn decrement(self) -> Self {
        crate::internal::alloc_debug_assert!(self.0 > 0);
        Self(self.0 - 1)
    }
}

/// Non-empty number of blocks owned by a page-homogeneous batch.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) struct BatchLen(NonZeroU16);

impl BatchLen {
    /// # Safety
    /// `value` must be non-zero.
    #[inline(always)]
    pub(crate) const unsafe fn new_unchecked(value: u16) -> Self {
        Self(unsafe { NonZeroU16::new_unchecked(value) })
    }

    #[inline(always)]
    pub(crate) const fn get(self) -> u16 {
        self.0.get()
    }
}

/// Number of reserved blocks in a page.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub(crate) struct ReservedBlockCount(u16);

impl ReservedBlockCount {
    #[inline(always)]
    pub(crate) const fn new(count: u16) -> Self {
        Self(count)
    }

    #[inline(always)]
    pub(crate) const fn get(self) -> u16 {
        self.0
    }

    #[inline(always)]
    pub(crate) const fn as_usize(self) -> usize {
        self.0 as usize
    }
}

/// Number of committed/available blocks in a page.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub(crate) struct PageCapacity(u16);

impl PageCapacity {
    #[inline(always)]
    pub(crate) const fn new(
        used: UsedBlockCount,
        capacity: u16,
        reserved: ReservedBlockCount,
    ) -> Option<Self> {
        if used.get() <= capacity && capacity <= reserved.get() {
            Some(Self(capacity))
        } else {
            None
        }
    }

    /// # Safety
    /// Caller must prove `used <= capacity <= reserved`.
    #[inline(always)]
    pub(crate) const unsafe fn new_unchecked(capacity: u16) -> Self {
        Self(capacity)
    }

    #[inline(always)]
    pub(crate) const fn get(self) -> u16 {
        self.0
    }

    #[inline(always)]
    pub(crate) const fn as_usize(self) -> usize {
        self.0 as usize
    }

    #[inline(always)]
    pub(crate) fn add(
        self,
        used: UsedBlockCount,
        extend: u16,
        reserved: ReservedBlockCount,
    ) -> Option<Self> {
        let capacity = self.0.checked_add(extend)?;
        Self::new(used, capacity, reserved)
    }
}

/// NUMA node affinity.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum NumaNode {
    /// Any NUMA node is acceptable.
    Any,
    /// Specific NUMA node index.
    Node(u32),
}

impl NumaNode {
    #[inline(always)]
    pub(crate) const fn is_any(self) -> bool {
        matches!(self, Self::Any)
    }

    #[inline(always)]
    pub(crate) const fn is_suitable_for(self, requested: Self) -> bool {
        match (self, requested) {
            (Self::Any, _) | (_, Self::Any) => true,
            (Self::Node(a), Self::Node(b)) => a == b,
        }
    }
}

/// OS page size. Always nonzero after OS memory configuration initialization.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub(crate) struct OsPageSize(NonZeroUsize);

impl OsPageSize {
    /// # Safety
    /// `size` must be nonzero.
    #[inline(always)]
    pub(crate) const unsafe fn new_unchecked(size: usize) -> Self {
        Self(unsafe { NonZeroUsize::new_unchecked(size) })
    }

    #[inline(always)]
    pub(crate) const fn get(self) -> usize {
        self.0.get()
    }
}

/// Top-level page-map index. Must be within `PAGE_MAP_MAX_COUNT`.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub(crate) struct PageMapIndex(usize);

impl PageMapIndex {
    #[inline(always)]
    pub(crate) const fn new(index: usize) -> Option<Self> {
        if index < crate::allocator::page_map::PAGE_MAP_MAX_COUNT {
            Some(Self(index))
        } else {
            None
        }
    }

    /// # Safety
    /// `index` must be less than `PAGE_MAP_MAX_COUNT`.
    #[inline(always)]
    pub(crate) const unsafe fn new_unchecked(index: usize) -> Self {
        Self(index)
    }

    #[inline(always)]
    pub(crate) const fn get(self) -> usize {
        self.0
    }
}

/// Submap index. Must be within `PAGE_MAP_SUB_COUNT`.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub(crate) struct PageMapSubIndex(usize);

impl PageMapSubIndex {
    #[inline(always)]
    pub(crate) const fn new(index: usize) -> Option<Self> {
        if index < crate::allocator::page_map::PAGE_MAP_SUB_COUNT {
            Some(Self(index))
        } else {
            None
        }
    }

    /// # Safety
    /// `index` must be less than `PAGE_MAP_SUB_COUNT`.
    #[inline(always)]
    pub(crate) const unsafe fn new_unchecked(index: usize) -> Self {
        Self(index)
    }

    #[inline(always)]
    pub(crate) const fn get(self) -> usize {
        self.0
    }
}

/// Bin index (0 … BIN_COUNT-1).
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub(crate) struct Bin(u16);

impl Bin {
    #[inline(always)]
    pub(crate) const fn new(index: u16) -> Option<Self> {
        if (index as usize) < crate::types::BIN_COUNT {
            Some(Self(index))
        } else {
            None
        }
    }
    /// # Safety
    /// `index` must be less than `BIN_COUNT`.
    #[inline(always)]
    pub(crate) const unsafe fn new_unchecked(index: u16) -> Self {
        Self(index)
    }
    #[inline(always)]
    pub(crate) const fn as_usize(self) -> usize {
        self.0 as usize
    }
}

/// Direct bin index (0 … PAGES_DIRECT-1).
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub(crate) struct DirectBin(u16);

impl DirectBin {
    /// # Safety
    /// `index` must be less than `PAGES_DIRECT`.
    #[inline(always)]
    pub(crate) const unsafe fn new_unchecked(index: u16) -> Self {
        Self(index)
    }
    #[inline(always)]
    pub(crate) const fn get(self) -> u16 {
        self.0
    }
    #[inline(always)]
    pub(crate) const fn as_usize(self) -> usize {
        self.0 as usize
    }
}

/// Slice count (non-zero for real arenas).
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub(crate) struct SliceCount(NonZeroU32);

impl SliceCount {
    /// Construct from a `usize` count. Returns `None` if zero or too large for `u32`.
    #[inline(always)]
    pub(crate) const fn from_usize(count: usize) -> Option<Self> {
        if count > u32::MAX as usize {
            None
        } else {
            match NonZeroU32::new(count as u32) {
                Some(nz) => Some(Self(nz)),
                None => None,
            }
        }
    }
    /// # Safety
    /// `count` must be non-zero.
    #[inline(always)]
    pub(crate) const unsafe fn new_unchecked(count: u32) -> Self {
        Self(unsafe { NonZeroU32::new_unchecked(count) })
    }
    #[inline(always)]
    pub(crate) const fn get(self) -> u32 {
        self.0.get()
    }
}

/// Arena index (0 … MAX_ARENAS-1).
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub(crate) struct ArenaIndex(u16);

impl ArenaIndex {
    #[inline(always)]
    pub(crate) const fn new(idx: u16) -> Option<Self> {
        if (idx as usize) < crate::types::MAX_ARENAS {
            Some(Self(idx))
        } else {
            None
        }
    }
    #[inline(always)]
    pub(crate) fn from_usize(idx: usize) -> Option<Self> {
        Self::new(u16::try_from(idx).ok()?)
    }
    /// # Safety
    /// `idx` must be less than `MAX_ARENAS`.
    #[inline(always)]
    pub(crate) const unsafe fn new_unchecked(idx: u16) -> Self {
        Self(idx)
    }
    #[inline(always)]
    pub(crate) const fn get(self) -> u16 {
        self.0
    }
    /// Iterate valid arena indices `0..count.min(MAX_ARENAS)`.
    #[inline]
    pub(crate) fn iter_up_to(count: usize) -> impl Iterator<Item = Self> {
        const { assert!(crate::types::MAX_ARENAS <= u16::MAX as usize) };
        crate::internal::alloc_debug_assert!(count <= crate::types::MAX_ARENAS);
        let limit = count.min(crate::types::MAX_ARENAS);
        (0..limit as u16).map(Self)
    }
}

#[cfg(test)]
mod tests;
