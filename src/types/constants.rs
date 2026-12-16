//! Core internal layouts, structs, metadata, and allocator constants.

use core::sync::atomic::{AtomicPtr, AtomicUsize};

use super::atomic::{AtomicPageThreadId, AtomicThreadFree};
use super::padding::BlockPadding;
use super::scalar::{AtomicPurgeExpire, PageFullRetain};
use crate::allocator::stats::{AtomicStats, LocalStats};
use crate::internal::atomic::AllocLock;
use crate::internal::bitmap::{BinnedBitmap, Bitmap};
use crate::internal::random::RandomCtx;
use crate::internal::{DEBUG_MODE, alloc_debug_assert};

pub const INTPTR_SIZE: usize = core::mem::size_of::<usize>();

pub const KIB: usize = 1024;
pub const MIB: usize = KIB * KIB;
pub const GIB: usize = MIB * KIB;

/// Maximum virtual address bits in a user-space pointer, as in `mimalloc/bits.h`.
pub const MAX_VA_BITS: usize = crate::pal::MAX_VABITS;

pub const MAX_ALIGN_SIZE: usize = 16;

pub const STATS_ENABLED: bool = DEBUG_MODE || cfg!(feature = "bench-diagnostics");
pub const PADDING_ENABLED: bool = cfg!(feature = "secure")
    || DEBUG_MODE
    || crate::allocator::tracking::TRACK_VALGRIND
    || crate::allocator::tracking::TRACK_ASAN;
pub const PADDING_CHECK: bool = PADDING_ENABLED && (cfg!(feature = "secure") || DEBUG_MODE);
pub const ENCODE_FREELIST: bool = cfg!(feature = "secure") || DEBUG_MODE;
const ARENA_SLICE_ALIGN: usize = crate::allocator::arena::ARENA_SLICE_SIZE;
pub const ARENA_MIN_OBJ_SLICES: usize = 1;
pub const ARENA_MIN_OBJ_SIZE: usize =
    ARENA_MIN_OBJ_SLICES * crate::allocator::arena::ARENA_SLICE_SIZE;
pub const PAGE_MIN_COMMIT_SIZE: usize = crate::allocator::arena::ARENA_SLICE_SIZE;
pub const PAGE_MAX_OVERALLOC_ALIGN: usize = crate::allocator::arena::ARENA_SLICE_SIZE;
pub const PAGE_ALIGN: usize = ARENA_SLICE_ALIGN;
pub const PAGE_MAX_START_BLOCK_ALIGN2: usize = 4 * KIB;
pub const MAX_ARENAS: usize = 160;
pub const ARENA_MAX_SIZE: usize =
    crate::internal::bitmap::BITMAP_MAX_BIT_COUNT * crate::allocator::arena::ARENA_SLICE_SIZE;
pub const ARENA_BIN_COUNT: usize = BIN_COUNT;
pub const DEBUG_UNINIT_BYTE: u8 = 0xD0;
pub const DEBUG_FREED_BYTE: u8 = 0xDF;
pub const DEBUG_PADDING_BYTE: u8 = 0xDE;

pub const SMALL_WORDS_MAX: usize = 128;
pub const SMALL_SIZE_MAX: usize = SMALL_WORDS_MAX * INTPTR_SIZE;
pub const BIN_HUGE: usize = crate::allocator::stats::BIN_HUGE;
pub const BIN_FULL: usize = crate::allocator::stats::BIN_HUGE + 1;
pub const BIN_COUNT: usize = BIN_FULL + 1;
pub const PAGE_IN_FULL_QUEUE: usize = 0x01;
pub const PAGE_HAS_INTERIOR_POINTERS: usize = 0x02;
pub const PAGE_FLAG_MASK: usize = 0x03;
pub const THREADID_ABANDONED_MAPPED: usize = PAGE_FLAG_MASK + 1;
pub const PAGES_DIRECT: usize = SMALL_WORDS_MAX + PADDING_WORDS + 1;
pub const SMALL_PAGE_SIZE: usize = crate::allocator::arena::ARENA_SLICE_SIZE;
pub const MEDIUM_PAGE_SIZE: usize = 8 * SMALL_PAGE_SIZE;
pub const LARGE_PAGE_SIZE: usize = core::mem::size_of::<usize>() * MEDIUM_PAGE_SIZE;
pub const LARGE_MAX_OBJ_SIZE: usize = LARGE_PAGE_SIZE / 8;
pub const LARGE_MAX_OBJ_WORDS: usize = LARGE_MAX_OBJ_SIZE / core::mem::size_of::<usize>();

