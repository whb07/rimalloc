//! DT-3 allocation layout types.

use crate::allocator::config::PADDING_SIZE;
use crate::allocator::page::PagePtr;
use crate::allocator::ptr::UserPtr;
use crate::allocator::scalar::{Alignment, EffectiveSize, PaddedSize, RequestedSize, UsableSize};
use crate::internal::alloc_debug_assert;

/// A live allocation paired with its known usable capacity in bytes (`0` if
/// deferred to page-map lookup, e.g. guarded blocks).
///
/// `Option<AllocatedBlock>` uses `NonNull` niche optimization so it fits in
/// two machine words (`rax:rdx` / `x0:x1`) with zero stack spill.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AllocatedBlock {
    pub(crate) ptr: core::ptr::NonNull<u8>,
    pub(crate) usable: usize,
}

const _: () =
    assert!(core::mem::size_of::<Option<AllocatedBlock>>() == 2 * core::mem::size_of::<usize>());

impl AllocatedBlock {
    #[inline(always)]
    pub(crate) const fn new(ptr: core::ptr::NonNull<u8>, usable: usize) -> Self {
        Self { ptr, usable }
    }

    #[inline(always)]
    pub(crate) const fn as_ptr(self) -> *mut u8 {
        self.ptr.as_ptr()
    }

    #[inline(always)]
    pub(crate) const fn as_c_void(self) -> *mut core::ffi::c_void {
        self.ptr.as_ptr().cast()
    }
}

/// Outcome of an internal reallocation operation, carrying usable capacities
/// by value without `*mut usize` out-parameters.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ReallocOutcome {
    /// Kept the existing allocation in place (no copy or free performed).
    InPlace { block: AllocatedBlock },
    /// Allocated a new block (fresh from null, or moved from an old block with
    /// `old_usable` prior usable bytes).
    Moved {
        block: AllocatedBlock,
        old_usable: usize,
    },
}

impl ReallocOutcome {
    #[inline(always)]
    pub(crate) const fn block(self) -> AllocatedBlock {
        match self {
            Self::InPlace { block } | Self::Moved { block, .. } => block,
        }
    }

    #[inline(always)]
    pub(crate) const fn as_ptr(self) -> *mut u8 {
        self.block().as_ptr()
    }

    #[inline(always)]
    pub(crate) const fn as_c_void(self) -> *mut core::ffi::c_void {
        self.block().as_c_void()
    }
}

/// Represents an explicit zeroing request.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Zeroed {
    No,
    Yes,
}

impl Zeroed {
    #[inline(always)]
    pub(crate) const fn from_bool(value: bool) -> Self {
        if value { Self::Yes } else { Self::No }
    }

    #[inline(always)]
    pub(crate) const fn as_bool(self) -> bool {
        matches!(self, Self::Yes)
    }
}

/// Policy for handling a reallocation that fits inside the existing block.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ShrinkPolicy {
    /// Relocate to a smaller size class when the new size drops below half of
    /// the current usable capacity.
    MayShrink,
    /// Keep the existing block in place whenever the new size fits.
    KeepInPlace,
}

/// Internal errors when creating allocator layout structures.
///
/// This is intentionally separate from the public safe facade's
/// `crate::safe::AllocError`: internal allocation paths need compact enum
/// reasons, while the safe API exposes a single opaque allocation error.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum LayoutError {
    SizeOverflow,
    AlignmentInvalid,
    AlignmentOverflow,
}

/// Standard verified allocation layout request.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LayoutRequest {
    requested: RequestedSize,
    effective: EffectiveSize,
    padded: PaddedSize,
    alignment: Option<Alignment>,
    zeroed: Zeroed,
}

impl LayoutRequest {
    #[inline(always)]
    pub(crate) fn malloc(size: usize) -> Result<Self, LayoutError> {
        let requested = RequestedSize::new(size);
        // Mimalloc normalizes zero-size C allocation requests to the minimum
        // word-sized allocation before choosing a size class. Keep the original
        // requested size for API-visible accounting, but never build a zero
        // `PaddedSize`.
        let eff_size = requested.effective_size();
        let effective = unsafe { EffectiveSize::new_unchecked(eff_size) };
        let padded = RequestedSize::new(effective.get())
            .checked_padded()
            .map_err(|_| LayoutError::SizeOverflow)?;
        Ok(Self {
            requested,
            effective,
            padded,
            alignment: None,
            zeroed: Zeroed::No,
        })
    }

    #[inline(always)]
    pub(crate) fn zalloc(size: usize) -> Result<Self, LayoutError> {
        let mut req = Self::malloc(size)?;
        req.zeroed = Zeroed::Yes;
        Ok(req)
    }

    /// The same request without zeroing.
    #[inline(always)]
    pub(crate) fn unzeroed(mut self) -> Self {
        self.zeroed = Zeroed::No;
        self
    }

    #[inline(always)]
    fn optional_alignment_from_raw(alignment: usize) -> Result<Option<Alignment>, LayoutError> {
        if alignment == 0 {
            return Ok(None);
        }
        Alignment::new(alignment)
            .map(Some)
            .ok_or(LayoutError::AlignmentInvalid)
    }

