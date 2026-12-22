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
    ARENA_BCHUNK_BITS, ARENA_BIN_COUNT, ARENA_SLICE_ALIGN, Arena, ArenaPages, ArenaRef,
    size_of_slices, slices_for_size,
};
use crate::allocator::config::MAX_ARENAS;
use crate::allocator::heap::Subproc;
use crate::allocator::init::heap_main;
use crate::allocator::memid::{MemId, ReservedBytes};
use crate::allocator::model_trace::model_event;
#[cfg(rimalloc_model_trace)]
use crate::allocator::options;
use crate::allocator::options::warning_message;
use crate::allocator::os;
use crate::allocator::page::Page;
use crate::allocator::ptr::OsMemPtr;
use crate::allocator::scalar::{ArenaIndex, NumaNode, OsPageSize, SliceCount};
use crate::internal::bitmap::{
    BCHUNK_BITS, BCHUNK_SIZE, BITMAP_MAX_BIT_COUNT, BinnedBitmap, Bitmap,
};
use crate::internal::{align_up, alloc_debug_assert};
use crate::pal::Pal;

fn arena_pages_size(slice_count: SliceCount) -> (ReservedBytes, ReservedBytes) {
    let slice_count = slice_count.get() as usize;
    let base_size = align_up(size_of::<ArenaPages>(), BCHUNK_SIZE);
    let bitmaps_count = 1 + ARENA_BIN_COUNT;
    let bitmaps_size = bitmaps_count * Bitmap::layout(slice_count).bytes;
    let size = base_size + bitmaps_size;
    (ReservedBytes::new(size), ReservedBytes::new(base_size))
}

