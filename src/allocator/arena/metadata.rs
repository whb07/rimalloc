//! Arena metadata layout, registration, initialization, and teardown.
//!
//! This module owns construction and destruction of the arena metadata graph:
//! slice bitmaps, per-heap page tables, registry publication, and separated
//! page metadata. Allocation policy and raw compatibility entrypoints
//! remain in the parent module.

use core::mem::size_of;
use core::ptr::{self, NonNull};
use core::sync::atomic::Ordering;

use super::{
    ARENA_BCHUNK_BITS, ARENA_BIN_COUNT, ARENA_SLICE_ALIGN, size_of_slices, slices_for_size,
};
use crate::allocator::arena::{Arena, ArenaPages, ArenaPtr};
use crate::allocator::config::MAX_ARENAS;
use crate::allocator::heap::SubprocPtr;
use crate::allocator::init::heap_main;
use crate::allocator::options::OptionId;
use crate::allocator::os::os_commit;
use crate::allocator::page::Page;
use crate::allocator::ptr::OsMemPtr;
use crate::allocator::scalar::ArenaIndex;
use crate::internal::bitmap::{
    BCHUNK_BITS, BCHUNK_SIZE, BITMAP_MAX_BIT_COUNT, BinnedBitmap, Bitmap,
};
use crate::internal::{align_up, alloc_debug_assert};

pub(super) fn arena_pages_size(
    slice_count: crate::allocator::scalar::SliceCount,
) -> (
    crate::allocator::memid::ReservedBytes,
    crate::allocator::memid::ReservedBytes,
) {
    let slice_count = slice_count.get() as usize;
    let base_size = align_up(size_of::<ArenaPages>(), BCHUNK_SIZE);
    let bitmaps_count = 1 + ARENA_BIN_COUNT;
    let bitmaps_size = bitmaps_count * Bitmap::layout(slice_count).bytes;
    let size = base_size + bitmaps_size;
    (
        crate::allocator::memid::ReservedBytes::new(size),
        crate::allocator::memid::ReservedBytes::new(base_size),
    )
}

pub(super) fn arena_info_slices_needed(
    slice_count: crate::allocator::scalar::SliceCount,
    os_page_size: crate::allocator::scalar::OsPageSize,
    secure_guard_size: usize,
) -> (usize, usize) {
    let slice_count = slice_count.get() as usize;
    let base_size = align_up(size_of::<Arena>(), BCHUNK_SIZE);
    let bitmaps_count = 4 + ARENA_BIN_COUNT;
    let bitmaps_size = (bitmaps_count * Bitmap::layout(slice_count).bytes)
        + BinnedBitmap::layout(slice_count).bytes;
    let pages_size = slice_count * size_of::<Page>();
    let size = base_size + bitmaps_size + pages_size;
    let info_size = align_up(size, os_page_size.get()) + secure_guard_size;
    let info_slices = slices_for_size(info_size);
    (info_slices, base_size)
}

/// The most slices one arena can have: its bitmaps address at most
/// `BITMAP_MAX_BIT_COUNT`, and its own metadata, which grows with it, must
/// fit in the first bitmap chunk.
///
/// # Safety
/// The OS memory configuration must be initialized.
pub(crate) fn arena_max_slice_count() -> usize {
    let os_page_size = crate::allocator::os::os_page_size_typed();
    let secure_guard_size = crate::allocator::os::os_secure_guard_page_size();
    let mut slice_count = BITMAP_MAX_BIT_COUNT;
    while slice_count > BCHUNK_BITS {
        let Some(typed) = crate::allocator::scalar::SliceCount::from_usize(slice_count) else {
            alloc_debug_assert!(false);
            break;
        };
        if arena_info_slices_needed(typed, os_page_size, secure_guard_size).0 < ARENA_BCHUNK_BITS {
            break;
        }
        slice_count -= BCHUNK_BITS;
    }
    slice_count
}

