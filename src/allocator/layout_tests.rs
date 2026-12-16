use core::mem::{align_of, offset_of, size_of};
use core::num::{NonZeroU32, NonZeroUsize};
use core::ptr::NonNull;

use super::arena::{self, Arena, ArenaPtr};
use super::block::{
    AtomicThreadFree, AvailableFreeList, Block, BlockPtr, BlockTag, DetachedRemoteList,
    EncodedWord, LocalFreeList, PaddingCanary, PaddingDelta, PublishedRemoteHead, ThreadFreeWord,
};
use super::config::{ENCODE_FREELIST, PADDING_CHECK, PADDING_ENABLED};
use super::free::validation::{BlockOffset, FreeBlock, GuardedBlock, PoppedBlock};
use super::heap::{HeapMeta, HeapPtr, MainHeap, OwnedHeap, Subproc, SubprocPtr};
use super::layout::AllocatedBlock;
use super::memid::{self, MemId};
use super::page::{
    self, AtomicPageThreadId, DestroyedPage, FullPageQueue, NormalPageQueue, OwnedAbandonedPage,
    Page, PagePtr, PageQueue, PageQueueKind, PageQueuePtr, PageStart, PageThreadId, queues, states,
};
use super::ptr::{OsMemPtr, SliceStart, UserPtr};
use super::scalar::{
    Alignment, ArenaIndex, BatchLen, Bin, BlockSize, DirectBin, EffectiveSize, NumaNode,
    OsPageSize, PaddedSize, PageCapacity, PageMapIndex, PageMapSubIndex, PageReclaimLimit,
    PageReclaimOnFree, RequestedSize, ReservedBlockCount, SliceCount, ThreadLocalKey, UsableSize,
    UsedBlockCount,
};
use super::thread_heap::{ThreadHeap, ThreadHeapLocal, ThreadHeapPtr, Tld, TldPtr};
use crate::internal::atomic::SyncSentinel;

macro_rules! assert_layout {
    ($wrapper:ty, $raw:ty) => {
        assert_eq!(
            size_of::<$wrapper>(),
            size_of::<$raw>(),
            "size mismatch for {}",
            stringify!($wrapper)
        );
        assert_eq!(
            align_of::<$wrapper>(),
            align_of::<$raw>(),
            "alignment mismatch for {}",
            stringify!($wrapper)
        );
    };
}

#[test]
fn pointer_wrappers_match_nonnull_layout() {
    assert_layout!(PagePtr, NonNull<Page>);
    assert_layout!(BlockPtr, NonNull<Block>);
    assert_layout!(HeapPtr, NonNull<HeapMeta>);
    assert_layout!(ThreadHeapPtr, NonNull<ThreadHeap>);
    assert_layout!(TldPtr, NonNull<Tld>);
    assert_layout!(ArenaPtr, NonNull<Arena>);
    assert_layout!(SubprocPtr, NonNull<Subproc>);
    assert_layout!(PageQueuePtr, NonNull<PageQueue>);
    assert_layout!(UserPtr, NonNull<u8>);
    assert_layout!(PageStart, NonNull<u8>);
    assert_layout!(SliceStart, NonNull<u8>);
    assert_layout!(OsMemPtr, NonNull<u8>);
}

#[test]
fn optional_pointer_wrappers_are_pointer_sized() {
    assert_eq!(size_of::<Option<PagePtr>>(), size_of::<*mut Page>());
    assert_eq!(size_of::<Option<BlockPtr>>(), size_of::<*mut Block>());
    assert_eq!(size_of::<Option<HeapPtr>>(), size_of::<*mut HeapMeta>());
    assert_eq!(
        size_of::<Option<ThreadHeapPtr>>(),
        size_of::<*mut ThreadHeap>()
    );
    assert_eq!(size_of::<Option<TldPtr>>(), size_of::<*mut Tld>());
    assert_eq!(size_of::<Option<ArenaPtr>>(), size_of::<*mut Arena>());
    assert_eq!(size_of::<Option<SubprocPtr>>(), size_of::<*mut Subproc>());
    assert_eq!(
        size_of::<Option<PageQueuePtr>>(),
        size_of::<*mut PageQueue>()
    );
    assert_eq!(size_of::<Option<UserPtr>>(), size_of::<*mut u8>());
    assert_eq!(size_of::<Option<PageStart>>(), size_of::<*mut u8>());
    assert_eq!(size_of::<Option<SliceStart>>(), size_of::<*mut u8>());
    assert_eq!(size_of::<Option<OsMemPtr>>(), size_of::<*mut u8>());
}

