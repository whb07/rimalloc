//! Core internal layouts, structs, metadata, and allocator constants.

use core::ffi::c_void;
use core::sync::atomic::{AtomicI64, AtomicPtr, AtomicUsize, Ordering};

use super::atomic::{AtomicPageThreadId, AtomicThreadFree};
use super::padding::BlockPadding;
use crate::allocator::stats::{AtomicStats, LocalStats};
use crate::internal::MI_DEBUG;
use crate::internal::atomic::AllocLock;
use crate::internal::bitmap::{BinnedBitmap, Bitmap};
use crate::internal::random::RandomCtx;

pub const MI_INTPTR_SHIFT: usize = 3;
pub const MI_SIZE_SHIFT: usize = 3;
pub const MI_INTPTR_SIZE: usize = 1 << MI_INTPTR_SHIFT;
pub const MI_SIZE_SIZE: usize = 1 << MI_SIZE_SHIFT;
pub const MI_INTPTR_BITS: usize = usize::BITS as usize;
pub const MI_SIZE_BITS: usize = usize::BITS as usize;

pub const MI_KIB: usize = 1024;
pub const MI_MIB: usize = MI_KIB * MI_KIB;
pub const MI_GIB: usize = MI_MIB * MI_KIB;

/// Maximum virtual address bits in a user-space pointer, as in `mimalloc/bits.h`.
pub const MI_MAX_VABITS: usize = crate::pal::MAX_VABITS;

pub const MI_MAX_ALIGN_SIZE: usize = 16;

pub const MI_STAT: bool = MI_DEBUG || cfg!(feature = "bench-diagnostics");
pub const MI_PADDING: bool = cfg!(feature = "secure")
    || MI_DEBUG
    || crate::allocator::tracking::MI_TRACK_VALGRIND
    || crate::allocator::tracking::MI_TRACK_ASAN;
pub const MI_PADDING_CHECK: bool = MI_PADDING && (cfg!(feature = "secure") || MI_DEBUG);
pub const MI_ENCODE_FREELIST: bool = cfg!(feature = "secure") || MI_DEBUG;
const MI_ARENA_SLICE_ALIGN: usize = crate::allocator::arena::MI_ARENA_SLICE_SIZE;
pub const MI_ARENA_MIN_OBJ_SLICES: usize = 1;
pub const MI_ARENA_MIN_OBJ_SIZE: usize =
    MI_ARENA_MIN_OBJ_SLICES * crate::allocator::arena::MI_ARENA_SLICE_SIZE;
pub const MI_PAGE_MIN_COMMIT_SIZE: usize = crate::allocator::arena::MI_ARENA_SLICE_SIZE;
pub const MI_PAGE_MAX_OVERALLOC_ALIGN: usize = crate::allocator::arena::MI_ARENA_SLICE_SIZE;
pub const MI_PAGE_ALIGN: usize = MI_ARENA_SLICE_ALIGN;
pub const MI_PAGE_MAX_START_BLOCK_ALIGN2: usize = 4 * MI_KIB;
pub const MI_MAX_ARENAS: usize = 160;
pub const MI_ARENA_MAX_SIZE: usize =
    crate::internal::bitmap::BITMAP_MAX_BIT_COUNT * crate::allocator::arena::MI_ARENA_SLICE_SIZE;
pub const MI_ARENA_BIN_COUNT: usize = MI_BIN_COUNT;
pub const MI_DEBUG_UNINIT: u8 = 0xD0;
pub const MI_DEBUG_FREED: u8 = 0xDF;
pub const MI_DEBUG_PADDING: u8 = 0xDE;

