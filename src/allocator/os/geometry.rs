//! Pure checked OS page-alignment, page-range, and backing-range geometry.

use core::ffi::c_void;
use core::ptr::NonNull;

use crate::pal::OsMemConfig;
use crate::types::{CommittedBytes, OsMemId, OsPageSize, ReservedBytes, ptr_exposed_addr};

/// A checked power-of-two OS allocation alignment normalized to whole pages.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct OsAlignment(usize);

impl OsAlignment {
    #[inline]
    pub(super) fn normalized(requested: usize, page_size: OsPageSize) -> Option<Self> {
        let page_size = page_size.get();
        let remainder = requested % page_size;
        let normalized = if remainder == 0 {
            requested
        } else {
            requested.checked_add(page_size - remainder)?
        };
        if normalized < page_size || !normalized.is_power_of_two() {
            return None;
        }
        Some(Self(normalized))
    }

    #[inline]
    pub(super) fn from_page_multiple(requested: usize, page_size: OsPageSize) -> Option<Self> {
        if !requested.is_multiple_of(page_size.get()) {
            return None;
        }
        Self::normalized(requested, page_size)
    }

    #[inline]
    pub(super) fn get(self) -> usize {
        self.0
    }

    #[inline]
    pub(super) fn align_up(self, value: usize) -> Option<usize> {
        let mask = self.0 - 1;
        value.checked_add(mask).map(|sum| sum & !mask)
    }

    #[inline]
    pub(super) fn overreserve(self, size: usize) -> Option<usize> {
        let total = size.checked_add(self.0)?;
        (total < usize::MAX).then_some(total)
    }
}

/// A nonempty, page-aligned exposed-address interval.
///
/// This is geometry only: it does not prove backing allocation coverage, provenance,
/// ownership, liveness, or that the interval may be accessed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct OsPageRange {
    start: NonNull<c_void>,
    size: ReservedBytes,
}

impl OsPageRange {
    #[inline]
    pub(super) fn covering(
        addr: *mut c_void,
        size: ReservedBytes,
        page_size: OsPageSize,
    ) -> Option<Self> {
        if size.get() == 0 {
            return None;
        }
        let start = NonNull::new(addr)?;
        let address = ptr_exposed_addr(addr);
        let end = address.checked_add(size.get())?;
        let alignment = page_size.get();
        let aligned_start = address - (address % alignment);
        let remainder = end % alignment;
        let aligned_end = if remainder == 0 {
            end
        } else {
            end.checked_add(alignment - remainder)?
        };
        Self::from_bounds(start, aligned_start, aligned_end)
    }

    #[inline]
    pub(super) fn contained(
        addr: *mut c_void,
        size: ReservedBytes,
        page_size: OsPageSize,
    ) -> Option<Self> {
        if size.get() == 0 {
            return None;
        }
        let start = NonNull::new(addr)?;
        let address = ptr_exposed_addr(addr);
        let end = address.checked_add(size.get())?;
        let alignment = page_size.get();
        let remainder = address % alignment;
        let aligned_start = if remainder == 0 {
            address
        } else {
            address.checked_add(alignment - remainder)?
        };
        let aligned_end = end - (end % alignment);
        Self::from_bounds(start, aligned_start, aligned_end)
    }

    #[inline]
    fn from_bounds(
        start: NonNull<c_void>,
        aligned_start: usize,
        aligned_end: usize,
    ) -> Option<Self> {
        let size = aligned_end.checked_sub(aligned_start)?;
        if size == 0 {
            return None;
        }
        let aligned = start.as_ptr().map_addr(|_| aligned_start);
        Some(Self {
            start: NonNull::new(aligned)?,
            size: ReservedBytes::new(size),
        })
    }

    #[inline]
    pub(super) fn start(self) -> *mut c_void {
        self.start.as_ptr()
    }

    #[inline]
    pub(super) fn start_non_null(self) -> NonNull<u8> {
        self.start.cast::<u8>()
    }

