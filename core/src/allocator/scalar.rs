//! Scalar domain wrappers for allocator sizes, counts, indexes, and bins.
//!
//! These crate-private newtypes are zero-cost layout boundaries: checked
//! constructors validate raw inputs, while unchecked constructors are reserved
//! for call sites that have already proved the scalar domain.

use core::num::{NonZeroU16, NonZeroU32, NonZeroUsize};
use core::sync::atomic::{AtomicI64, Ordering};

use crate::allocator::config::{
    BIN_COUNT, BIN_FULL, BIN_HUGE, MAX_ARENAS, PADDING_SIZE, PAGE_MAP_MAX_COUNT, PAGE_MAP_SUB_COUNT,
};
use crate::internal::alloc_debug_assert;

/// Domain-specific error for allocation size overflows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum AllocSizeError {
    Overflow,
}

/// Severity/category for internal allocator diagnostic error messages. The probe `pal::probe::error`
/// passes on the numbers, so scripts rely on them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DiagnosticError {
    /// Memory corruption, double-free, or broken invariant (aborts in debug/secure).
    Corruption = 0,
    /// Invalid caller pointer or argument.
    InvalidInput = 1,
    /// Allocation size or alignment overflow.
    Overflow = 2,
    /// Out of memory.
    OutOfMemory = 3,
    /// Recoverable diagnostic condition (e.g. double-free skip, arena mismatch).
    Recoverable = 4,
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
    pub(crate) const fn effective(self) -> EffectiveSize {
        const MIN_ZERO: NonZeroUsize = NonZeroUsize::new(RequestedSize::MIN_ZERO_SIZE).unwrap();
        match NonZeroUsize::new(self.0) {
            Some(nz) => EffectiveSize(nz),
            None => EffectiveSize(MIN_ZERO),
        }
    }
    #[inline]
    pub(crate) fn checked_padded(self) -> Result<PaddedSize, AllocSizeError> {
        self.0
            .checked_add(PADDING_SIZE)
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
        alloc_debug_assert!(
            matches!(
                self.0.checked_add(PADDING_SIZE),
                Some(sum) if sum > 0
            ),
            "requested size + padding must be non-zero and not overflow"
        );
        unsafe { PaddedSize::new_unchecked(self.0.wrapping_add(PADDING_SIZE)) }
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
    pub const fn get(self) -> usize {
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
    pub const fn get(self) -> usize {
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
pub struct BlockSize(NonZeroUsize);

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
    pub const fn get(self) -> usize {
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
        alloc_debug_assert!(
            self.get().checked_sub(PADDING_SIZE).is_some(),
            "Block size must be at least as large as padding size"
        );
        UsableSize(self.get().wrapping_sub(PADDING_SIZE))
    }
}

/// Alignment requirement (power of two, non-zero).
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct Alignment(NonZeroUsize);

impl Alignment {
    /// Safely creates an `Alignment`, verifying it is a non-zero power of two.
    #[inline(always)]
    pub fn new(align: usize) -> Option<Self> {
        NonZeroUsize::new(align)
            .filter(|nz| nz.is_power_of_two())
            .map(Self)
    }
    #[inline(always)]
    pub const fn get(self) -> usize {
        self.0.get()
    }
}

/// An alignment too large to reach by over-allocating within a page (above
/// `PAGE_MAX_OVERALLOC_ALIGN`): a block with it gets a singleton page whose
/// backing the OS aligns.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct HugeAlignment(Alignment);

impl HugeAlignment {
    #[inline(always)]
    pub(crate) fn new(alignment: Alignment) -> Option<Self> {
        (alignment.get() > crate::allocator::config::PAGE_MAX_OVERALLOC_ALIGN)
            .then_some(Self(alignment))
    }

    #[inline(always)]
    pub(crate) const fn get(self) -> Alignment {
        self.0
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
    pub const fn get(self) -> usize {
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

/// Decoded full-page retention policy derived from `page_full_retain`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum FullPagePolicy {
    /// Keep all full pages on the owner's full queue without abandoning (`-1`).
    KeepAll,
    /// Retain up to `n` full pages in the normal queue before moving them to
    /// the full queue / abandoning (`0..=32`).
    AbandonAfter(u8),
}

impl FullPagePolicy {
    pub(crate) const ABANDON_IMMEDIATELY: Self = Self::AbandonAfter(0);

    #[inline(always)]
    pub(crate) const fn from_raw(raw: i64) -> Self {
        if raw < 0 {
            Self::KeepAll
        } else if raw > 32 {
            Self::AbandonAfter(32)
        } else {
            Self::AbandonAfter(raw as u8)
        }
    }

    #[inline(always)]
    pub(crate) const fn allows_abandon(self) -> bool {
        !matches!(self, Self::KeepAll)
    }

    #[inline(always)]
    pub(crate) const fn for_thread_pool(self) -> Self {
        match self {
            Self::KeepAll => Self::KeepAll,
            Self::AbandonAfter(n) => Self::AbandonAfter(n / 4),
        }
    }
}

/// Stored 8-byte representation of [`FullPagePolicy`] inside `ThreadHeap`.
///
/// Keeps `ThreadHeap`'s cache-line layout and `PAGES_FREE_DIRECT_OFFSET == 0xf8`
/// intact while confining the `-1` sentinel encoding to this wrapper.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct PageFullRetain(i64);

impl PageFullRetain {
    pub(crate) const NONE: Self = Self::from_policy(FullPagePolicy::ABANDON_IMMEDIATELY);

    #[inline(always)]
    pub(crate) const fn from_policy(policy: FullPagePolicy) -> Self {
        match policy {
            FullPagePolicy::KeepAll => Self(-1),
            FullPagePolicy::AbandonAfter(n) => Self(n as i64),
        }
    }

    #[inline(always)]
    pub(crate) const fn policy(self) -> FullPagePolicy {
        FullPagePolicy::from_raw(self.0)
    }

    #[inline(always)]
    pub(crate) const fn count(self) -> usize {
        if self.0 > 0 { self.0 as usize } else { 0 }
    }

    #[inline(always)]
    pub(crate) const fn for_thread_pool(self) -> Self {
        Self::from_policy(self.policy().for_thread_pool())
    }
}

/// Configured arena purge delay mode derived from `PurgeDelay` option values.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum PurgeDelay {
    /// Purging is disabled (`< 0`).
    Disabled,
    /// Purge immediately on slice free (`== 0`).
    Immediate,
    /// Delay purging by the given positive number of milliseconds (`> 0`).
    DelayedMs(i64),
}

impl PurgeDelay {
    #[inline(always)]
    pub(crate) const fn from_raw(delay_ms: i64) -> Self {
        if delay_ms < 0 {
            Self::Disabled
        } else if delay_ms == 0 {
            Self::Immediate
        } else {
            Self::DelayedMs(delay_ms)
        }
    }
}

/// Whether a newly reserved arena is committed up front (`arena_eager_commit`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ArenaEagerCommit {
    /// Never commit up front (`0`, and any value other than `1` or `2`).
    Never,
    /// Always commit up front (`1`).
    Always,
    /// Commit up front only where it costs nothing (`2`, the default).
    Auto,
}

impl ArenaEagerCommit {
    #[inline(always)]
    pub(crate) const fn from_raw(value: i64) -> Self {
        match value {
            1 => Self::Always,
            2 => Self::Auto,
            _ => Self::Never,
        }
    }

    /// `free_commit` says whether committing costs nothing here (the OS
    /// overcommits or large OS pages are allowed); it runs only for `Auto`.
    #[inline(always)]
    pub fn is_enabled(self, free_commit: impl FnOnce() -> bool) -> bool {
        match self {
            Self::Never => false,
            Self::Always => true,
            Self::Auto => free_commit(),
        }
    }
}

/// Whether fresh regular pages are committed on demand (`page_commit_on_demand`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum PageCommitOnDemand {
    /// Commit every fresh page up front (`0`).
    Never,
    /// Commit on demand (`1`, and any value other than `0` or `2`).
    Always,
    /// Commit on demand unless the OS overcommits (`2`).
    UnlessOvercommit,
}

impl PageCommitOnDemand {
    #[inline(always)]
    pub(crate) const fn from_raw(value: i64) -> Self {
        match value {
            0 => Self::Never,
            2 => Self::UnlessOvercommit,
            _ => Self::Always,
        }
    }

    #[inline(always)]
    pub(crate) const fn commits_up_front(self, has_overcommit: bool) -> bool {
        match self {
            Self::Never => true,
            Self::Always => false,
            Self::UnlessOvercommit => has_overcommit,
        }
    }
}

/// Transparent huge page use (`allow_thp`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ThpPolicy {
    /// No transparent huge pages (`0`).
    Off,
    /// Transparent huge pages allowed (any nonzero value other than `2`).
    On,
    /// Allowed, and purges are no smaller than a huge page (`2`).
    OnWithHugePagePurge,
}