    #[inline]
    pub(crate) fn aligned_at(
        size: usize,
        alignment: usize,
        offset: usize,
        zeroed: Zeroed,
    ) -> Result<Self, LayoutError> {
        let alignment = Self::optional_alignment_from_raw(alignment)?;
        let align_raw = alignment.map_or(0, Alignment::get);
        // Basic overflow check for the `aligned_at` calculation
        if size.checked_add(offset).is_none() || size.checked_add(align_raw).is_none() {
            return Err(LayoutError::AlignmentOverflow);
        }

        let mut req = Self::malloc(size)?;
        req.alignment = alignment;
        req.zeroed = zeroed;
        Ok(req)
    }

    /// Construct a layout from a size that already includes mimalloc padding.
    ///
    /// # Safety
    /// `padded` must be the result of adding `PADDING_SIZE` to the logical
    /// requested size for this allocation path.
    #[inline(always)]
    pub(crate) unsafe fn from_padded_unchecked(padded: PaddedSize, zeroed: Zeroed) -> Self {
        alloc_debug_assert!(
            padded.get().checked_sub(PADDING_SIZE).is_some(),
            "padded allocation size must include padding"
        );
        let requested_size = padded.get().wrapping_sub(PADDING_SIZE);
        let effective_size = RequestedSize::new(requested_size).effective_size();
        Self {
            requested: RequestedSize::new(requested_size),
            effective: unsafe { EffectiveSize::new_unchecked(effective_size) },
            padded,
            alignment: None,
            zeroed,
        }
    }

    #[inline(always)]
    pub(crate) fn requested(self) -> RequestedSize {
        self.requested
    }
    /// The padded size (`requested + PADDING_SIZE`), computed once at
    /// construction via `RequestedSize::checked_padded`. Lower layers that need
    /// the padded size should read this instead of re-adding `PADDING_SIZE`.
    #[inline(always)]
    pub(crate) fn padded(self) -> PaddedSize {
        self.padded
    }
    /// The effective size after mimalloc's zero-size normalization (never zero).
    #[inline(always)]
    pub(crate) fn effective(self) -> EffectiveSize {
        self.effective
    }
    #[inline(always)]
    pub(crate) fn zeroed(self) -> Zeroed {
        self.zeroed
    }
    #[inline(always)]
    pub(crate) fn alignment(self) -> Option<Alignment> {
        self.alignment
    }
}

#[derive(Clone, Copy)]
pub(crate) struct OldAllocation {
    ptr: UserPtr,
    usable: UsableSize,
    page: PagePtr,
}

impl OldAllocation {
    /// Constructs an old allocation after pointer validation has proven the
    /// user pointer and page belong together.
    ///
    /// # Safety
    /// `ptr` and `page` must come from the same successful
    /// `PointerLookup::Valid` result.
    pub(crate) unsafe fn from_validated_parts(
        ptr: UserPtr,
        usable: UsableSize,
        page: PagePtr,
    ) -> Self {
        Self { ptr, usable, page }
    }

    pub(crate) fn ptr(self) -> UserPtr {
        self.ptr
    }

    pub(crate) fn usable(self) -> UsableSize {
        self.usable
    }

    pub(crate) fn page(self) -> PagePtr {
        self.page
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internal_layout_error_is_distinct_from_public_safe_error() {
        assert_ne!(
            core::any::TypeId::of::<LayoutError>(),
            core::any::TypeId::of::<crate::safe::AllocError>()
        );
    }

    #[test]
    fn malloc_layout_preserves_requested_and_normalizes_effective_size() {
        let zero = LayoutRequest::malloc(0).expect("zero-size malloc layout");
        assert_eq!(zero.requested().get(), 0);
        assert_eq!(zero.effective().get(), RequestedSize::MIN_ZERO_SIZE);
        assert_eq!(
            zero.padded().get(),
            PADDING_SIZE + RequestedSize::MIN_ZERO_SIZE
        );
        assert_eq!(zero.zeroed(), Zeroed::No);

        let nonzero = LayoutRequest::malloc(17).expect("malloc layout");
        assert_eq!(nonzero.requested().get(), 17);
        assert_eq!(nonzero.effective().get(), 17);
        assert!(nonzero.padded().get() >= 17);
    }

    #[test]
    fn zeroing_and_alignment_flags_are_explicit() {
        assert_eq!(core::mem::size_of::<Zeroed>(), core::mem::size_of::<bool>());
        assert_eq!(Zeroed::from_bool(false), Zeroed::No);
        assert_eq!(Zeroed::from_bool(true), Zeroed::Yes);
        assert!(!Zeroed::No.as_bool());
        assert!(Zeroed::Yes.as_bool());

        let zalloc = LayoutRequest::zalloc(8).expect("zalloc layout");
        assert_eq!(zalloc.zeroed(), Zeroed::Yes);

        let aligned = LayoutRequest::aligned_at(8, 64, 0, Zeroed::No).expect("aligned layout");
        assert_eq!(aligned.alignment().map(Alignment::get), Some(64));

        assert_eq!(
            LayoutRequest::aligned_at(8, 24, 0, Zeroed::No).err(),
            Some(LayoutError::AlignmentInvalid)
        );
    }
}