/// Bounds-checked bump cursor for laying out arena metadata bitmaps and page arrays.
struct MetadataCursor {
    ptr: *mut u8,
    end: *mut u8,
}

impl MetadataCursor {
    /// # Safety
    /// `base..base + byte_len` must be a live, exclusively writable, BCHUNK-aligned
    /// zeroed allocation.
    #[inline]
    unsafe fn new(base: *mut u8, byte_len: usize) -> Self {
        Self {
            ptr: base,
            end: unsafe { base.add(byte_len) },
        }
    }

    #[inline]
    fn advance(&mut self, bytes: usize) -> *mut u8 {
        let start = self.ptr;
        // SAFETY: callers size the backing allocation from `arena_pages_size` /
        // `arena_info_slices_needed`, verified by the bounds assertion below.
        let next = unsafe { start.add(bytes) };
        alloc_debug_assert!(next <= self.end);
        self.ptr = next;
        start
    }

    /// Initialize one [`Bitmap`] of `slice_count` bits at the current cursor position.
    ///
    /// # Safety
    /// The remaining region must be zeroed and aligned for [`Bitmap`].
    #[inline]
    unsafe fn alloc_bitmap(
        &mut self,
        slice_count: crate::allocator::scalar::SliceCount,
    ) -> *mut Bitmap {
        let count = slice_count.get() as usize;
        let bytes = Bitmap::layout(count).bytes;
        let bitmap = self.advance(bytes).cast::<Bitmap>();
        unsafe { Bitmap::init_in_place(bitmap, count) };
        bitmap
    }

    /// Initialize one [`BinnedBitmap`] of `slice_count` bits at the current cursor position.
    ///
    /// # Safety
    /// The remaining region must be zeroed and aligned for [`BinnedBitmap`].
    #[inline]
    unsafe fn alloc_bbitmap(
        &mut self,
        slice_count: crate::allocator::scalar::SliceCount,
    ) -> *mut BinnedBitmap {
        let count = slice_count.get() as usize;
        let bytes = BinnedBitmap::layout(count).bytes;
        let bbitmap = self.advance(bytes).cast::<BinnedBitmap>();
        unsafe { BinnedBitmap::init_in_place(bbitmap, count) };
        bbitmap
    }

    /// Reserve a zeroed slice of `count` elements of `T` at the current cursor position.
    #[inline]
    fn alloc_array<T>(&mut self, count: usize) -> *mut T {
        let bytes = count * size_of::<T>();
        self.advance(bytes).cast::<T>()
    }
}

impl ArenaPtr {
    /// Allocate and initialize one per-heap arena-page bitmap table.
    ///
    /// # Safety
    /// `self` must remain live with initialized stable slice count. `range` must
    /// start at zero and fit that arena. `alloc_size` and `bitmap_base` must be the
    /// matching values produced by `arena_pages_size(range.count())`, large
    /// enough for the main and every abandoned bitmap. The allocator's main heap
    /// must be initialized; the caller owns publication or cleanup of the result.
    pub(super) unsafe fn alloc_pages_table(
        self,
        range: crate::allocator::arena::SliceRange,
        alloc_size: crate::allocator::memid::ReservedBytes,
        bitmap_base: crate::allocator::memid::ReservedBytes,
    ) -> Option<NonNull<ArenaPages>> {
        alloc_debug_assert!(range.start_usize() == 0);
        alloc_debug_assert!(
            // SAFETY: the caller keeps the live arena's initialized slice count
            // stable for validation against the typed range.
            range.end_usize() <= unsafe { self.slice_count() }.get() as usize
        );
        let slice_count = range.count();
        // SAFETY: allocator initialization keeps the main heap live; the matching
        // layout size requests zeroed BCHUNK-aligned writable table storage.
        let arena_pages =
            unsafe { heap_main().alloc_aligned_with_usable(alloc_size.get(), BCHUNK_SIZE, true) }?
                .ptr
                .cast::<ArenaPages>();
        let arena_pages_raw = arena_pages.as_ptr();
        // SAFETY: the caller-proven layout places bitmap_base..alloc_size within the
        // returned BCHUNK-aligned zeroed allocation.
        let base = unsafe { arena_pages_raw.cast::<u8>().add(bitmap_base.get()) };
        alloc_debug_assert!((base as usize).is_multiple_of(BCHUNK_SIZE));
        let mut cursor = unsafe { MetadataCursor::new(base, alloc_size.get() - bitmap_base.get()) };
        unsafe {
            (*arena_pages_raw).pages = cursor.alloc_bitmap(slice_count);
            for slot in &mut (*arena_pages_raw).pages_abandoned {
                *slot = cursor.alloc_bitmap(slice_count);
            }
        }
        Some(arena_pages)
    }
}