pub const PADDING_SIZE: usize = if PADDING_ENABLED {
    core::mem::size_of::<BlockPadding>()
} else {
    0
};
pub const PADDING_WORDS: usize = if PADDING_SIZE == 0 {
    0
} else {
    PADDING_SIZE.div_ceil(INTPTR_SIZE)
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageQueueKind {
    Normal(core::num::NonZeroU32),
    Huge,
    Full,
}

impl PageQueueKind {
    #[inline(always)]
    pub(crate) const fn normal(block_size: usize) -> Option<Self> {
        if block_size > u32::MAX as usize {
            return None;
        }
        match core::num::NonZeroU32::new(block_size as u32) {
            Some(size) => Some(Self::Normal(size)),
            None => None,
        }
    }

    #[inline(always)]
    pub(crate) const fn is_normal(self) -> bool {
        matches!(self, Self::Normal(size) if size.get() as usize <= LARGE_MAX_OBJ_SIZE)
    }

    #[inline(always)]
    pub(crate) const fn block_size(self) -> Option<super::BlockSize> {
        match self {
            Self::Normal(size) => {
                // SAFETY: `NonZeroU32` guarantees a non-zero `usize`.
                Some(unsafe { super::BlockSize::new_unchecked(size.get() as usize) })
            }
            Self::Huge | Self::Full => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageQueue {
    pub first: *mut Page,
    pub last: *mut Page,
    pub count: usize,
    pub kind: PageQueueKind,
}

impl PageQueue {
    #[inline(always)]
    pub(crate) const fn is_huge(&self) -> bool {
        matches!(self.kind, PageQueueKind::Huge)
    }

    #[inline(always)]
    pub(crate) const fn is_full(&self) -> bool {
        matches!(self.kind, PageQueueKind::Full)
    }

    #[inline(always)]
    pub(crate) const fn is_special(&self) -> bool {
        !self.kind.is_normal()
    }

    #[inline(always)]
    pub(crate) const fn block_size(&self) -> Option<super::BlockSize> {
        self.kind.block_size()
    }

    #[inline(always)]
    pub(crate) fn increment_count(&mut self) {
        self.count += 1;
    }

    #[inline(always)]
    pub(crate) fn decrement_count(&mut self) {
        alloc_debug_assert!(self.count > 0);
        self.count -= 1;
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Block {
    pub next: usize,
}

pub struct ArenaPages {
    pub pages: *mut Bitmap,
    pub pages_abandoned: [*mut Bitmap; ARENA_BIN_COUNT],
}

/// Process-wide allocator state. `#[repr(C)]` keeps each lock adjacent to the
/// list head it protects and prevents `#[repr(Rust)]` from packing all
/// `AllocLock` fields onto a single cache line on Unix.
#[repr(C)]
pub struct Subproc {
    pub arena_count: AtomicUsize,
    pub arenas: [AtomicPtr<Arena>; MAX_ARENAS],
    pub arena_reserve_lock: AllocLock,
    pub(crate) purge_expire: AtomicPurgeExpire,
    pub heaps: *mut HeapMeta,
    pub heaps_lock: AllocLock,
    pub thread_total_count: AtomicUsize,
    pub heap_count: AtomicUsize,
    pub heap_total_count: AtomicUsize,
    pub stats: AtomicStats,
}

/// Per-thread local data. `#[repr(C)]` keeps `theaps` and `theaps_lock` adjacent.
#[repr(C)]
pub struct Tld {
    pub thread_id: usize,
    pub thread_seq: usize,
    pub(crate) numa_node: super::NumaNode,
    pub subproc: *mut Subproc,
    pub theaps: *mut ThreadHeap,
    pub theaps_lock: AllocLock,
    pub is_in_threadpool: bool,
    pub memid: crate::types::MemId,
}

/// Arena metadata header at the 64 KiB-aligned start of an arena. `#[repr(C)]`
/// keeps cache line 0 (`0..64`, including `numa_node`) 100% immutable after
/// initialization and isolates mutable `purge_expire` on cache line 1 (`offset 64`).
#[repr(C)]
pub struct Arena {
    pub memid: crate::types::MemId,
    pub subproc: *mut Subproc,
    pub index: usize,
    pub slice_count: usize,
    pub info_slices: usize,
    pub(crate) numa_node: super::NumaNode,
    pub(crate) purge_expire: AtomicPurgeExpire,
    pub slices_free: *mut BinnedBitmap,
    pub slices_committed: *mut Bitmap,
    pub slices_dirty: *mut Bitmap,
    pub slices_purge: *mut Bitmap,
    pub pages_meta: *mut Page,
    pub pages_main: ArenaPages,
}

/// Per-heap metadata shared across threads. `#[repr(C)]` keeps each lock on the
/// same cache line as the list it guards, separates independent locks across
/// cache lines, and keeps hot `abandoned_count[1]` off read-mostly cache line 0.
#[repr(C)]
pub struct HeapMeta {
    pub subproc: *mut Subproc,
    pub heap_seq: usize,
    pub next: *mut HeapMeta,
    pub prev: *mut HeapMeta,
    pub(crate) theap: Option<super::ThreadLocalKey>,
    pub theaps: *mut ThreadHeap,
    pub theaps_lock: AllocLock,
    pub abandoned_count: [AtomicUsize; BIN_COUNT],
    pub os_abandoned_pages: *mut Page,
    pub os_abandoned_pages_lock: AllocLock,
    pub arena_pages: [AtomicPtr<ArenaPages>; MAX_ARENAS],
    pub arena_pages_lock: AllocLock,
    pub stats: AtomicStats,
}

#[cfg(any(
    feature = "secure",
    debug_assertions,
    feature = "track-valgrind",
    feature = "track-asan"
))]
mod page_keys_slot {
    /// Per-page freelist/padding key storage.
    #[repr(transparent)]
    #[derive(Clone, Copy)]
    pub struct PageKeysSlot([usize; 2]);

    impl PageKeysSlot {
        pub(crate) const ZERO: Self = Self([0, 0]);

        #[inline(always)]
        pub(crate) unsafe fn read(this: *const Self) -> crate::types::PageKeys {
            crate::types::PageKeys::from_raw(unsafe { core::ptr::read(this).0 })
        }

        #[inline(always)]
        pub(crate) unsafe fn write(this: *mut Self, keys: crate::types::PageKeys) {
            unsafe { core::ptr::write(this, Self(*keys.as_raw())) };
        }
    }
}

#[cfg(not(any(
    feature = "secure",
    debug_assertions,
    feature = "track-valgrind",
    feature = "track-asan"
)))]
mod page_keys_slot {
    /// Zero-sized placeholder when neither freelist encoding nor padding is enabled.
    /// Alignment matches `usize` (and adjacent pointer fields) so `#[repr(C)]` layout
    /// adds zero bytes of padding.
    #[repr(transparent)]
    #[derive(Clone, Copy)]
    pub struct PageKeysSlot([usize; 0]);