pub(super) fn arena_info_slices_needed(
    slice_count: SliceCount,
    os_page_size: OsPageSize,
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
pub fn max_slice_count<P: Pal>() -> usize {
    let os_page_size = os::page_size_typed::<P>();
    let secure_guard_size = os::secure_guard_page_size::<P>();
    let mut slice_count = BITMAP_MAX_BIT_COUNT;
    while slice_count > BCHUNK_BITS {
        let Some(typed) = SliceCount::from_usize(slice_count) else {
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
    unsafe fn alloc_bitmap(&mut self, slice_count: SliceCount) -> *mut Bitmap {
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
    unsafe fn alloc_bbitmap(&mut self, slice_count: SliceCount) -> *mut BinnedBitmap {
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

    /// Initialize an [`ArenaPages`] bitmap table from the current cursor position.
    ///
    /// # Safety
    /// `dst` must point to live, exclusively writable [`ArenaPages`] storage, and the
    /// remaining cursor region must hold `1 + ARENA_BIN_COUNT` zeroed, aligned bitmaps.
    #[inline]
    unsafe fn init_arena_pages(&mut self, dst: *mut ArenaPages, slice_count: SliceCount) {
        unsafe {
            (*dst).pages = NonNull::new(self.alloc_bitmap(slice_count));
            for slot in &mut (*dst).pages_abandoned {
                *slot = NonNull::new(self.alloc_bitmap(slice_count));
            }
        }
    }
}

impl ArenaRef {
    /// Allocate and initialize one per-heap arena-page bitmap table for `self`.
    ///
    /// # Safety
    /// The allocator's main heap must be initialized; the caller owns publication
    /// or cleanup of the returned table.
    pub(super) unsafe fn alloc_pages_table<P: Pal>(self) -> Option<NonNull<ArenaPages>> {
        let slice_count = self.slice_count();
        let (alloc_size, bitmap_base) = arena_pages_size(slice_count);
        // SAFETY: allocator initialization keeps the main heap live; the matching
        // layout size requests zeroed BCHUNK-aligned writable table storage.
        let arena_pages = unsafe {
            heap_main::<P>().alloc_aligned_with_usable::<P>(alloc_size.get(), BCHUNK_SIZE, true)
        }?
        .ptr
        .cast::<ArenaPages>();
        let arena_pages_raw = arena_pages.as_ptr();
        // SAFETY: `arena_pages_size` places `bitmap_base..alloc_size` within the
        // returned BCHUNK-aligned zeroed allocation.
        let base = unsafe { arena_pages_raw.cast::<u8>().add(bitmap_base.get()) };
        alloc_debug_assert!((base as usize).is_multiple_of(BCHUNK_SIZE));
        let mut cursor = unsafe { MetadataCursor::new(base, alloc_size.get() - bitmap_base.get()) };
        unsafe { cursor.init_arena_pages(arena_pages_raw, slice_count) };
        Some(arena_pages)
    }
}

impl Subproc {
    /// # Safety
    /// `self` must remain live and exclusively owned for final teardown. No
    /// thread may concurrently inspect or mutate its arena registry, arenas, pages,
    /// or accounting. Every published arena prefix and OS MemId must remain valid;
    /// OS-owned arena backing must be releasable exactly once by this operation.
    pub(crate) unsafe fn destroy_all_arenas<P: Pal>(&self) {
        let arena_count = self.arena_count(Ordering::Relaxed);
        for arena_idx in ArenaIndex::iter_up_to(arena_count) {
            let Some(arena_ptr) = self.arena_at(arena_idx) else {
                continue;
            };
            self.arena_slot(arena_idx)
                .store(ptr::null_mut(), Ordering::Release);
            self.clear_arena_meta(arena_idx);
            let memid = arena_ptr.memid();
            if memid.is_os() {
                // SAFETY: this OS-owned arena was unlinked exactly once; its
                // live prefix provides matching base, size, MemId, and subproc
                // for final committed backing release.
                unsafe {
                    os::free_with_commit::<P>(
                        arena_ptr.start().as_ptr(),
                        arena_ptr.size().get(),
                        true,
                        memid,
                        Some(self),
                    );
                }
            }
        }
        let _ = self.arena_count_cell().compare_exchange(
            arena_count,
            0,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    /// # Safety
    /// `arena` must be a fully set-up but unpublished arena belonging to this
    /// subprocess, with no reference to it live: its index and subproc fields are
    /// written here until publication. Arena destruction must not race.
    pub(super) unsafe fn register_arena(&self, arena: *mut Arena) -> bool {
        // SAFETY: the caller's set-up arena has its slice count.
        alloc_debug_assert!(unsafe { (*arena).slice_count } > 0);

        let try_publish_slot = |arena_idx: ArenaIndex| -> bool {
            // SAFETY: before publication the caller exclusively owns this arena's
            // index field; release CAS publishes the fully initialized arena once,
            // and the published arena retains a live subproc pointer for the atomic count.
            unsafe {
                ptr::write(ptr::addr_of_mut!((*arena).index), arena_idx.get() as usize);
                if self
                    .arena_slot(arena_idx)
                    .compare_exchange(ptr::null_mut(), arena, Ordering::Release, Ordering::Relaxed)
                    .is_ok()
                {
                    self.set_arena_meta(arena_idx, (*arena).numa_node, (*arena).memid.is_pinned());
                    self.stats().arena_count.increase(1);
                    crate::pal::probe::arena_new(
                        arena.addr(),
                        size_of_slices((*arena).slice_count),
                    );
                    true
                } else {
                    false
                }
            }
        };

        let mut count = self.arena_count(Ordering::Relaxed);
        for arena_idx in ArenaIndex::iter_up_to(count) {
            if self.arena_at(arena_idx).is_none() && try_publish_slot(arena_idx) {
                return true;
            }
        }

        while count < MAX_ARENAS {
            let next_count = count + 1;
            // Acq-rel CAS reserves one new table slot under the registry protocol.
            match self.arena_count_cell().compare_exchange(
                count,
                next_count,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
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
            (*arena).subproc = None;
        }
        false
    }

    /// Initialize and publish an arena over caller-provided OS backing.
    ///
    /// # Safety
    /// `start` must be the exclusively owned, slice-aligned base of writable OS backing covering
    /// every requested slice; `memid` must describe that exact backing and its
    /// committed/zero/pinned state. Concurrent teardown is excluded; on success
    /// ownership transfers to the subproc registry, while failure leaves backing
    /// cleanup to the caller.
    pub(super) unsafe fn init_arena<P: Pal>(
        &'static self,
        start: OsMemPtr,
        slice_count: SliceCount,
        numa_node: NumaNode,
        memid: MemId,
    ) -> Option<ArenaRef> {
        let subproc_raw = NonNull::from(self);
        let start = start.as_ptr();
        let slice_count_usize = slice_count.get() as usize;
        alloc_debug_assert!((start as usize).is_multiple_of(ARENA_SLICE_ALIGN));
        alloc_debug_assert!(
            size_of_slices(slice_count_usize) >= crate::allocator::os::arena_min_size::<P>()
        );

        if slice_count_usize > BITMAP_MAX_BIT_COUNT {
            warning_message::<P>(format_args!(
                "cannot use OS memory since it is too large (size {} MiB, maximum is {} MiB)",
                size_of_slices(slice_count_usize) / (1024 * 1024),
                size_of_slices(BITMAP_MAX_BIT_COUNT) / (1024 * 1024)
            ));
            return None;
        }

        let os_page_size = os::page_size_typed::<P>();
        let secure_guard_size = os::secure_guard_page_size::<P>();
        let (info_slices, bitmap_base) =
            arena_info_slices_needed(slice_count, os_page_size, secure_guard_size);
        if slice_count_usize < info_slices + 1 {
            warning_message::<P>(format_args!(
                "cannot use OS memory since it is not large enough (size {} KiB, minimum required is {} KiB)",
                size_of_slices(slice_count_usize) / 1024,
                size_of_slices(info_slices + 1) / 1024
            ));
            return None;
        } else if info_slices >= ARENA_BCHUNK_BITS {
            warning_message::<P>(format_args!(
                "cannot use OS memory since it is too large with respect to the maximum object size (size {} MiB, meta-info slices {}, maximum object slices are {})",
                size_of_slices(slice_count_usize) / (1024 * 1024),
                info_slices,
                ARENA_BCHUNK_BITS
            ));
            return None;
        }

        // Set up through this raw pointer; the `ArenaRef` is made only once the
        // arena is published.
        let arena = start.cast::<Arena>();
        let mut committed_meta = 0usize;
        let mut decommitted_guard = 0usize;
        if !memid.initially_committed() {
            let mut commit_size = size_of_slices(info_slices);
            if !memid.is_pinned() {
                commit_size -= secure_guard_size;
            }
            let ok = unsafe { os::commit::<P>(arena.cast::<u8>(), commit_size) }.is_ok();
            if !ok {
                warning_message::<P>(format_args!("unable to commit meta-data for OS memory"));
                return None;
            }
            committed_meta = commit_size;
        } else if !memid.is_pinned() && secure_guard_size > 0 {
            // SAFETY: the committed unpinned backing covers all metadata slices;
            // decommit the trailing guard page of the metadata prefix. On
            // overcommit OSes, `reserve_os_arena` pre-adjusted out the initial
            // commit charge of zeroed memory, so avoid subtracting
            // `secure_guard_size` here.
            let guard_addr = unsafe {
                arena
                    .cast::<u8>()
                    .add(size_of_slices(info_slices) - secure_guard_size)
            };
            if os::has_overcommit::<P>() && memid.initially_zero() {
                unsafe { os::decommit_unaccounted::<P>(guard_addr, secure_guard_size) };
            } else if unsafe { os::decommit_effective::<P>(guard_addr, secure_guard_size) } {
                decommitted_guard = secure_guard_size;
            }
        }
        if !memid.initially_zero() {
            // SAFETY: metadata commitment succeeded and the caller's writable
            // backing covers the non-guard prefix being initialized to zero.
            unsafe {
                crate::pal::memset_fast::<P>(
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
            (*arena).subproc = Some(subproc_raw);
            (*arena).memid = memid;
            (*arena).slice_count = slice_count_usize;
            (*arena).info_slices = info_slices;
            // Caller passes the NUMA node the backing mapping was reserved for
            // (or `Any` for globally shared / donated arenas).
            (*arena).numa_node = numa_node;
            (*arena).purge_expire.clear(Ordering::Relaxed);
            (*arena).grown_slices.store(0, Ordering::Relaxed);
        }

        // SAFETY: the caller's slice-aligned live arena base and validated layout
        // place bitmap_base..info_bytes within the committed writable metadata prefix.
        let info_bytes = size_of_slices(info_slices);
        let base = unsafe { start.add(bitmap_base) };
        let mut cursor = unsafe { MetadataCursor::new(base, info_bytes - bitmap_base) };
        let (slices_free, slices_committed, slices_dirty);
        unsafe {
            slices_free = cursor.alloc_bbitmap(slice_count);
            slices_committed = cursor.alloc_bitmap(slice_count);
            slices_dirty = cursor.alloc_bitmap(slice_count);
            (*arena).slices_free = NonNull::new(slices_free);
            (*arena).slices_committed = NonNull::new(slices_committed);
            (*arena).slices_dirty = NonNull::new(slices_dirty);
            (*arena).slices_purge = NonNull::new(cursor.alloc_bitmap(slice_count));
            cursor.init_arena_pages(ptr::addr_of_mut!((*arena).pages_main), slice_count);
            (*arena).pages_meta = NonNull::new(cursor.alloc_array::<Page>(slice_count_usize));
        }

        // SAFETY: the bitmaps were just initialized in the committed metadata
        // prefix, which lives as long as the arena.
        let (slices_free, slices_committed, slices_dirty) = unsafe {
            (
                BinnedBitmap::from_raw(slices_free),
                Bitmap::from_raw(slices_committed),
                Bitmap::from_raw(slices_dirty),
            )
        };
        slices_free.init_set_range(info_slices, slice_count_usize - info_slices);
        if memid.initially_committed() {
            // MemId proves every backing slice was initially committed.
            slices_committed.init_set_range(0, slice_count_usize);
        }
        // Backing that did not start zeroed is dirty throughout. Otherwise only the
        // metadata itself is in use: `collapse_dense_regions` would leave it on base
        // pages if it did not count, and every thread reads the page metadata here.
        let used = if memid.initially_zero() {
            info_slices
        } else {
            slice_count_usize
        };
        slices_dirty.init_set_range(0, used);
        model_event!(
            CArena,
            arena.addr(),
            slice_count_usize,
            info_slices,
            os::has_overcommit::<P>(),
            memid.is_pinned(),
            memid.initially_zero(),
            memid.initially_committed(),
            options::purge_decommits::<P>()
        );

        // SAFETY: every prefix field, bitmap, page table, and backing-state
        // bit is initialized; the caller keeps subproc/output storage live while
        // register_arena performs the one release publication or rollback.
        if !unsafe { self.register_arena(arena) } {
            // Reconcile metadata commit / guard-page decommit charges before caller
            // releases the backing with its original `memid.initially_committed()`.
            let stats = self.stats();
            if committed_meta > 0 {
                stats.committed.decrease(committed_meta);
            }
            if decommitted_guard > 0 {
                stats.committed.adjust_increase(decommitted_guard);
            }
            return None;
        }
        // SAFETY: `register_arena` published the set-up arena.
        Some(unsafe { ArenaRef::from_published(NonNull::new_unchecked(arena)) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(not(miri))]
    use crate::allocator::arena::ARENA_SLICE_SIZE;
    #[cfg(not(miri))]
    use crate::test_pal::TestPal as P;

    #[cfg(not(miri))]
    #[test]
    fn the_largest_arena_fits_its_own_metadata_and_larger_reservations_are_refused() {
        unsafe {
            crate::allocator::init::process_init::<P>();
            let info_slices = |slice_count: usize| {
                arena_info_slices_needed(
                    crate::allocator::scalar::SliceCount::from_usize(slice_count).unwrap(),
                    os::page_size_typed::<P>(),
                    os::secure_guard_page_size::<P>(),
                )
                .0
            };
            let max = max_slice_count::<P>();
            assert!(max.is_multiple_of(BCHUNK_BITS));
            assert!(max <= BITMAP_MAX_BIT_COUNT);
            assert!(info_slices(max) < ARENA_BCHUNK_BITS);
            if max < BITMAP_MAX_BIT_COUNT {
                assert!(info_slices(max + BCHUNK_BITS) >= ARENA_BCHUNK_BITS);
            }
            // Refused before any memory is mapped for it.
            assert!(
                crate::allocator::arena::reserve_os_memory::<P>(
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