impl SubprocPtr {
    /// # Safety
    /// `self` must remain live and exclusively owned for final teardown. No
    /// thread may concurrently inspect or mutate its arena registry, arenas, pages,
    /// or accounting. Every published arena prefix and OS MemId must remain valid;
    /// OS-owned arena backing must be releasable exactly once by this operation.
    #[cfg(rimalloc_os_process)]
    pub(crate) unsafe fn destroy_all_arenas(self) {
        // SAFETY: exclusive teardown keeps the live subproc's initialized arena
        // count stable while the registry bound is copied.
        let arena_count = unsafe { self.arena_count(core::sync::atomic::Ordering::Relaxed) };
        for arena_idx in ArenaIndex::iter_up_to(arena_count) {
            // SAFETY: exclusive teardown keeps the table live; the typed index is
            // within the stable count and registry capacity.
            let Some(arena_ptr) = (unsafe { self.arena_at(arena_idx) }) else {
                continue;
            };
            // SAFETY: exclusive teardown owns the live registry cell selected
            // by the checked index and publishes its removal with release order.
            unsafe {
                self.arena_slot(arena_idx)
                    .store(ptr::null_mut(), core::sync::atomic::Ordering::Release);
            }
            // SAFETY: the removed arena remains live with initialized stable
            // MemId while teardown decides whether it owns OS backing.
            let memid = unsafe { arena_ptr.memid() };
            if memid.is_os() {
                // SAFETY: this OS-owned arena was unlinked exactly once; its
                // live prefix provides matching base, size, MemId, and subproc
                // for final committed backing release.
                unsafe {
                    crate::allocator::os::os_free_with_commit(
                        arena_ptr.start().as_ptr(),
                        arena_ptr.size().get(),
                        true,
                        memid,
                        Some(self),
                    );
                }
            }
        }
        // SAFETY: exclusive teardown owns the live aligned atomic arena-count
        // field; all registry cells above are already cleared before publishing zero.
        let _ = unsafe {
            self.arena_count_cell().compare_exchange(
                arena_count,
                0,
                core::sync::atomic::Ordering::AcqRel,
                core::sync::atomic::Ordering::Acquire,
            )
        };
    }

