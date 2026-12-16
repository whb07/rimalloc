//! Arena reserve, managed OS-memory, and huge-page reservation helpers.
//!
//! The parent arena module keeps allocation/search hot paths; this module owns
//! reserve growth, public managed-memory entrypoints, and huge-page reservation.

use super::metadata::arena_max_slice_count;
use super::{
    ARENA_MAX_CHUNK_OBJ_SIZE, ARENA_MIN_SIZE, ARENA_SLICE_ALIGN, ARENA_SLICE_SIZE, size_of_slices,
};
use crate::allocator::arena::ArenaPtr;
use crate::allocator::config::MAX_ARENAS;
use crate::allocator::heap::SubprocPtr;
use crate::allocator::init::current_subproc;
use crate::allocator::options::OptionId;
use crate::allocator::os::{
    os_alloc_aligned, os_alloc_aligned_at_offset, os_commit, os_free_with_commit,
    os_has_overcommit, os_has_virtual_reserve,
};
use crate::allocator::ptr::OsMemPtr;
use crate::internal::bitmap::BCHUNK_BITS;
use crate::internal::{align_up, alloc_debug_assert};

fn align_managed_memory(start: *mut u8, size: usize) -> Option<(*mut u8, usize)> {
    let address = start.addr();
    let aligned_address = address.checked_next_multiple_of(ARENA_SLICE_SIZE)?;
    let adjustment = aligned_address - address;
    let remaining = size.checked_sub(adjustment)?;
    if remaining < ARENA_SLICE_SIZE {
        return None;
    }
    Some((start.with_addr(aligned_address), remaining))
}

impl ArenaPtr {
    /// Commit the backing bytes for one already-claimed arena slice range.
    ///
    /// # Safety
    /// `self` must remain live and initialized, and `range` must identify slices
    /// within its backing that this allocation transition exclusively claimed.
    /// `commit_size` must accurately describe that range's OS commitment. The
    /// backing must remain valid for the selected commit primitive. Arena teardown
    /// and non-protocol bitmap mutation must not race this operation.
    pub(super) unsafe fn commit_range(
        self,
        range: crate::allocator::arena::SliceRange,
        commit_size: crate::allocator::memid::CommittedBytes,
    ) -> Option<crate::allocator::memid::InitiallyZero> {
        // SAFETY: the claimed range is within the caller-stabilized arena backing;
        // its start slice therefore projects a valid commit-range address.
        let start = unsafe { self.slice_start(range.start_usize()).as_ptr() };
        unsafe { os_commit(start, commit_size.get()) }.ok()
    }
}

#[derive(Clone, Copy)]
pub(super) struct ArenaOsAllocRequest {
    pub(super) size: usize,
    pub(super) alignment: usize,
    pub(super) align_offset: usize,
}

/// Allocate aligned OS backing and return its matching initialized MemId.
///
/// # Safety
/// Allocator OS configuration and primitive callbacks must be initialized and
/// remain stable for this synchronous attempt.
/// On success the caller is responsible for releasing the returned backing with
/// its paired [`MemId`].
pub(super) unsafe fn arena_os_alloc_aligned(
    request: ArenaOsAllocRequest,
    commit: bool,
    allow_large: bool,
) -> Option<crate::allocator::os::OsAllocation> {
    if OptionId::DisallowOsAlloc.is_enabled() {
        return None;
    }

    if request.align_offset > 0 {
        unsafe {
            os_alloc_aligned_at_offset(
                request.size,
                request.alignment,
                request.align_offset,
                commit,
                allow_large,
            )
        }
    } else {
        unsafe { os_alloc_aligned(request.size, request.alignment, commit, allow_large) }
    }
}