impl ThpPolicy {
    #[inline(always)]
    pub(crate) const fn from_raw(value: i64) -> Self {
        match value {
            0 => Self::Off,
            2 => Self::OnWithHugePagePurge,
            _ => Self::On,
        }
    }

    #[inline(always)]
    pub(crate) const fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }
}

/// Decoded state of an arena or subprocess purge deadline.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum PurgeExpire {
    /// No purge currently scheduled (`0`).
    Unscheduled,
    /// Scheduled purge expires at monotonic timestamp `ms`.
    At(i64),
    /// Clockless deferred purge (`i64::MAX`); drains only on forced collection.
    Deferred,
}

impl PurgeExpire {
    /// Sentinel deadline that is immediately due for any non-negative monotonic
    /// clock reading (including `now == 0` and clockless backends), while
    /// staying distinct from `Unscheduled` (`0`) and `Deferred` (`i64::MAX`).
    pub(crate) const DUE_NOW: Self = Self::At(-1);

    #[inline(always)]
    pub(crate) const fn from_raw(raw: i64) -> Self {
        match raw {
            0 => Self::Unscheduled,
            i64::MAX => Self::Deferred,
            ms => Self::At(ms),
        }
    }

    #[inline(always)]
    pub(crate) const fn into_raw(self) -> i64 {
        match self {
            Self::Unscheduled => 0,
            Self::At(ms) => ms,
            Self::Deferred => i64::MAX,
        }
    }