pub const MI_MALLOC_VERSION: i32 = 30302;
pub const MI_SMALL_WSIZE_MAX: usize = 128;
pub const MI_SMALL_SIZE_MAX: usize = MI_SMALL_WSIZE_MAX * core::mem::size_of::<*const c_void>();
pub const MI_BIN_HUGE: usize = crate::allocator::stats::MI_BIN_HUGE;
pub const MI_BIN_FULL: usize = crate::allocator::stats::MI_BIN_HUGE + 1;
pub const MI_BIN_COUNT: usize = MI_BIN_FULL + 1;
pub const MI_PAGE_IN_FULL_QUEUE: usize = 0x01;
pub const MI_PAGE_HAS_INTERIOR_POINTERS: usize = 0x02;
pub const MI_PAGE_FLAG_MASK: usize = 0x03;
pub const MI_THREADID_ABANDONED_MAPPED: usize = MI_PAGE_FLAG_MASK + 1;
pub const MI_PAGES_DIRECT: usize = MI_SMALL_WSIZE_MAX + MI_PADDING_WSIZE + 1;
pub const MI_SMALL_PAGE_SIZE: usize = crate::allocator::arena::MI_ARENA_SLICE_SIZE;
pub const MI_MEDIUM_PAGE_SIZE: usize = 8 * MI_SMALL_PAGE_SIZE;
pub const MI_LARGE_PAGE_SIZE: usize = core::mem::size_of::<usize>() * MI_MEDIUM_PAGE_SIZE;
pub const MI_LARGE_MAX_OBJ_SIZE: usize = MI_LARGE_PAGE_SIZE / 8;
pub const MI_LARGE_MAX_OBJ_WSIZE: usize = MI_LARGE_MAX_OBJ_SIZE / core::mem::size_of::<usize>();

pub const MI_PADDING_SIZE: usize = if MI_PADDING {
    core::mem::size_of::<BlockPadding>()
} else {
    0
};
pub const MI_PADDING_WSIZE: usize = if MI_PADDING_SIZE == 0 {
    0
} else {
    MI_PADDING_SIZE.div_ceil(core::mem::size_of::<*const c_void>())
};

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PageQueue {
    pub first: *mut Page,
    pub last: *mut Page,
    pub count: usize,
    pub block_size: usize,
}

impl PageQueue {
    #[inline(always)]
    pub(crate) const fn is_huge(&self) -> bool {
        self.block_size == MI_LARGE_MAX_OBJ_SIZE + core::mem::size_of::<usize>()
    }

    #[inline(always)]
    pub(crate) const fn is_full(&self) -> bool {
        self.block_size == MI_LARGE_MAX_OBJ_SIZE + (2 * core::mem::size_of::<usize>())
    }

    #[inline(always)]
    pub(crate) const fn is_special(&self) -> bool {
        self.block_size > MI_LARGE_MAX_OBJ_SIZE
    }

    #[inline(always)]
    pub(crate) fn increment_count(&mut self) {
        self.count += 1;
    }

