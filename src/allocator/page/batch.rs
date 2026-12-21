//! Linear ownership values for detached, page-homogeneous block chains.

#[cfg(feature = "bench-diagnostics")]
use crate::allocator::bench_diagnostics;
use crate::allocator::block::{AvailableFreeList, BlockPtr, LocalFreeList};
use crate::allocator::page::{PageBlockLayout, PageFreeListOwner, PagePtr};
use crate::allocator::page_map;
use crate::allocator::scalar::{BatchLen, PageCapacity, UsedBlockCount};
use crate::internal::alloc_debug_assert;
use crate::pal::Pal;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BatchValidationError {
    TooLong {
        observed_at_least: usize,
        capacity: PageCapacity,
    },
    ExceedsUsed {
        len: BatchLen,
        used: UsedBlockCount,
    },
    DifferentPage,
    InvalidLink,
}

#[derive(Debug)]
struct BatchCore {
    page: PagePtr,
    head: BlockPtr,
    tail: BlockPtr,
    len: BatchLen,
}

#[derive(Debug)]
#[must_use = "remote free batches must be collected or republished"]
pub(crate) struct RemoteFreeBatch(BatchCore);

#[derive(Debug)]
#[must_use = "local free batches must be returned to page availability"]
pub(crate) struct LocalFreeBatch(BatchCore);

const VALIDATE_BATCH_BLOCKS: bool = cfg!(any(
    debug_assertions,
    feature = "secure",
    feature = "bench-diagnostics"
));

#[inline]
unsafe fn classify_foreign_link<P: Pal>(page: PagePtr, block: BlockPtr) -> BatchValidationError {
    // Corrupted links may point to arbitrary or unmapped addresses, so never use
    // `page_map::lookup` (which asserts heap-region membership in debug builds and
    // uses unchecked relaxed loads in release builds).
    let owner = unsafe { page_map::lookup_registered::<P, _>(block.as_ptr()) };
    if owner.is_some_and(|owner| owner != page) {
        BatchValidationError::DifferentPage
    } else {
        BatchValidationError::InvalidLink
    }
}

#[inline]
unsafe fn scan_detached_chain_impl<P: Pal, const VALIDATE_BLOCKS: bool>(
    page: PagePtr,
    head: BlockPtr,
    capacity: PageCapacity,
) -> Result<BatchCore, BatchValidationError> {
    if capacity.get() == 0 {
        return Err(BatchValidationError::TooLong {
            observed_at_least: 1,
            capacity,
        });
    }

    let validated_range = if VALIDATE_BLOCKS {
        // SAFETY: the caller supplies initialized, stable page geometry and
        // block backing for the duration of this uniquely detached chain scan.
        let Some(layout) = (unsafe { PageBlockLayout::from_current_page(&page.as_live()) }) else {
            return Err(unsafe { classify_foreign_link::<P>(page, head) });
        };
        let Some(range) = layout.nonempty_range(0, capacity.as_usize()) else {
            return Err(unsafe { classify_foreign_link::<P>(page, head) });
        };
        Some(range)
    } else {
        None
    };

    let mut current = head;
    let mut observed = 0usize;
    loop {
        if validated_range.is_some_and(|range| !range.contains(current)) {
            return Err(unsafe { classify_foreign_link::<P>(page, current) });
        }

        observed += 1;
        let next = unsafe { current.next(page) };
        let Some(next) = next else {
            let len = unsafe { BatchLen::new_unchecked(observed as u16) };
            return Ok(BatchCore {
                page,
                head,
                tail: current,
                len,
            });
        };

        if observed >= capacity.as_usize() {
            return Err(BatchValidationError::TooLong {
                observed_at_least: observed + 1,
                capacity,
            });
        }
        current = next;
    }
}

/// Scan a uniquely detached chain using its page-local encoded links.
///
/// # Safety
/// `page` must identify live page metadata and `head` must identify readable
/// block-link storage. The chain must be uniquely detached for the duration of
/// the scan.
#[cfg(test)]
#[inline]
unsafe fn scan_detached_chain<P: Pal>(
    page: PagePtr,
    head: BlockPtr,
    capacity: PageCapacity,
) -> Result<BatchCore, BatchValidationError> {
    unsafe { scan_detached_chain_impl::<P, true>(page, head, capacity) }
}