impl SubprocPtr {
    /// Grow a subprocess arena registry by reserving OS backing.
    ///
    /// # Safety
    /// `self` must remain live with initialized registry, reserve-lock, and
    /// atomic statistics fields. The caller must serialize registry growth with the
    /// subprocess reserve lock. Allocator OS state and callbacks must remain valid
    /// and non-unwinding. Subprocess/arena teardown must not race; concurrent arena
    /// claims may proceed through their atomic protocols.
    pub(super) unsafe fn reserve_arena(
        self,
        req_size: crate::allocator::memid::ReservedBytes,
        numa_node: crate::allocator::scalar::NumaNode,
        allow_large: bool,
    ) -> bool {
        let req_size = req_size.get();
        // SAFETY: the live subprocess owns an initialized atomic arena count, and
        // the caller-held reserve lock excludes registry teardown during the load.
        let arena_count = unsafe { self.arena_count(core::sync::atomic::Ordering::Relaxed) };
        if arena_count > (MAX_ARENAS - 4) {
            return false;
        }

        let mut arena_reserve = OptionId::ArenaReserve.get_size();
        if arena_reserve == 0 {
            return false;
        }

        // SAFETY: allocator OS configuration is initialized and stable while the
        // reserve policy snapshots virtual-reservation support.
        if !os_has_virtual_reserve() {
            arena_reserve /= 4;
        }
        arena_reserve = align_up(arena_reserve, ARENA_SLICE_SIZE);

        if (1..=128).contains(&arena_count) {
            let multiplier = 1usize << (arena_count / 8).clamp(0, 16);
            if let Some(reserve) = multiplier.checked_mul(arena_reserve) {
                arena_reserve = reserve;
            }
        }

        let min_reserve = crate::pal::arena_min_size();
        let small_meta_headroom = ARENA_SLICE_SIZE * 4;
        // Compact small-arena reservations (`min_reserve < 32 MiB`) only apply when
        // `req_size + info_slices` fits inside Chunk 0 (`<= 32 MiB`). Requests that
        // cannot fit inside Chunk 0 alongside `info_slices` must start at Chunk 1
        // and occupy whole 32 MiB (`ARENA_MAX_CHUNK_OBJ_SIZE`) bbitmap chunks.
        let (req_align, meta_headroom) = if min_reserve < ARENA_MIN_SIZE
            && req_size.saturating_add(small_meta_headroom) <= ARENA_MIN_SIZE
        {
            (min_reserve, small_meta_headroom)
        } else {
            (ARENA_MAX_CHUNK_OBJ_SIZE, ARENA_MAX_CHUNK_OBJ_SIZE)
        };
        let req_size = align_up(req_size.saturating_add(meta_headroom), req_align);
        if arena_reserve < req_size {
            arena_reserve = req_size;
        }

        // SAFETY: arenas are reserved after the OS configuration is initialized.
        let max_reserve = size_of_slices(arena_max_slice_count());
        if arena_reserve < min_reserve {
            arena_reserve = min_reserve;
        } else if arena_reserve > max_reserve {
            arena_reserve = max_reserve;
        }
        if arena_reserve < req_size {
            return false;
        }

        let arena_commit = arena_eager_commit_enabled();
        let try_reserve = |reserve_size: usize| {
            // SAFETY: the reserve lock stabilizes the live subprocess registry and OS
            // callbacks through allocation, registration, and possible rollback.
            unsafe {
                self.reserve_os_arena(
                    crate::allocator::memid::ReservedBytes::new(reserve_size),
                    numa_node,
                    crate::allocator::memid::InitiallyCommitted(arena_commit),
                    crate::allocator::arena::AllowPinned::new(allow_large),
                )
            }
        };

        let mut res = try_reserve(arena_reserve);
        if res.is_err() {
            let small_arena_reserve = if min_reserve < ARENA_MIN_SIZE {
                min_reserve
            } else {
                4 * ARENA_MIN_SIZE
            };
            if arena_reserve > small_arena_reserve && small_arena_reserve >= req_size {
                res = try_reserve(small_arena_reserve);
            }
        }
        res.is_ok()
    }