    /// Clamps an unsigned monotonic millisecond reading to the non-negative
    /// `i64` domain (`0..=i64::MAX`) used by purge deadlines.
    #[inline(always)]
    pub(crate) const fn clamp_clock_ms(ms: u64) -> i64 {
        if ms > i64::MAX as u64 {
            i64::MAX
        } else {
            ms as i64
        }
    }

    #[inline(always)]
    pub(crate) const fn schedule(now: Option<u64>, delay_ms: i64) -> Self {
        match now {
            Some(now) => {
                let raw = Self::clamp_clock_ms(now).saturating_add(delay_ms);
                // Keep finite scheduled deadlines distinct from `0` (`Unscheduled`);
                // saturation at `i64::MAX` maps to `Deferred`.
                Self::from_raw(if raw <= 0 { 1 } else { raw })
            }
            None => Self::Deferred,
        }
    }

    #[inline(always)]
    pub(crate) const fn is_pending_at(self, now: i64) -> bool {
        match self {
            Self::Unscheduled => false,
            Self::At(ms) => ms > now,
            Self::Deferred => now < i64::MAX,
        }
    }

    #[inline(always)]
    pub(crate) const fn is_due_at(self, now: i64) -> bool {
        match self {
            Self::Unscheduled => false,
            Self::At(ms) => ms <= now,
            Self::Deferred => now == i64::MAX,
        }
    }

    /// Returns the earlier of two deadlines, treating `Unscheduled` as absent.
    #[inline(always)]
    pub(crate) const fn min_scheduled(self, other: Self) -> Self {
        match (self, other) {
            (Self::Unscheduled, x) | (x, Self::Unscheduled) => x,
            (a, b) => {
                if a.into_raw() <= b.into_raw() {
                    a
                } else {
                    b
                }
            }
        }
    }

    /// Returns the later of two deadlines, treating `Unscheduled` as absent.
    #[inline(always)]
    pub(crate) const fn max_scheduled(self, other: Self) -> Self {
        match (self, other) {
            (Self::Unscheduled, x) | (x, Self::Unscheduled) => x,
            (a, b) => {
                if a.into_raw() >= b.into_raw() {
                    a
                } else {
                    b
                }
            }
        }
    }
}

/// Atomic storage for an arena or subprocess [`PurgeExpire`] deadline.
#[repr(transparent)]
pub(crate) struct AtomicPurgeExpire(AtomicI64);

impl AtomicPurgeExpire {
    pub(crate) const fn unscheduled() -> Self {
        Self(AtomicI64::new(0))
    }

    #[inline(always)]
    pub(crate) fn load(&self, ordering: Ordering) -> PurgeExpire {
        PurgeExpire::from_raw(self.0.load(ordering))
    }

    /// Resets this cell to `Unscheduled` during non-concurrent initialization
    /// (or tests). Concurrent purge paths must use [`Self::take`] paired with a
    /// `SeqCst` handshake fence so concurrent schedules/tightenings are never lost.
    #[inline(always)]
    pub(crate) fn clear(&self, ordering: Ordering) {
        self.0.store(0, ordering);
    }

    /// Atomically clears this cell to `Unscheduled` via an `AcqRel` RMW so the
    /// clear chains cleanly in modification order after any concurrent
    /// `try_schedule`, `arm`, or `try_tighten`.
    #[inline(always)]
    pub(crate) fn take(&self) -> PurgeExpire {
        PurgeExpire::from_raw(self.0.swap(0, Ordering::AcqRel))
    }