    /// # Safety
    /// `self` must remain live with an initialized atomic arena registry.
    /// `arena_ptr` must be a live fully initialized but unpublished arena belonging
    /// to that subproc; its index and subproc fields are exclusively writable until
    /// successful publication. Concurrent registry growth must use this same atomic
    /// protocol, and arena destruction is excluded for the operation.
    unsafe fn register_arena(self, arena_ptr: ArenaPtr) -> bool {
        let arena = arena_ptr.as_ptr();
        // SAFETY: the caller keeps the unpublished arena live with an initialized
        // non-zero stable slice count.
        alloc_debug_assert!(unsafe { arena_ptr.slice_count() }.get() > 0);

        let try_publish_slot = |arena_idx: ArenaIndex| -> bool {
            // SAFETY: before publication the caller exclusively owns this arena's
            // index field; release CAS publishes the fully initialized arena once,
            // and the published arena retains a live subproc pointer for the atomic count.
            unsafe {
                arena_ptr.set_index(arena_idx);
                if self
                    .arena_slot(arena_idx)
                    .compare_exchange(
                        ptr::null_mut(),
                        arena,
                        core::sync::atomic::Ordering::Release,
                        core::sync::atomic::Ordering::Relaxed,
                    )
                    .is_ok()
                {
                    (*arena_ptr.subproc().stats()).arena_count.increase(1);
                    true
                } else {
                    false
                }
            }
        };

        // SAFETY: the live subproc registry and atomic count remain initialized;
        // concurrent growth follows the same atomic protocol.
        let mut count = unsafe { self.arena_count(core::sync::atomic::Ordering::Relaxed) };
        for arena_idx in ArenaIndex::iter_up_to(count) {
            // SAFETY: the checked index is within the acquired count snapshot and
            // the caller excludes registry destruction.
            if unsafe { self.arena_at(arena_idx) }.is_none() && try_publish_slot(arena_idx) {
                return true;
            }
        }

        while count < MAX_ARENAS {
            let next_count = count + 1;
            // SAFETY: the live aligned atomic count belongs to this subproc;
            // acq-rel CAS reserves one new table slot under the registry protocol.
            match unsafe {
                self.arena_count_cell().compare_exchange(
                    count,
                    next_count,
                    core::sync::atomic::Ordering::AcqRel,
                    core::sync::atomic::Ordering::Acquire,
                )
            } {
                Ok(_) => {
                    let Some(arena_idx) = ArenaIndex::from_usize(count) else {
                        alloc_debug_assert!(false);
                        continue;
                    };
                    if try_publish_slot(arena_idx) {
                        return true;
                    }
                }
                Err(observed) => count = observed,
            }
        }

        // SAFETY: publication failed, so the arena prefix remains exclusively
        // caller-owned and its index/subproc fields may be reset before rollback.
        unsafe {
            (*arena).index = 0;
            (*arena).subproc = ptr::null_mut();
        }
        false
    }