/// Scan a detached remote chain whose page identity is already proven by its
/// linear owner and page-owner witness.
///
/// # Safety
/// Every block in the uniquely detached chain must belong to `page`, use its
/// encoded-link domain, and remain readable for the scan. `capacity` must be
/// the live page capacity.
#[cfg(test)]
#[inline]
unsafe fn scan_trusted_detached_chain<P: Pal>(
    page: PagePtr,
    head: BlockPtr,
    capacity: PageCapacity,
) -> Result<BatchCore, BatchValidationError> {
    unsafe { scan_detached_chain_impl::<P, false>(page, head, capacity) }
}

impl RemoteFreeBatch {
    /// # Safety
    /// `head` must own a uniquely detached chain belonging to `page`.
    #[inline]
    pub(crate) unsafe fn from_detached<P: Pal>(
        page: PagePtr,
        head: BlockPtr,
        capacity: PageCapacity,
        used: UsedBlockCount,
    ) -> Result<Self, BatchValidationError> {
        #[cfg(feature = "bench-diagnostics")]
        bench_diagnostics::remote_list_detached();
        let core = match unsafe {
            scan_detached_chain_impl::<P, VALIDATE_BATCH_BLOCKS>(page, head, capacity)
        } {
            Ok(core) => core,
            Err(error) => {
                #[cfg(feature = "bench-diagnostics")]
                bench_diagnostics::remote_validation_failure(error);
                return Err(error);
            }
        };
        #[cfg(feature = "bench-diagnostics")]
        bench_diagnostics::remote_list_scanned(core.len.get() as usize);
        if core.len.get() > used.get() {
            let error = BatchValidationError::ExceedsUsed {
                len: core.len,
                used,
            };
            #[cfg(feature = "bench-diagnostics")]
            bench_diagnostics::remote_validation_failure(error);
            return Err(error);
        }
        Ok(Self(core))
    }

    /// # Safety
    /// `owner` and `current` must describe this batch's destination page.
    #[inline]
    pub(crate) unsafe fn collect_into<O: PageFreeListOwner>(
        self,
        owner: &O,
        current: LocalFreeList,
    ) {
        let owner = owner.held();
        alloc_debug_assert!(owner.ptr() == self.0.page);
        unsafe { self.0.tail.set_next(owner.ptr(), current.head()) };
        unsafe {
            owner.set_local_free(LocalFreeList::from_head(self.0.head));
            let used = owner.used();
            alloc_debug_assert!(used.get() >= self.0.len.get());
            owner.set_used(UsedBlockCount::new(
                used.get().wrapping_sub(self.0.len.get()),
            ));
        }
    }
}

impl LocalFreeBatch {
    /// # Safety
    /// `owner` and `available` must describe this batch's destination page.
    #[inline]
    pub(crate) unsafe fn prepend_to_available<O: PageFreeListOwner>(
        self,
        owner: &O,
        available: AvailableFreeList,
    ) -> AvailableFreeList {
        let owner = owner.page();
        alloc_debug_assert!(owner == self.0.page);
        unsafe { self.0.tail.set_next(owner, available.head()) };
        AvailableFreeList::from_head(self.0.head)
    }
}

/// Detach the complete local free list of `owner` as a validated batch.
///
/// # Safety
/// The caller must hold exclusive local or claimed-abandoned ownership of `owner`.
#[inline]
pub(crate) unsafe fn detach_local_free_batch<P: Pal, O: PageFreeListOwner>(
    owner: &O,
) -> Result<Option<LocalFreeBatch>, BatchValidationError> {
    let page = owner.held();
    let local = page.local_free();
    let Some(head) = local.head() else {
        return Ok(None);
    };
    let capacity = page.capacity();
    let core = unsafe {
        scan_detached_chain_impl::<P, VALIDATE_BATCH_BLOCKS>(page.ptr(), head, capacity)
    }?;
    #[cfg(feature = "bench-diagnostics")]
    bench_diagnostics::local_tail_scan(core.len.get() as usize);
    // SAFETY: the list just scanned is detached as a batch; the page keeps none.
    unsafe { page.set_local_free(LocalFreeList::empty()) };
    Ok(Some(LocalFreeBatch(core)))
}

#[cfg(test)]
#[path = "batch_tests.rs"]
mod tests;