    /// Reserve aligned OS backing and register it in `self` as an arena.
    ///
    /// # Safety
    /// `self` must remain live with an initialized registry and statistics.
    /// Allocator OS configuration and primitive callbacks must remain valid for
    /// allocation, registration, and rollback. Registry/subprocess teardown must
    /// not race; successful registration transfers backing lifetime management to
    /// the arena registry.
    unsafe fn reserve_os_arena(
        self,
        size: crate::allocator::memid::ReservedBytes,
        numa_node: crate::allocator::scalar::NumaNode,
        commit: crate::allocator::memid::InitiallyCommitted,
        allow_large: crate::allocator::arena::AllowPinned,
    ) -> Result<(), crate::AllocError> {
        let commit = commit.0;
        let allow_large = allow_large.get();

        if size.get() == 0 {
            return Err(crate::AllocError);
        }
        let size = size
            .get()
            .checked_next_multiple_of(ARENA_SLICE_SIZE)
            .ok_or(crate::AllocError)?;
        // SAFETY: `reserve_os_memory` initializes the process, and with it the OS configuration.
        if size < crate::pal::arena_min_size() || size > size_of_slices(arena_max_slice_count()) {
            return Err(crate::AllocError);
        }
        let effective_commit = commit
            || !crate::pal::can_decommit()
            || !crate::allocator::os::os_has_virtual_reserve();
        let adjust = os_has_overcommit() && effective_commit;
        if adjust {
            // Pre-adjust before `os_alloc_aligned` so its initial commit charge
            // does not spike `committed.peak` on overcommit OSes; slices are charged
            // on first use in `ArenaPtr::try_alloc_at`.
            unsafe { (*self.stats()).committed.adjust_decrease(size) };
        }
        let Some(alloc) =
            (unsafe { os_alloc_aligned(size, ARENA_SLICE_ALIGN, commit, allow_large) })
        else {
            if adjust {
                unsafe { (*self.stats()).committed.adjust_increase(size) };
            }
            return Err(crate::AllocError);
        };
        let start = alloc.as_ptr();
        let memid = alloc.memid;
        // Pinned (huge-page) arenas are not charged slice-by-slice on first use in
        // `ArenaPtr::try_alloc_at`, so restore the pre-adjustment when pinned or uncommitted.
        let deferred_overcommit = if adjust && (memid.is_pinned() || !memid.initially_committed()) {
            unsafe { (*self.stats()).committed.adjust_increase(size) };
            false
        } else {
            adjust
        };

        // SAFETY: the fresh OS allocation and MemId describe the exact live backing;
        // the subprocess registry remains valid for registration.
        if unsafe {
            self.register_managed_arena(
                OsMemPtr::new_unchecked(start),
                crate::allocator::memid::ReservedBytes::new(size),
                numa_node,
                memid,
            )
        } {
            crate::allocator::options::verbose_message(format_args!(
                "reserved {} KiB memory{}\n",
                size.div_ceil(1024),
                if memid.is_pinned() {
                    " (in large os pages)"
                } else {
                    ""
                }
            ));
            Ok(())
        } else {
            // SAFETY: registration failed without taking ownership; the live OS
            // allocation is released using its exact size and actual MemId initial
            // commit charge, and any overcommit pre-adjustment is restored.
            unsafe {
                os_free_with_commit(start, size, memid.initially_committed(), memid, None);
                if deferred_overcommit {
                    (*self.stats()).committed.adjust_increase(size);
                }
            };
            crate::allocator::options::verbose_message(format_args!(
                "failed to reserve {} KiB memory\n",
                size.div_ceil(1024)
            ));
            Err(crate::AllocError)
        }
    }

    /// Register caller-managed backing as one or more arenas.
    ///
    /// # Safety
    /// `self` must remain live with an initialized registry and statistics.
    /// `start` and `size` must describe caller-controlled backing that remains live,
    /// writable as required by `memid`, and reserved for allocator use until every
    /// resulting arena is destroyed. `memid` must describe that exact backing and
    /// its committed, zero, pinned, and release policy. Any commit callback and
    /// opaque argument must remain valid and thread-safe for later concurrent arena
    /// invocations, must not retain temporary output pointers, and must not unwind.
    /// Registry/backing teardown or relinking must not race registration;
    /// concurrent registry growth may use its atomic protocol.
    unsafe fn register_managed_arena(
        self,
        start: OsMemPtr,
        size: crate::allocator::memid::ReservedBytes,
        numa_node: crate::allocator::scalar::NumaNode,
        memid: crate::allocator::memid::MemId,
    ) -> bool {
        let start = start.as_ptr();
        let size = size.get();
        let Some((start, size)) = align_managed_memory(start, size) else {
            crate::allocator::options::warning_message(format_args!(
                "after alignment, the size of the arena becomes too small (memory at {:p} with size {})\n",
                start, size
            ));
            return false;
        };

        let min_arena_size = crate::pal::arena_min_size();
        let slice_granularity = if min_arena_size < ARENA_MIN_SIZE {
            1
        } else {
            BCHUNK_BITS
        };
        let slice_count = crate::internal::align_down(size / ARENA_SLICE_SIZE, slice_granularity);
        // SAFETY: memory is managed after the OS configuration is initialized.
        if slice_count > arena_max_slice_count() {
            crate::allocator::options::warning_message(format_args!(
                "cannot use OS memory since it is too large for one arena (size {} MiB)\n",
                size / crate::allocator::config::MIB
            ));
            return false;
        }
        let total_size = size_of_slices(slice_count);
        if total_size < min_arena_size {
            crate::allocator::options::warning_message(format_args!(
                "cannot use OS memory since it is not large enough (size {} KiB, minimum required is {} KiB)",
                size / crate::allocator::config::KIB,
                min_arena_size / crate::allocator::config::KIB
            ));
            return false;
        }

        let Some(typed_slice_count) = crate::allocator::scalar::SliceCount::from_usize(slice_count)
        else {
            alloc_debug_assert!(false);
            return false;
        };
        // SAFETY: the caller's managed-memory contract covers this aligned range.
        unsafe {
            self.init_arena(
                OsMemPtr::new_unchecked(start),
                typed_slice_count,
                numa_node,
                memid,
            )
        }
        .is_some()
    }
}