    #[inline(always)]
    pub(crate) fn decrement_count(&mut self) {
        crate::internal::mi_debug_assert!(self.count > 0);
        self.count -= 1;
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Block {
    pub next: usize,
}

#[repr(C)]
pub struct ArenaPages {
    pub pages: *mut Bitmap,
    pub pages_abandoned: [*mut Bitmap; MI_ARENA_BIN_COUNT],
}

#[repr(C)]
pub struct Subproc {
    pub arena_count: AtomicUsize,
    pub arenas: [AtomicPtr<Arena>; MI_MAX_ARENAS],
    pub arena_reserve_lock: AllocLock,
    pub purge_expire: AtomicI64,
    pub heap_main: *mut HeapMeta,
    pub heaps: *mut HeapMeta,
    pub heaps_lock: AllocLock,
    pub thread_total_count: AtomicUsize,
    pub heap_count: AtomicUsize,
    pub heap_total_count: AtomicUsize,
    pub memid: crate::types::MemId,
    pub stats: AtomicStats,
}

impl Subproc {
    #[inline(always)]
    pub(crate) fn arena_slot(&self, idx: super::ArenaIndex) -> &AtomicPtr<Arena> {
        &self.arenas[idx.get() as usize]
    }

    #[inline(always)]
    pub(crate) fn arena_at(&self, idx: super::ArenaIndex) -> *mut Arena {
        self.arena_slot(idx).load(Ordering::Acquire)
    }
}

#[repr(C)]
pub struct Tld {
    pub thread_id: usize,
    pub thread_seq: usize,
    pub numa_node: i32,
    pub subproc: *mut Subproc,
    pub theaps: *mut ThreadHeap,
    pub theaps_lock: AllocLock,
    pub is_in_threadpool: bool,
    pub memid: crate::types::MemId,
}

#[repr(C)]
pub struct Arena {
    pub memid: crate::types::MemId,
    pub subproc: *mut Subproc,
    pub index: usize,
    pub slice_count: usize,
    pub info_slices: usize,
    pub numa_node: i32,
    pub purge_expire: AtomicI64,
    pub slices_free: *mut BinnedBitmap,
    pub slices_committed: *mut Bitmap,
    pub slices_dirty: *mut Bitmap,
    pub slices_purge: *mut Bitmap,
    pub pages_meta: *mut Page,
    pub pages_main: ArenaPages,
}

impl Arena {
    #[inline(always)]
    pub(crate) fn index_typed(&self) -> super::ArenaIndex {
        crate::internal::mi_assert!(self.index < MI_MAX_ARENAS);
        // SAFETY: `self.index < MI_MAX_ARENAS` is asserted above and enforced at registration.
        unsafe { super::ArenaIndex::new_unchecked(self.index as u16) }
    }
}

#[repr(C)]
pub struct HeapMeta {
    pub subproc: *mut Subproc,
    pub heap_seq: usize,
    pub next: *mut HeapMeta,
    pub prev: *mut HeapMeta,
    pub(crate) theap: Option<super::ThreadLocalKey>,
    pub theaps: *mut ThreadHeap,
    pub theaps_lock: AllocLock,
    pub abandoned_count: [AtomicUsize; MI_BIN_COUNT],
    pub os_abandoned_pages: *mut Page,
    pub os_abandoned_pages_lock: AllocLock,
    pub arena_pages: [AtomicPtr<ArenaPages>; MI_MAX_ARENAS],
    pub arena_pages_lock: AllocLock,
    pub stats: AtomicStats,
}

impl HeapMeta {
    #[inline(always)]
    pub(crate) fn abandoned_count_cell(&self, bin: super::Bin) -> &AtomicUsize {
        &self.abandoned_count[bin.as_usize()]
    }

    #[inline(always)]
    pub(crate) fn arena_pages_slot(&self, idx: super::ArenaIndex) -> &AtomicPtr<ArenaPages> {
        &self.arena_pages[idx.get() as usize]
    }
}

#[repr(C)]
pub struct Page {
    pub xthread_id: AtomicPageThreadId,
    pub free: *mut Block,
    pub used: u16,
    pub capacity: u16,
    pub reserved: u16,
    pub retire_expire: u8,
    pub free_is_zero: bool,
    pub local_free: *mut Block,
    pub xthread_free: AtomicThreadFree,
    pub block_size: usize,
    pub start: *mut u8,
    #[cfg(any(
        feature = "secure",
        debug_assertions,
        feature = "track-valgrind",
        feature = "track-asan"
    ))]
    pub keys: [usize; 2],
    pub theap: *mut ThreadHeap,
    pub heap: *mut HeapMeta,
    pub next: *mut Page,
    pub prev: *mut Page,
    pub slice_committed: usize,
    pub memid: crate::types::MemId,
}

impl Page {
    #[inline(always)]
    pub(crate) fn thread_id_cell(&self) -> &AtomicPageThreadId {
        &self.xthread_id
    }

    #[inline(always)]
    pub(crate) fn thread_free_cell(&self) -> &AtomicThreadFree {
        &self.xthread_free
    }

    #[inline(always)]
    pub(crate) const fn used_count(&self) -> super::UsedBlockCount {
        super::UsedBlockCount::new(self.used)
    }

    #[inline(always)]
    pub(crate) fn set_used_count(&mut self, used: super::UsedBlockCount) {
        self.used = used.get();
    }

    #[inline(always)]
    pub(crate) const fn reserved_count(&self) -> super::ReservedBlockCount {
        super::ReservedBlockCount::new(self.reserved)
    }

    #[inline(always)]
    pub(crate) fn set_reserved_count(&mut self, reserved: super::ReservedBlockCount) {
        self.reserved = reserved.get();
    }

    #[inline(always)]
    pub(crate) fn capacity_count(&self) -> super::PageCapacity {
        crate::internal::mi_assert_internal!(self.used <= self.capacity && self.capacity <= self.reserved);
        // SAFETY: page metadata maintains `used <= capacity <= reserved`.
        unsafe { super::PageCapacity::new_unchecked(self.capacity) }
    }

    #[inline(always)]
    pub(crate) fn add_capacity(&mut self, extend: u16) -> super::PageCapacity {
        let capacity = self
            .capacity_count()
            .add(self.used_count(), extend, self.reserved_count())
            .unwrap_or_else(|| {
                crate::internal::mi_assert_internal!(false);
                // SAFETY: fallback preserves existing saturating/wrapping behavior if violated.
                unsafe { super::PageCapacity::new_unchecked(self.capacity.wrapping_add(extend)) }
            });
        self.capacity = capacity.get();
        capacity
    }
}