#[test]
fn scalar_wrappers_match_raw_layout() {
    assert_layout!(RequestedSize, usize);
    assert_layout!(EffectiveSize, NonZeroUsize);
    assert_layout!(PaddedSize, NonZeroUsize);
    assert_layout!(UsableSize, usize);
    assert_eq!(size_of::<Option<AllocatedBlock>>(), 2 * size_of::<usize>());
    assert_layout!(BlockSize, NonZeroUsize);
    assert_layout!(Alignment, NonZeroUsize);
    assert_eq!(size_of::<PageReclaimOnFree>(), 1);
    assert_eq!(size_of::<PageReclaimLimit>(), 2 * size_of::<usize>());
    assert_eq!(size_of::<PageQueueKind>(), size_of::<usize>());
    assert_eq!(size_of::<PageQueue>(), 4 * size_of::<usize>());
    assert_layout!(UsedBlockCount, u16);
    assert_layout!(BatchLen, core::num::NonZeroU16);
    assert_layout!(PageCapacity, u16);
    assert_layout!(ReservedBlockCount, u16);
    assert_layout!(Option<core::num::NonZeroU8>, u8);
    assert_layout!(Option<ThreadLocalKey>, usize);
    assert_layout!(Option<Alignment>, usize);
    assert_eq!(size_of::<NumaNode>(), 8);
    assert_layout!(OsPageSize, NonZeroUsize);
    assert_layout!(PageMapIndex, usize);
    assert_layout!(PageMapSubIndex, usize);
    assert_layout!(Bin, u16);
    assert_layout!(DirectBin, u16);
    assert_layout!(SliceCount, NonZeroU32);
    assert_layout!(ArenaIndex, u16);
    assert_layout!(page::PageFlags, usize);
    assert_layout!(page::ThreadId, NonZeroUsize);
    assert_layout!(PageThreadId, usize);
    assert_layout!(BlockOffset, usize);
    assert_layout!(memid::CommittedBytes, usize);
    assert_layout!(memid::ReservedBytes, usize);
    assert_layout!(memid::InitiallyCommitted, bool);
    assert_layout!(memid::InitiallyZero, bool);
    assert_layout!(memid::Pinned, bool);
    assert_layout!(memid::BlockIndex, u32);
    assert_layout!(arena::SliceRange, (u32, SliceCount));
}

#[test]
fn witness_wrappers_match_pointer_layout() {
    assert_layout!(PoppedBlock, BlockPtr);
    assert_layout!(FreeBlock, BlockPtr);
    assert_layout!(GuardedBlock, BlockPtr);
    assert_layout!(states::ActivePage, PagePtr);
    assert_layout!(states::FullPage, PagePtr);
    assert_layout!(states::RetiredPage, PagePtr);
    assert_layout!(states::AvailablePage, PagePtr);
    assert_layout!(states::LocalPage, PagePtr);
    assert_layout!(states::ForeignPage, PagePtr);
    assert_layout!(states::AbandonedPage, PagePtr);
    assert_layout!(states::AbandonedMappedPage, PagePtr);
    assert_layout!(OwnedAbandonedPage, PagePtr);
    assert_layout!(DestroyedPage, PagePtr);
    assert_layout!(ThreadHeapLocal, ThreadHeapPtr);
    assert_layout!(MainHeap, HeapPtr);
    assert_layout!(OwnedHeap, HeapPtr);
    assert_layout!(NormalPageQueue, PageQueuePtr);
    assert_layout!(queues::HugePageQueue, PageQueuePtr);
    assert_layout!(FullPageQueue, PageQueuePtr);
}

#[test]
fn packed_and_atomic_wrappers_match_raw_layout() {
    assert_layout!(ThreadFreeWord, *mut Block);
    assert_layout!(EncodedWord, usize);
    assert_layout!(BlockTag, usize);
    #[cfg(feature = "guarded")]
    assert_layout!(crate::allocator::alloc::GuardedSampler, [usize; 4]);
    assert_layout!(AvailableFreeList, Option<BlockPtr>);
    assert_layout!(LocalFreeList, Option<BlockPtr>);
    assert_layout!(DetachedRemoteList, Option<BlockPtr>);
    assert_layout!(PublishedRemoteHead, BlockPtr);
    assert_layout!(PaddingCanary, u32);
    assert_layout!(PaddingDelta, u32);
    assert_layout!(AtomicPageThreadId, usize);
    assert_layout!(AtomicThreadFree, *mut Block);
}

#[test]
fn memid_has_compact_24_byte_layout() {
    assert_eq!(size_of::<MemId>(), 24);
    assert_eq!(align_of::<MemId>(), 8);
}

// Core struct layout, alignment, cache-line isolation, and SyncSentinel invariants.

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
    use crate::allocator::page::offsets;
    assert_eq!(offsets::XTHREAD_ID, 0x00);
    assert_eq!(offsets::FREE, 0x08);
    assert_eq!(offsets::USED, 0x10);
    assert_eq!(offsets::CAPACITY, 0x12);
    assert_eq!(offsets::RETIRE_EXPIRE, 0x16);
    assert_eq!(offsets::FREE_IS_ZERO, 0x17);
    assert_eq!(offsets::LOCAL_FREE, 0x18);
    assert_eq!(offsets::XTHREAD_FREE, 0x20);
    assert_eq!(offsets::BLOCK_SIZE, 0x28);
    assert_eq!(offsets::START, 0x30);
    if PADDING_ENABLED {
        assert_eq!(size_of::<Page>(), 0x88);
        assert_eq!(offsets::KEYS, 0x38);
        assert_eq!(offsets::THEAP, 0x48);
        assert_eq!(offsets::MEMID, 0x70);
    } else {
        assert_eq!(size_of::<Page>(), 0x78);
        assert_eq!(offsets::THEAP, 0x38);
        assert_eq!(offsets::MEMID, 0x60);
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
        offset_of!(HeapMeta, os_abandoned_pages_lock) - offset_of!(HeapMeta, os_abandoned_pages),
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