/// Whether a newly reserved arena is committed up front. The option has three
/// states: 0 is never, 1 is always, and 2 (the default) is only where it costs
/// nothing, because the OS overcommits or large pages are allowed.
///
/// The OS configuration this reads is final once the process is initialized.
pub(crate) fn arena_eager_commit_enabled() -> bool {
    match OptionId::ArenaEagerCommit.get() {
        2 => os_has_overcommit() || OptionId::AllowLargeOsPages.is_enabled(),
        1 => true,
        _ => false,
    }
}

/// Reserve OS memory and register it in the active subprocess arena registry.
pub(crate) fn reserve_os_memory(
    size: usize,
    commit: bool,
    allow_large: bool,
) -> Result<(), crate::AllocError> {
    // Ensure OS page-size/overcommit/virtual-reserve configuration and the main
    // subprocess registry are initialized before allocating OS arenas.
    // SAFETY: `process_init` is idempotent and thread-safe, and the active
    // subprocess and OS state are allocator-owned and remain live for the call.
    unsafe {
        crate::allocator::init::process_init();
        current_subproc().reserve_os_arena(
            crate::allocator::memid::ReservedBytes::new(size),
            crate::allocator::scalar::NumaNode::Any,
            crate::allocator::memid::InitiallyCommitted(commit),
            crate::allocator::arena::AllowPinned::new(allow_large),
        )
    }
}

/// Registers memory that the embedder donates as one arena. The memory is
/// committed, and pinned: the allocator never decommits or returns it.
///
/// # Safety
/// `start..start+size` must be caller-controlled backing that remains reserved
/// for allocator use for the rest of the program, and `is_zero` must be true
/// only if every byte of it is zero. Backing teardown and non-protocol mutation
/// must not race allocator use.
#[cfg(rimalloc_pal = "hooks")]
pub(crate) unsafe fn manage_os_memory(start: *mut u8, size: usize, is_zero: bool) -> bool {
    let Some(start_ptr) = crate::allocator::ptr::OsMemPtr::new(start) else {
        return false;
    };
    let memid = crate::allocator::memid::MemId::external(
        Some(start_ptr),
        crate::allocator::memid::ReservedBytes::new(size),
        crate::allocator::memid::InitiallyCommitted(true),
        crate::allocator::memid::InitiallyZero(is_zero),
        crate::allocator::memid::Pinned(true),
    );
    // SAFETY: the caller keeps the external backing valid; allocator-owned
    // subprocess state remains live during registration.
    unsafe {
        current_subproc().register_managed_arena(
            start_ptr,
            crate::allocator::memid::ReservedBytes::new(size),
            crate::allocator::scalar::NumaNode::Any,
            memid,
        )
    }
}

#[cfg(test)]
mod tests {
    use core::ptr;

    use super::*;

    #[test]
    fn managed_memory_alignment_checks_size_and_address_boundaries() {
        let slice = ARENA_SLICE_SIZE;
        let aligned = ptr::without_provenance_mut::<u8>(slice);
        assert_eq!(align_managed_memory(aligned, slice), Some((aligned, slice)));

        let misaligned = ptr::without_provenance_mut::<u8>(1);
        let (start, size) = align_managed_memory(misaligned, 2 * slice).unwrap();
        assert_eq!(start.addr(), slice);
        assert_eq!(size, slice + 1);
        assert_eq!(align_managed_memory(misaligned, slice), None);

        let overflowing = ptr::without_provenance_mut::<u8>(usize::MAX);
        assert_eq!(align_managed_memory(overflowing, usize::MAX), None);
    }
}