    /// Initialize and publish an arena over caller-provided OS backing.
    ///
    /// # Safety
    /// `self` must remain live with an initialized registry. `start` must be the
    /// exclusively owned, slice-aligned base of writable OS backing covering
    /// every requested slice; `memid` must describe that exact backing and its
    /// committed/zero/pinned state. Concurrent teardown is excluded; on success
    /// ownership transfers to the subproc registry, while failure leaves backing
    /// cleanup to the caller.
    pub(super) unsafe fn init_arena(
        self,
        start: OsMemPtr,
        slice_count: crate::allocator::scalar::SliceCount,
        numa_node: crate::allocator::scalar::NumaNode,
        memid: crate::allocator::memid::MemId,
    ) -> Option<ArenaPtr> {
        let subproc_raw = self.as_ptr();
        let start = start.as_ptr();
        let slice_count_usize = slice_count.get() as usize;
        alloc_debug_assert!((start as usize).is_multiple_of(ARENA_SLICE_ALIGN));
        alloc_debug_assert!(size_of_slices(slice_count_usize) >= crate::pal::arena_min_size());

        if slice_count_usize > BITMAP_MAX_BIT_COUNT {
            crate::allocator::options::warning_message(format_args!(
                "cannot use OS memory since it is too large (size {} MiB, maximum is {} MiB)",
                size_of_slices(slice_count_usize) / (1024 * 1024),
                size_of_slices(BITMAP_MAX_BIT_COUNT) / (1024 * 1024)
            ));
            return None;
        }

        let os_page_size = crate::allocator::os::os_page_size_typed();
        let secure_guard_size = crate::allocator::os::os_secure_guard_page_size();
        let (info_slices, bitmap_base) =
            arena_info_slices_needed(slice_count, os_page_size, secure_guard_size);
        if slice_count_usize < info_slices + 1 {
            crate::allocator::options::warning_message(format_args!(
                "cannot use OS memory since it is not large enough (size {} KiB, minimum required is {} KiB)",
                size_of_slices(slice_count_usize) / 1024,
                size_of_slices(info_slices + 1) / 1024
            ));
            return None;
        } else if info_slices >= ARENA_BCHUNK_BITS {
            crate::allocator::options::warning_message(format_args!(
                "cannot use OS memory since it is too large with respect to the maximum object size (size {} MiB, meta-info slices {}, maximum object slices are {})",
                size_of_slices(slice_count_usize) / (1024 * 1024),
                info_slices,
                ARENA_BCHUNK_BITS
            ));
            return None;
        }

        let arena_ptr = unsafe { ArenaPtr::new_unchecked(start.cast::<Arena>()) };
        let arena = arena_ptr.as_ptr();
        let mut committed_meta = 0usize;
        let mut decommitted_guard = 0usize;
        if !memid.initially_committed() {
            let mut commit_size = size_of_slices(info_slices);
            if !memid.is_pinned() {
                commit_size -= secure_guard_size;
            }
            let ok = unsafe { os_commit(arena.cast::<u8>(), commit_size) }.is_ok();
            if !ok {
                crate::allocator::options::warning_message(format_args!(
                    "unable to commit meta-data for OS memory"
                ));
                return None;
            }
            committed_meta = commit_size;
        } else if !memid.is_pinned() && secure_guard_size > 0 {
            // SAFETY: the committed unpinned backing covers all metadata slices;
            // decommit the trailing guard page of the metadata prefix.
            let guard_addr = unsafe {
                arena
                    .cast::<u8>()
                    .add(size_of_slices(info_slices) - secure_guard_size)
            };
            if unsafe { crate::allocator::os::os_decommit_effective(guard_addr, secure_guard_size) }
            {
                decommitted_guard = secure_guard_size;
            }
        }
        if !memid.initially_zero() {
            // SAFETY: metadata commitment succeeded and the caller's writable
            // backing covers the non-guard prefix being initialized to zero.
            unsafe {
                crate::pal::memset_fast(
                    arena.cast::<u8>(),
                    0,
                    size_of_slices(info_slices) - secure_guard_size,
                )
            };
        }

        // SAFETY: the metadata prefix is now committed, zeroed, live, and still
        // exclusively unpublished; initialize every arena-prefix field before any
        // registry release publication can expose it.
        unsafe {
            (*arena).subproc = subproc_raw;
            (*arena).memid = memid;
            (*arena).slice_count = slice_count_usize;
            (*arena).info_slices = info_slices;
            let numa_node = if numa_node.is_any() && OptionId::ArenaIsNumaLocal.is_enabled() {
                crate::allocator::os::os_current_numa_node()
            } else {
                numa_node
            };
            // This unpublished arena is exclusively initialized here; write the
            // complete typed NUMA value before registry publication.
            (*arena).numa_node = numa_node;
            (*arena).purge_expire.clear(Ordering::Relaxed);
        }

        // SAFETY: the caller's slice-aligned live arena base and validated layout
        // place bitmap_base..info_bytes within the committed writable metadata prefix.
        let info_bytes = size_of_slices(info_slices);
        let base = unsafe { arena_ptr.start().as_ptr().add(bitmap_base) };
        let mut cursor = unsafe { MetadataCursor::new(base, info_bytes - bitmap_base) };
        unsafe {
            (*arena).slices_free = cursor.alloc_bbitmap(slice_count);
            (*arena).slices_committed = cursor.alloc_bitmap(slice_count);
            (*arena).slices_dirty = cursor.alloc_bitmap(slice_count);
            (*arena).slices_purge = cursor.alloc_bitmap(slice_count);
            (*arena).pages_main.pages = cursor.alloc_bitmap(slice_count);
            for slot in &mut (*arena).pages_main.pages_abandoned {
                *slot = cursor.alloc_bitmap(slice_count);
            }
            (*arena).pages_meta = cursor.alloc_array::<Page>(slice_count_usize);
        }

        // SAFETY: the initialized free bbitmap covers every slice; the validated
        // nonempty suffix after info_slices is in bounds and exclusively unpublished.
        unsafe { arena_ptr.slices_free() }
            .init_set_range(info_slices, slice_count_usize - info_slices);
        if memid.initially_committed() {
            // SAFETY: the initialized committed bitmap covers the full slice count;
            // MemId proves every backing slice was initially committed.
            unsafe { arena_ptr.slices_committed() }.init_set_range(0, slice_count_usize);
        }
        if !memid.initially_zero() {
            // SAFETY: the initialized dirty bitmap covers the full slice count;
            // MemId proves the caller-provided backing was not initially zero.
            unsafe { arena_ptr.slices_dirty() }.init_set_range(0, slice_count_usize);
        }

        // SAFETY: every prefix field, bitmap, page table, and backing-state
        // bit is initialized; the caller keeps subproc/output storage live while
        // register_arena performs the one release publication or rollback.
        if !unsafe { self.register_arena(arena_ptr) } {
            // Reconcile metadata commit / guard-page decommit charges before caller
            // releases the backing with its original `memid.initially_committed()`.
            unsafe {
                let stats = &*self.stats();
                if committed_meta > 0 {
                    stats.committed.decrease(committed_meta);
                }
                if decommitted_guard > 0 {
                    stats.committed.adjust_increase(decommitted_guard);
                }
            }
            return None;
        }
        Some(arena_ptr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(not(miri))]
    use crate::allocator::arena::ARENA_SLICE_SIZE;

    #[cfg(not(miri))]
    #[test]
    fn the_largest_arena_fits_its_own_metadata_and_larger_reservations_are_refused() {
        unsafe {
            crate::allocator::init::process_init();
            let info_slices = |slice_count: usize| {
                arena_info_slices_needed(
                    crate::allocator::scalar::SliceCount::from_usize(slice_count).unwrap(),
                    crate::allocator::os::os_page_size_typed(),
                    crate::allocator::os::os_secure_guard_page_size(),
                )
                .0
            };
            let max = arena_max_slice_count();
            assert!(max.is_multiple_of(BCHUNK_BITS));
            assert!(max <= BITMAP_MAX_BIT_COUNT);
            assert!(info_slices(max) < ARENA_BCHUNK_BITS);
            if max < BITMAP_MAX_BIT_COUNT {
                assert!(info_slices(max + BCHUNK_BITS) >= ARENA_BCHUNK_BITS);
            }
            // Refused before any memory is mapped for it.
            assert!(
                crate::allocator::arena::reserve_os_memory(
                    size_of_slices(max) + ARENA_SLICE_SIZE,
                    false,
                    false
                )
                .is_err()
            );
        }
    }

    #[test]
    fn arena_metadata_size_helpers_preserve_aligned_layout_components() {
        let slice_count = crate::allocator::scalar::SliceCount::from_usize(ARENA_BCHUNK_BITS)
            .expect("one bitmap chunk is a valid arena slice count");
        let (pages_size, bitmap_base) = arena_pages_size(slice_count);
        assert!(bitmap_base.get().is_multiple_of(BCHUNK_SIZE));
        assert!(pages_size.get() > bitmap_base.get());

        // SAFETY: the synthetic page size is explicitly nonzero and is used
        // only by the pure alignment calculation in this test.
        let page_size = unsafe { crate::allocator::scalar::OsPageSize::new_unchecked(4096) };
        let (info_slices, arena_bitmap_base) =
            arena_info_slices_needed(slice_count, page_size, 4096);
        assert_eq!(arena_bitmap_base, align_up(size_of::<Arena>(), BCHUNK_SIZE));
        assert!(info_slices > 0);
        assert!(info_slices < slice_count.get() as usize);
    }
}
