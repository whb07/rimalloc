use super::*;
use core::mem::{align_of, size_of};
use core::num::{NonZeroU32, NonZeroUsize};
use core::ptr::NonNull;

use crate::types::{
    Arena, Block, HeapMeta, PageQueue, Page, Subproc, ThreadHeap,
    Tld,
};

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
    assert_layout!(UserPtr, NonNull<core::ffi::c_void>);
    assert_layout!(ptr::PageStart, NonNull<u8>);
    assert_layout!(SliceStart, NonNull<u8>);
    assert_layout!(OsMemPtr, NonNull<core::ffi::c_void>);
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
    assert_eq!(
        size_of::<Option<SubprocPtr>>(),
        size_of::<*mut Subproc>()
    );
    assert_eq!(
        size_of::<Option<PageQueuePtr>>(),
        size_of::<*mut PageQueue>()
    );
    assert_eq!(
        size_of::<Option<UserPtr>>(),
        size_of::<*mut core::ffi::c_void>()
    );
    assert_eq!(size_of::<Option<ptr::PageStart>>(), size_of::<*mut u8>());
    assert_eq!(size_of::<Option<SliceStart>>(), size_of::<*mut u8>());
    assert_eq!(
        size_of::<Option<OsMemPtr>>(),
        size_of::<*mut core::ffi::c_void>()
    );
}

#[test]
fn scalar_wrappers_match_raw_layout() {
    assert_layout!(RequestedSize, usize);
    assert_layout!(EffectiveSize, NonZeroUsize);
    assert_layout!(PaddedSize, NonZeroUsize);
    assert_layout!(UsableSize, usize);
    assert_eq!(
        size_of::<Option<AllocatedBlock>>(),
        2 * size_of::<usize>()
    );
    assert_layout!(BlockSize, NonZeroUsize);
    assert_layout!(Alignment, NonZeroUsize);
    assert_layout!(PageReclaimOnFree, i64);
    assert_layout!(PageReclaimLimit, i64);
    assert_layout!(UsedBlockCount, u16);
    assert_layout!(BatchLen, core::num::NonZeroU16);
    assert_layout!(PageCapacity, u16);
    assert_layout!(ReservedBlockCount, u16);
    assert_layout!(Option<core::num::NonZeroU8>, u8);
    assert_layout!(Option<ThreadLocalKey>, usize);
    assert_layout!(Option<Alignment>, usize);
    assert_layout!(NumaNode, i32);
    assert_layout!(OsPageSize, NonZeroUsize);
    assert_layout!(PageMapIndex, usize);
    assert_layout!(PageMapSubIndex, usize);
    assert_layout!(Bin, u16);
    assert_layout!(StatsBin, u16);
    assert_layout!(DirectBin, u16);
    assert_layout!(SliceCount, NonZeroU32);
    assert_layout!(ArenaIndex, u16);
    assert_layout!(page::PageFlags, usize);
    assert_layout!(page::ThreadId, NonZeroUsize);
    assert_layout!(PageThreadId, usize);
    assert_layout!(page::XThreadDelta, usize);
    assert_layout!(validation::BlockOffset, usize);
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
    assert_layout!(validation::PoppedBlock, BlockPtr);
    assert_layout!(FreeBlock, BlockPtr);
    assert_layout!(GuardedBlock, BlockPtr);
    assert_layout!(page_states::ActivePage, PagePtr);
    assert_layout!(page_states::FullPage, PagePtr);
    assert_layout!(page_states::RetiredPage, PagePtr);
    assert_layout!(page_states::AvailablePage, PagePtr);
    assert_layout!(page_states::LocalPage, PagePtr);
    assert_layout!(page_states::ForeignPage, PagePtr);
    assert_layout!(page_states::AbandonedPageType, PagePtr);
    assert_layout!(page_states::AbandonedMappedPageType, PagePtr);
    assert_layout!(OwnedAbandonedPage, PagePtr);
    assert_layout!(DestroyedPage, PagePtr);
    assert_layout!(ThreadHeapLocal, ThreadHeapPtr);
    assert_layout!(MainHeap, HeapPtr);
    assert_layout!(OwnedHeap, HeapPtr);
    assert_layout!(NormalPageQueue, PageQueuePtr);
    assert_layout!(page_queues::HugePageQueue, PageQueuePtr);
    assert_layout!(FullPageQueue, PageQueuePtr);
}

#[test]
fn packed_and_atomic_wrappers_match_raw_layout() {
    assert_layout!(ThreadFreeWord, *mut Block);
    assert_layout!(EncodedWord, usize);
    assert_layout!(BlockTag, usize);
    #[cfg(feature = "guarded")]
    assert_layout!(crate::internal::guarded::GuardedSampler, [usize; 4]);
    assert_layout!(AvailableFreeList, Option<BlockPtr>);
    assert_layout!(LocalFreeList, Option<BlockPtr>);
    assert_layout!(atomic::DetachedRemoteList, Option<BlockPtr>);
    assert_layout!(atomic::PublishedRemoteHead, BlockPtr);
    assert_layout!(PaddingCanary, u32);
    assert_layout!(PaddingDelta, u32);
    assert_layout!(atomic::AtomicPageThreadId, usize);
    assert_layout!(atomic::AtomicThreadFree, *mut Block);
}

#[test]
fn memid_has_compact_24_byte_layout() {
    assert_eq!(size_of::<MemId>(), 24);
    assert_eq!(align_of::<MemId>(), 8);
}