    #[inline(always)]
    pub(crate) fn try_schedule(&self, deadline: PurgeExpire) -> bool {
        self.0
            .compare_exchange(0, deadline.into_raw(), Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    #[inline]
    fn update_if(&self, pred: impl Fn(i64) -> bool, target_raw: i64) -> bool {
        let mut cur = self.0.load(Ordering::Acquire);
        while pred(cur) {
            match self
                .0
                .compare_exchange_weak(cur, target_raw, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                Err(observed) => cur = observed,
            }
        }
        false
    }

    /// Ensures this cell is scheduled no later than `deadline`:
    /// - `Unscheduled` is a no-op.
    /// - `Deferred` transitions only `Unscheduled -> Deferred`.
    /// - `At(ms)` (including `DUE_NOW`) transitions `Unscheduled -> At(ms)`
    ///   or tightens any strictly later `At(cur)` / `Deferred` to `At(ms)`.
    ///
    /// Fast path: when already armed with an earlier or equal deadline, performs
    /// a single acquire load and no read-modify-write.
    #[inline]
    pub(crate) fn arm(&self, deadline: PurgeExpire) -> bool {
        if deadline == PurgeExpire::Unscheduled {
            return false;
        }
        let target_raw = deadline.into_raw();
        self.update_if(|cur| cur == 0 || cur > target_raw, target_raw)
    }

    /// Tightens an already-scheduled deadline (`At` or `Deferred`) to `target`
    /// when `target` is strictly earlier. Never overwrites `Unscheduled`.
    #[inline]
    pub(crate) fn try_tighten(&self, target: PurgeExpire) -> bool {
        let PurgeExpire::At(target_raw) = target else {
            return false;
        };
        // Never resurrect an `Unscheduled` (`0`) slot, and only tighten when
        // `target_raw` is strictly earlier than `cur` (`-1` `DUE_NOW` <
        // `1..i64::MAX` `At` < `i64::MAX` `Deferred`).
        self.update_if(|cur| cur != 0 && cur > target_raw, target_raw)
    }
}

/// Number of used blocks in a page.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct UsedBlockCount(u16);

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
        alloc_debug_assert!(self.0 > 0);
        Self(self.0 - 1)
    }
}

/// Non-empty number of blocks owned by a page-homogeneous batch.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct BatchLen(NonZeroU16);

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
pub struct PageCapacity(u16);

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

/// NUMA node affinity. The representation is fixed for `benchmarks/heapview.py`: a tag, then the node.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[repr(u8)]
pub enum NumaNode {
    /// Any NUMA node is acceptable.
    Any,
    /// Specific NUMA node index (`0..u8::MAX`).
    Node(u8),
}

impl NumaNode {
    #[inline(always)]
    pub(crate) const fn is_any(self) -> bool {
        matches!(self, Self::Any)
    }

    #[inline(always)]
    pub(crate) const fn node(self) -> Option<u8> {
        match self {
            Self::Any => None,
            Self::Node(n) => Some(n),
        }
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
    pub const fn get(self) -> usize {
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
        if index < PAGE_MAP_MAX_COUNT {
            Some(Self(index))
        } else {
            None
        }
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
        if index < PAGE_MAP_SUB_COUNT {
            Some(Self(index))
        } else {
            None
        }
    }

    /// # Safety
    /// `index` must be less than `PAGE_MAP_SUB_COUNT`.
    #[inline(always)]
    pub const unsafe fn new_unchecked(index: usize) -> Self {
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
    pub(crate) const HUGE: Self = Self(BIN_HUGE as u16);
    pub(crate) const FULL: Self = Self(BIN_FULL as u16);

    #[inline(always)]
    pub(crate) const fn new(index: u16) -> Option<Self> {
        if (index as usize) < BIN_COUNT {
            Some(Self(index))
        } else {
            None
        }
    }
    /// # Safety
    /// `index` must be less than `BIN_COUNT`.
    #[inline(always)]
    pub const unsafe fn new_unchecked(index: u16) -> Self {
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
pub struct DirectBin(u16);

impl DirectBin {
    /// # Safety
    /// `index` must be less than `PAGES_DIRECT`.
    #[inline(always)]
    pub const unsafe fn new_unchecked(index: u16) -> Self {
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
        if (idx as usize) < MAX_ARENAS {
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
        const { assert!(MAX_ARENAS <= u16::MAX as usize) };
        alloc_debug_assert!(count <= MAX_ARENAS);
        let limit = count.min(MAX_ARENAS);
        (0..limit as u16).map(Self)
    }
}

#[cfg(test)]
mod tests;