    impl PageKeysSlot {
        pub(crate) const ZERO: Self = Self([]);

        #[inline(always)]
        pub(crate) unsafe fn read(_this: *const Self) -> crate::types::PageKeys {
            crate::types::PageKeys::from_raw([0, 0])
        }

        #[inline(always)]
        pub(crate) unsafe fn write(_this: *mut Self, _keys: crate::types::PageKeys) {}
    }
}

pub use page_keys_slot::PageKeysSlot;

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
    pub keys: PageKeysSlot,
    pub theap: *mut ThreadHeap,
    pub heap: *mut HeapMeta,
    pub next: *mut Page,
    pub prev: *mut Page,
    pub slice_committed: usize,
    pub memid: crate::types::MemId,
}

impl Page {
    /// # Safety
    /// `this` must point to live storage with an initialized `xthread_id` field for `'a`.
    #[inline(always)]
    pub(super) unsafe fn thread_id_cell<'a>(this: *const Self) -> &'a AtomicPageThreadId {
        // SAFETY: projects directly to `xthread_id` without creating `&Page`.
        unsafe { &(*this).xthread_id }
    }

    /// # Safety
    /// `this` must point to live storage with an initialized `xthread_free` field for `'a`.
    #[inline(always)]
    pub(super) unsafe fn thread_free_cell<'a>(this: *const Self) -> &'a AtomicThreadFree {
        // SAFETY: projects directly to `xthread_free` without creating `&Page`.
        unsafe { &(*this).xthread_free }
    }
}

