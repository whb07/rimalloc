//! Arena reserve, managed OS-memory, and huge-page reservation helpers.
//!
//! The parent arena module keeps allocation/search hot paths; this module owns
//! reserve growth, public managed-memory entrypoints, and huge-page reservation.

use core::sync::atomic::Ordering;

use super::metadata::max_slice_count;
use super::{
    ARENA_MAX_CHUNK_OBJ_SIZE, ARENA_MIN_SIZE, ARENA_SLICE_ALIGN, ARENA_SLICE_SIZE, AllowPinned,
    size_of_slices,
};
use crate::allocator::config::{KIB, MAX_ARENAS, MIB};
use crate::allocator::heap::Subproc;
use crate::allocator::init::{current_subproc, process_init};
use crate::allocator::memid::{InitiallyCommitted, MemId, ReservedBytes};
use crate::allocator::memid::{InitiallyZero, Pinned};
use crate::allocator::options::{self, verbose_message, warning_message};
use crate::allocator::os::{self, OsAllocation};
use crate::allocator::ptr::OsMemPtr;
use crate::allocator::scalar::{ArenaIndex, NumaNode, SliceCount};
use crate::internal::bitmap::BCHUNK_BITS;
use crate::internal::{align_down, align_up, alloc_debug_assert};
use crate::pal::{Memory as _, Pal};

fn align_managed_memory(start: OsMemPtr, size: usize) -> Option<(OsMemPtr, usize)> {
    let raw = start.as_ptr();
    let address = raw.addr();
    let aligned_address = address.checked_next_multiple_of(ARENA_SLICE_SIZE)?;
    let adjustment = aligned_address - address;
    let remaining = size.checked_sub(adjustment)?;
    if remaining < ARENA_SLICE_SIZE {
        return None;
    }
    Some((OsMemPtr::new(raw.with_addr(aligned_address))?, remaining))
}

#[derive(Clone, Copy)]
pub(super) struct ArenaOsAllocRequest {
    pub(super) size: usize,
    pub(super) alignment: usize,
    pub(super) align_offset: usize,
    pub(super) numa_node: NumaNode,
}

/// Arena count past which no further arena is reserved automatically, which
/// leaves the last registry slots free.
pub(super) const ARENA_RESERVE_MAX_COUNT: usize = MAX_ARENAS - 4;

/// The size to reserve for the next arena when there are `arena_count`: `base`,
/// doubled for every 8 arenas. The caller caps it at the largest arena.
///
/// The count is the total, also when arenas belong to NUMA nodes, so the slots
/// of the registry cover as much memory however the arenas are spread over the
/// nodes. C 3.3.2 goes back to `base` past 128 arenas, where slots are scarcest;
/// this does not.
fn scaled_arena_reserve(base: usize, arena_count: usize) -> usize {
    base.checked_mul(1 << (arena_count / 8).min(16))
        .unwrap_or(base)
}

/// Allocate aligned OS backing and return its matching initialized MemId.
///
/// # Safety
/// Allocator OS configuration and primitive callbacks must be initialized and
/// remain stable for this synchronous attempt.
/// On success the caller is responsible for releasing the returned backing with
/// its paired [`MemId`].
pub(super) unsafe fn arena_os_alloc_aligned<P: Pal>(
    request: ArenaOsAllocRequest,
    commit: bool,
    allow_large: bool,
) -> Option<OsAllocation> {
    if options::disallow_os_alloc::<P>() {
        return None;
    }

    if request.align_offset > 0 {
        unsafe {
            os::alloc_aligned_at_offset::<P>(
                request.size,
                request.alignment,
                request.align_offset,
                commit,
                allow_large,
                request.numa_node,
            )
        }
    } else {
        unsafe {
            os::alloc_aligned::<P>(
                request.size,
                request.alignment,
                commit,
                allow_large,
                request.numa_node,
            )
        }
    }
}