    #[inline]
    pub(super) fn size(self) -> ReservedBytes {
        self.size
    }
}

/// A validated OS allocation backing range and its primitive-free dispatch plan.
///
/// This is geometry only and does not prove allocation ownership or liveness.
pub(super) struct OsFreeBackingRange {
    pub(super) memid: OsMemId,
    pub(super) committed: CommittedBytes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OsCommitChargeMode {
    /// Only the page-aligned `usable` subrange remains charged as committed
    /// (virtual-reserve or partial-free backends).
    UsableSubrange,
    /// The full `backing_size` (`over_size`) was committed up front and could
    /// not be partially unmapped (`!has_partial_free && !has_virtual_reserve`).
    FullBacking,
}

impl OsCommitChargeMode {
    #[inline]
    pub(super) fn from_config(cfg: &OsMemConfig) -> Self {
        if cfg.has_partial_free || cfg.has_virtual_reserve {
            Self::UsableSubrange
        } else {
            Self::FullBacking
        }
    }
}

impl OsFreeBackingRange {
    /// `legacy_normalized_usable_size` must equal `_mi_os_good_alloc_size(usable_size)`
    /// when `os.size` is zero; it is ignored otherwise.
    #[inline]
    #[cfg(test)]
    pub(super) fn from_usable(
        usable: Option<NonNull<c_void>>,
        usable_size: ReservedBytes,
        os: OsMemId,
        legacy_normalized_usable_size: ReservedBytes,
        still_committed: bool,
        page_size: OsPageSize,
    ) -> Option<Self> {
        Self::from_usable_with_mode(
            usable,
            usable_size,
            os,
            legacy_normalized_usable_size,
            still_committed,
            page_size,
            OsCommitChargeMode::UsableSubrange,
        )
    }

    #[inline]
    pub(super) fn from_usable_with_mode(
        usable: Option<NonNull<c_void>>,
        usable_size: ReservedBytes,
        os: OsMemId,
        legacy_normalized_usable_size: ReservedBytes,
        still_committed: bool,
        page_size: OsPageSize,
        charge_mode: OsCommitChargeMode,
    ) -> Option<Self> {
        let usable = usable?;
        let base = os.base?;
        let base_address = ptr_exposed_addr(base.as_ptr());
        let usable_address = ptr_exposed_addr(usable.as_ptr());
        let offset = usable_address.checked_sub(base_address)?;

        if !base_address.is_multiple_of(page_size.get()) {
            return None;
        }

        let declared_size = os.size.get();
        let initial_size = if declared_size == 0 {
            legacy_normalized_usable_size.get()
        } else {
            declared_size
        };
        let backing_size = if declared_size == 0 {
            initial_size.checked_add(offset)?
        } else {
            initial_size
        };
        if !backing_size.is_multiple_of(page_size.get()) {
            return None;
        }
        let usable_end = offset.checked_add(usable_size.get())?;
        if usable_end > backing_size {
            return None;
        }
        let committed = if !still_committed {
            0
        } else if declared_size == 0 {
            initial_size.checked_sub(offset)?
        } else {
            match charge_mode {
                OsCommitChargeMode::UsableSubrange => {
                    let aligned_start = crate::internal::_mi_align_down(offset, page_size.get());
                    let aligned_end = crate::internal::_mi_align_up(usable_end, page_size.get());
                    if aligned_end > backing_size {
                        return None;
                    }
                    aligned_end.checked_sub(aligned_start)?
                }
                OsCommitChargeMode::FullBacking => backing_size,
            }
        };

        let size = ReservedBytes::new(backing_size);
        Some(Self {
            memid: OsMemId {
                base: Some(base),
                size,
                initially_committed: os.initially_committed,
                initially_zero: os.initially_zero,
                pinned: os.pinned,
            },
            committed: CommittedBytes::new(committed),
        })
    }
}