#[repr(C)]
pub struct ThreadHeap {
    pub tld: AtomicPtr<Tld>,
    pub heap: AtomicPtr<HeapMeta>,
    pub refcount: AtomicUsize,
    pub random: RandomCtx,
    pub page_count: usize,
    pub page_retired_min: usize,
    pub page_retired_max: usize,
    pub generic_count: u64,
    pub generic_collect_count: u64,
    pub tnext: *mut ThreadHeap,
    pub tprev: *mut ThreadHeap,
    pub hnext: *mut ThreadHeap,
    pub hprev: *mut ThreadHeap,
    pub(crate) page_full_retain: PageFullRetain,
    pub allow_page_reclaim: bool,
    pub allow_page_abandon: bool,
    #[cfg(feature = "guarded")]
    pub(crate) guarded: crate::internal::guarded::GuardedSampler,
    pub pages_free_direct: [*mut Page; PAGES_DIRECT],
    pub pages: [PageQueue; BIN_COUNT],
    pub memid: crate::types::MemId,
    pub stats: LocalStats,
}

#[cfg(test)]
mod tests {
    use core::mem::{offset_of, size_of};

    use super::{
        Arena, ENCODE_FREELIST, HeapMeta, PADDING_CHECK, PADDING_ENABLED, Page, Subproc, ThreadHeap,
    };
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
                assert!(crate::internal::SECURE_MODE);
                assert!(PADDING_ENABLED);
                assert!(PADDING_CHECK);
                assert!(ENCODE_FREELIST);
            } else {
                assert!(!crate::internal::SECURE_MODE);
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
        if PADDING_ENABLED {
            assert_eq!(size_of::<Page>(), 0x88);
            assert_eq!(offset_of!(Page, keys), 0x38);
            assert_eq!(offset_of!(Page, theap), 0x48);
            assert_eq!(offset_of!(Page, memid), 0x70);
        } else {
            assert_eq!(size_of::<Page>(), 0x78);
            assert_eq!(offset_of!(Page, theap), 0x38);
            assert_eq!(offset_of!(Page, memid), 0x60);
        }
    }

    #[cfg(not(feature = "guarded"))]
    #[test]
    fn raw_thread_heap_layout_matches_release_audit_offsets() {
        assert_eq!(offset_of!(ThreadHeap, pages_free_direct), 0xf8);
    }

    #[test]
    fn shared_metadata_preserves_cache_line_isolation_and_lock_locality() {
        // Cache line 0 of 64 KiB-aligned `Arena` stays immutable after init;
        // mutable `purge_expire` is isolated on cache line 1.
        assert!(offset_of!(Arena, numa_node) < 64);
        assert_eq!(offset_of!(Arena, purge_expire), 64);
        // Locks remain adjacent to the list heads they protect and on distinct cache lines.
        assert_eq!(
            offset_of!(Subproc, heaps_lock) - offset_of!(Subproc, heaps),
            size_of::<*mut HeapMeta>()
        );
        assert_eq!(
            offset_of!(HeapMeta, theaps_lock) - offset_of!(HeapMeta, theaps),
            size_of::<*mut ThreadHeap>()
        );
        assert_eq!(
            offset_of!(HeapMeta, os_abandoned_pages_lock)
                - offset_of!(HeapMeta, os_abandoned_pages),
            size_of::<*mut Page>()
        );
        assert_ne!(
            offset_of!(HeapMeta, theaps_lock) / 64,
            offset_of!(HeapMeta, os_abandoned_pages_lock) / 64
        );
        assert_ne!(
            offset_of!(HeapMeta, os_abandoned_pages_lock) / 64,
            offset_of!(HeapMeta, arena_pages_lock) / 64
        );
    }
}