impl Subproc {
    /// Grow a subprocess arena registry by reserving OS backing.
    ///
    /// Fails when the registry is nearly full, `arena_reserve` is 0, the request
    /// does not fit one arena, or the OS refuses the reservation.
    ///
    /// # Safety
    /// The caller must serialize registry growth with the subprocess reserve lock. Allocator OS state and callbacks must remain valid
    /// and non-unwinding. Subprocess/arena teardown must not race; concurrent arena
    /// claims may proceed through their atomic protocols.
    pub(super) unsafe fn reserve_arena<P: Pal>(
        &'static self,
        req_size: ReservedBytes,
        numa_node: NumaNode,
        allow_large: bool,
    ) -> Result<(), crate::AllocError> {
        let req_size = req_size.get();
        let arena_count = self.arena_count(Ordering::Relaxed);
        if arena_count > ARENA_RESERVE_MAX_COUNT {
            return Err(crate::AllocError);
        }

        let Some(mut arena_reserve) = options::arena_reserve::<P>() else {
            return Err(crate::AllocError);
        };

        if !P::Memory::HAS_VIRTUAL_RESERVE {
            arena_reserve /= 4;
        }
        arena_reserve = align_up(arena_reserve, ARENA_SLICE_SIZE);
        arena_reserve = scaled_arena_reserve(arena_reserve, arena_count);

        let min_reserve = os::arena_min_size::<P>();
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
        let max_reserve = size_of_slices(max_slice_count::<P>());
        if arena_reserve < min_reserve {
            arena_reserve = min_reserve;
        } else if arena_reserve > max_reserve {
            arena_reserve = max_reserve;
        }
        if arena_reserve < req_size {
            return Err(crate::AllocError);
        }

        let arena_commit = eager_commit_enabled::<P>();
        let try_reserve = |reserve_size: usize| {
            // SAFETY: the reserve lock stabilizes the live subprocess registry and OS
            // callbacks through allocation, registration, and possible rollback.
            unsafe {
                self.reserve_os_arena::<P>(
                    ReservedBytes::new(reserve_size),
                    numa_node,
                    InitiallyCommitted(arena_commit),
                    AllowPinned::new(allow_large),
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
        res
    }

    /// Reserve aligned OS backing and register it in `self` as an arena.
    ///
    /// # Safety
    /// Allocator OS configuration and primitive callbacks must remain valid for
    /// allocation, registration, and rollback. Registry/subprocess teardown must
    /// not race; successful registration transfers backing lifetime management to
    /// the arena registry.
    unsafe fn reserve_os_arena<P: Pal>(
        &'static self,
        size: ReservedBytes,
        numa_node: NumaNode,
        commit: InitiallyCommitted,
        allow_large: AllowPinned,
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
        // Match the rounded size that `os::alloc_aligned` will map and charge
        // so overcommit pre-adjust, registration, and rollback stay balanced.
        let size = os::round_up_alloc_size::<P>(size);
        // SAFETY: `reserve_os_memory` initializes the process, and with it the OS configuration.
        if size < os::arena_min_size::<P>() || size > size_of_slices(max_slice_count::<P>()) {
            return Err(crate::AllocError);
        }
        let effective_commit =
            commit || !os::can_decommit::<P>() || !P::Memory::HAS_VIRTUAL_RESERVE;
        let adjust = os::has_overcommit::<P>() && effective_commit;
        if adjust {
            // Pre-adjust before `os_alloc_aligned` so its initial commit charge
            // does not spike `committed.peak` on overcommit OSes; slices are charged
            // on first use in `ArenaRef::try_alloc_at`.
            self.stats().committed.adjust_decrease(size);
        }
        let Some(alloc) = (unsafe {
            os::alloc_aligned::<P>(size, ARENA_SLICE_ALIGN, commit, allow_large, numa_node)
        }) else {
            if adjust {
                self.stats().committed.adjust_increase(size);
            }
            return Err(crate::AllocError);
        };
        let start = alloc.as_ptr();
        let memid = alloc.memid;
        // Arenas that are pinned (huge pages) or did not start zeroed are not charged
        // slice-by-slice on first use in `ArenaRef::try_alloc_at`, so restore the
        // pre-adjustment for them, and when uncommitted.
        let deferred_overcommit = if adjust
            && (memid.is_pinned() || !memid.initially_committed() || !memid.initially_zero())
        {
            self.stats().committed.adjust_increase(size);
            false
        } else {
            adjust
        };

        // SAFETY: the fresh OS allocation and MemId describe the exact live backing;
        // the subprocess registry remains valid for registration.
        if unsafe {
            self.register_managed_arena::<P>(
                OsMemPtr::from_non_null(alloc.ptr),
                ReservedBytes::new(size),
                numa_node,
                memid,
            )
        } {
            if !memid.is_pinned() {
                // SAFETY: the registry now holds the arenas in this mapping.
                unsafe { Self::advise_published_arena::<P>(alloc.ptr, size) };
            }
            verbose_message::<P>(format_args!(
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
                os::free_with_commit::<P>(start, size, memid.initially_committed(), memid, None);
                if deferred_overcommit {
                    self.stats().committed.adjust_increase(size);
                }
            };
            verbose_message::<P>(format_args!(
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
    unsafe fn register_managed_arena<P: Pal>(
        &'static self,
        start: OsMemPtr,
        size: ReservedBytes,
        numa_node: NumaNode,
        memid: MemId,
    ) -> bool {
        let size = size.get();
        let Some((start, size)) = align_managed_memory(start, size) else {
            warning_message::<P>(format_args!(
                "after alignment, the size of the arena becomes too small (memory at {:p} with size {})\n",
                start.as_ptr(),
                size
            ));
            return false;
        };

        let min_arena_size = os::arena_min_size::<P>();
        let slice_granularity = if min_arena_size < ARENA_MIN_SIZE {
            1
        } else {
            BCHUNK_BITS
        };
        let slice_count = align_down(size / ARENA_SLICE_SIZE, slice_granularity);
        // SAFETY: memory is managed after the OS configuration is initialized.
        if slice_count > max_slice_count::<P>() {
            warning_message::<P>(format_args!(
                "cannot use OS memory since it is too large for one arena (size {} MiB)\n",
                size / MIB
            ));
            return false;
        }
        let total_size = size_of_slices(slice_count);
        if total_size < min_arena_size {
            warning_message::<P>(format_args!(
                "cannot use OS memory since it is not large enough (size {} KiB, minimum required is {} KiB)",
                size / KIB,
                min_arena_size / KIB
            ));
            return false;
        }

        let Some(typed_slice_count) = SliceCount::from_usize(slice_count) else {
            alloc_debug_assert!(false);
            return false;
        };
        // SAFETY: the caller's managed-memory contract covers this aligned range.
        unsafe { self.init_arena::<P>(start, typed_slice_count, numa_node, memid) }.is_some()
    }
}

/// Whether the subprocess arena table currently has at least one free slot
/// (either a vacated slot below `arena_count` or remaining headroom below
/// `MAX_ARENAS`).
pub(crate) fn has_arena_slot_available() -> bool {
    let subproc = current_subproc();
    let count = subproc.arena_count(Ordering::Acquire);
    if count < MAX_ARENAS {
        return true;
    }
    ArenaIndex::iter_up_to(count).any(|idx| subproc.arena_at(idx).is_none())
}

/// Whether an already-slice-aligned span of `size` bytes can form at least one
/// valid arena (satisfying `arena_min_size`, `slice_granularity` rounding, and
/// `slice_count >= info_slices + 1`).
pub(crate) fn can_manage_region_span<P: Pal>(size: usize) -> bool {
    let min_arena_size = os::arena_min_size::<P>();
    let max_arena = super::max_slice_count::<P>() * ARENA_SLICE_SIZE;
    let first_chunk = size.min(max_arena);
    let slice_granularity = if min_arena_size < ARENA_MIN_SIZE {
        1
    } else {
        BCHUNK_BITS
    };
    let slice_count = align_down(first_chunk / ARENA_SLICE_SIZE, slice_granularity);
    if size_of_slices(slice_count) < min_arena_size {
        return false;
    }
    let Some(typed_slice_count) = SliceCount::from_usize(slice_count) else {
        return false;
    };
    let (info_slices, _) = super::metadata::arena_info_slices_needed(
        typed_slice_count,
        os::page_size_typed::<P>(),
        os::secure_guard_page_size::<P>(),
    );
    slice_count > info_slices && info_slices < crate::allocator::config::ARENA_BCHUNK_BITS
}

/// Whether a newly reserved arena is committed up front; see
/// [`ArenaEagerCommit`](crate::allocator::scalar::ArenaEagerCommit).
///
/// The OS configuration this reads is final once the process is initialized.
pub fn eager_commit_enabled<P: Pal>() -> bool {
    if !os::can_decommit::<P>() || !P::Memory::HAS_VIRTUAL_RESERVE {
        return true;
    }
    options::arena_eager_commit::<P>()
        .is_enabled(|| os::has_overcommit::<P>() || options::effective_allow_large_os_pages::<P>())
}

/// Reserve OS memory and register it in the active subprocess arena registry.
pub fn reserve_os_memory<P: Pal>(
    size: usize,
    commit: bool,
    allow_large: bool,
) -> Result<(), crate::AllocError> {
    // Ensure OS page-size/overcommit/virtual-reserve configuration and the main
    // subprocess registry are initialized before allocating OS arenas.
    // SAFETY: `process_init` is idempotent and thread-safe, and the active
    // subprocess and OS state are allocator-owned and remain live for the call.
    unsafe {
        process_init::<P>();
        current_subproc().reserve_os_arena::<P>(
            ReservedBytes::new(size),
            NumaNode::Any,
            InitiallyCommitted(commit),
            AllowPinned::new(allow_large),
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
pub unsafe fn manage_os_memory<P: Pal>(start: *mut u8, size: usize, is_zero: bool) -> bool {
    let Some(start_ptr) = OsMemPtr::new(start) else {
        return false;
    };
    let memid = MemId::external(
        Some(start_ptr),
        ReservedBytes::new(size),
        InitiallyCommitted(true),
        InitiallyZero(is_zero),
        Pinned(true),
    );
    // SAFETY: the caller keeps the external backing valid; allocator-owned
    // subprocess state remains live during registration.
    unsafe {
        current_subproc().register_managed_arena::<P>(
            start_ptr,
            ReservedBytes::new(size),
            NumaNode::Any,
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
        let aligned = OsMemPtr::new(ptr::without_provenance_mut::<u8>(slice)).unwrap();
        assert_eq!(align_managed_memory(aligned, slice), Some((aligned, slice)));

        let misaligned = OsMemPtr::new(ptr::without_provenance_mut::<u8>(1)).unwrap();
        let (start, size) = align_managed_memory(misaligned, 2 * slice).unwrap();
        assert_eq!(start.as_ptr().addr(), slice);
        assert_eq!(size, slice + 1);
        assert_eq!(align_managed_memory(misaligned, slice), None);

        let overflowing = OsMemPtr::new(ptr::without_provenance_mut::<u8>(usize::MAX)).unwrap();
        assert_eq!(align_managed_memory(overflowing, usize::MAX), None);
    }

    #[test]
    fn arena_reserve_doubles_every_eight_arenas_and_never_drops_back() {
        const BASE: usize = ARENA_SLICE_SIZE;
        for (arena_count, multiplier) in [(0, 1), (7, 1), (8, 2), (31, 8), (32, 16), (128, 1 << 16)]
        {
            // The largest multiplier overflows a 32-bit size: `base` stays.
            let expected = BASE.checked_mul(multiplier).unwrap_or(BASE);
            assert_eq!(scaled_arena_reserve(BASE, arena_count), expected);
        }
        assert_eq!(scaled_arena_reserve(usize::MAX / 2, 16), usize::MAX / 2);

        // From 32 arenas on, a 1 GiB base stays at the 16 GiB cap up to the last
        // arena reserved automatically, which is what lets the registry cover 2 TiB.
        #[cfg(target_pointer_width = "64")]
        {
            const GIB: usize = 1 << 30;
            let reserve = |count| scaled_arena_reserve(GIB, count).min(16 * GIB);
            assert!((32..=ARENA_RESERVE_MAX_COUNT).all(|count| reserve(count) == 16 * GIB));
            let total: usize = (0..=ARENA_RESERVE_MAX_COUNT).map(reserve).sum();
            assert!(
                total >= 2048 * GIB,
                "the registry covers {} GiB",
                total / GIB
            );
        }
    }
}