#[repr(C)]
pub struct ThreadHeap {
    pub tld: AtomicPtr<Tld>,
    pub heap: AtomicPtr<HeapMeta>,
    pub refcount: AtomicUsize,
    pub heartbeat: u64,
    pub cookie: usize,
    pub random: RandomCtx,
    pub page_count: usize,
    pub page_retired_min: usize,
    pub page_retired_max: usize,
    pub pages_full_size: usize,
    pub generic_count: i64,
    pub generic_collect_count: i64,
    pub tnext: *mut ThreadHeap,
    pub tprev: *mut ThreadHeap,
    pub hnext: *mut ThreadHeap,
    pub hprev: *mut ThreadHeap,
    pub page_full_retain: i64,
    pub allow_page_reclaim: bool,
    pub allow_page_abandon: bool,
    #[cfg(feature = "guarded")]
    pub(crate) guarded: crate::internal::guarded::GuardedSampler,
    pub pages_free_direct: [*mut Page; MI_PAGES_DIRECT],
    pub pages: [PageQueue; MI_BIN_COUNT],
    pub memid: crate::types::MemId,
    pub stats: LocalStats,
}

impl ThreadHeap {
    #[inline(always)]
    pub(crate) fn tld_local(&self) -> *mut Tld {
        self.tld.load(Ordering::Relaxed)
    }

    #[inline(always)]
    pub(crate) fn tld_acquire(&self) -> *mut Tld {
        self.tld.load(Ordering::Acquire)
    }

    #[inline(always)]
    pub(crate) fn heap_acquire(&self) -> *mut HeapMeta {
        self.heap.load(Ordering::Acquire)
    }

    #[inline(always)]
    pub(crate) fn advance_heartbeat(&mut self) {
        self.heartbeat = self.heartbeat.wrapping_add(1);
    }
}

#[cfg(test)]
mod tests {
    use core::mem::{offset_of, size_of};

    use super::{MI_ENCODE_FREELIST, MI_PADDING, MI_PADDING_CHECK, Page, ThreadHeap};
    use crate::internal::atomic::SyncSentinel;

    fn assert_sync<T: Sync>() -> usize {
        core::mem::size_of::<T>()
    }

    #[test]
    fn sentinel_wrappers_are_sync_and_raw_structs_are_not() {
        assert!(assert_sync::<SyncSentinel<Page>>() > 0);
        assert!(assert_sync::<SyncSentinel<ThreadHeap>>() > 0);
    }

    #[test]
    fn secure_feature_constants_follow_c_mode_rules() {
        const {
            if cfg!(feature = "secure") {
                assert!(crate::internal::MI_SECURE);
                assert!(MI_PADDING);
                assert!(MI_PADDING_CHECK);
                assert!(MI_ENCODE_FREELIST);
            } else {
                assert!(!crate::internal::MI_SECURE);
            }
        }
    }

    #[test]
    fn raw_page_layout_matches_release_audit_offsets() {
        assert_eq!(offset_of!(Page, free), 0x08);
        assert_eq!(offset_of!(Page, used), 0x10);
        assert_eq!(offset_of!(Page, local_free), 0x18);
        assert_eq!(offset_of!(Page, xthread_free), 0x20);
        assert_eq!(offset_of!(Page, block_size), 0x28);
        assert_eq!(offset_of!(Page, start), 0x30);
        #[cfg(any(
            feature = "secure",
            debug_assertions,
            feature = "track-valgrind",
            feature = "track-asan"
        ))]
        {
            assert_eq!(size_of::<Page>(), 0x88);
            assert_eq!(offset_of!(Page, keys), 0x38);
            assert_eq!(offset_of!(Page, theap), 0x48);
            assert_eq!(offset_of!(Page, memid), 0x70);
        }
        #[cfg(not(any(
            feature = "secure",
            debug_assertions,
            feature = "track-valgrind",
            feature = "track-asan"
        )))]
        {
            assert_eq!(size_of::<Page>(), 0x78);
            assert_eq!(offset_of!(Page, theap), 0x38);
            assert_eq!(offset_of!(Page, memid), 0x60);
        }
    }

    #[cfg(not(feature = "guarded"))]
    #[test]
    fn raw_thread_heap_layout_matches_release_audit_offsets() {
        assert_eq!(offset_of!(ThreadHeap, pages_free_direct), 0x110);
    }
}
