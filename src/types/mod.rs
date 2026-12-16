//! Core types for rimalloc.
//! Includes DT-1 scalar domain types and DT-2 pointer domain types.
//
pub(crate) mod arena;
pub(crate) mod constants;
pub(crate) mod freelist;
pub(crate) mod freelist_wrappers;
pub(crate) mod layout;
pub(crate) mod memid;
pub(crate) mod page;
pub(crate) mod page_batch;
pub(crate) mod page_queues;
pub(crate) mod page_states;
pub(crate) mod ptr;
pub(crate) mod scalar;
pub(crate) mod validation;

#[cfg(any(test, all(not(windows), rimalloc_c_malloc_fast)))]
pub(crate) use constants::PAGE_FLAG_MASK;
pub(crate) use constants::{
    ARENA_MAX_SIZE, ARENA_MIN_OBJ_SIZE, Arena, ArenaPages, BIN_COUNT, BIN_FULL, BIN_HUGE, Block,
    DEBUG_FREED_BYTE, DEBUG_PADDING_BYTE, DEBUG_UNINIT_BYTE, ENCODE_FREELIST, GIB, HeapMeta,
    INTPTR_SIZE, KIB, LARGE_MAX_OBJ_SIZE, LARGE_MAX_OBJ_WORDS, LARGE_PAGE_SIZE, MAX_ALIGN_SIZE,
    MAX_ARENAS, MAX_VA_BITS, MEDIUM_PAGE_SIZE, MIB, PADDING_CHECK, PADDING_ENABLED, PADDING_SIZE,
    PAGE_ALIGN, PAGE_MAX_OVERALLOC_ALIGN, PAGE_MAX_START_BLOCK_ALIGN2, PAGE_MIN_COMMIT_SIZE,
    PAGES_DIRECT, Page, PageKeysSlot, PageQueue, PageQueueKind, SMALL_PAGE_SIZE, SMALL_SIZE_MAX,
    STATS_ENABLED, Subproc, THREADID_ABANDONED_MAPPED, ThreadHeap, Tld,
};

pub(crate) use ptr::{
    ArenaPtr, BlockPtr, HeapPtr, OsMemPtr, PageBlockLayout, PageBlockRange, PagePtr, PageQueuePtr,
    SliceStart, SubprocPtr, ThreadHeapPtr, TldPtr, UserPtr, ptr_align_down, ptr_align_up,
    ptr_is_aligned,
};

pub(crate) use scalar::{
    Alignment, ArenaIndex, AtomicPurgeExpire, BatchLen, Bin, BlockSize, DiagnosticError, DirectBin,
    EffectiveSize, NumaNode, OsPageSize, PaddedSize, PageCapacity, PageFullRetain, PageMapIndex,
    PageMapSubIndex, PageReclaimLimit, PageReclaimOnFree, PurgeDelay, PurgeExpire, RequestedSize,
    ReservedBlockCount, SliceCount, ThreadLocalKey, UsableSize, UsedBlockCount,
};

pub(crate) use layout::{
    AllocatedBlock, LayoutRequest, OldAllocation, ReallocOutcome, ShrinkPolicy, Zeroed,
};

pub(crate) use page::{
    FreePathKind, PageFlags, PageMapLocation, PageOwnerId, PageThreadId, ThreadId,
};

pub(crate) use freelist::{ThreadFreeOwner, ThreadFreeWord};

#[cfg(test)]
pub(crate) use validation::FreeBlock;
pub(crate) use validation::{
    BlockForFree, BlockOffset, GuardedBlock, PointerLocation, PointerLookup, ValidatedFree,
};

pub(crate) use memid::{
    ArenaMemId, BlockIndex, CommittedBytes, InitiallyCommitted, InitiallyZero, MemId, OsMemId,
    Pinned, ReservedBytes,
};

pub(crate) use page_states::{
    AbandonedDisposition, AbandonedPageType as AbandonedPage, Active, ActivePage, AllFreePage,
    AvailablePage, DestroyedPage, ForeignPage, FreeRouteSnapshot, Full, FullPage, LocalPage,
    OwnedAbandonedPage, PageAbandonOutcome, PageForAbandon, PageFreeListOwner, PageHandle,
    RemoteFreeTransition, ThreadHeapLocal, Uninit,
};

pub(crate) use page_batch::{BatchValidationError, RemoteFreeBatch, detach_local_free_batch};

#[cfg(test)]
pub(crate) use freelist_wrappers::EncodedWord;
pub(crate) use freelist_wrappers::{AvailableFreeList, BlockTag, LocalFreeList, PageKeys};

#[cfg(feature = "guarded")]
pub(crate) use crate::internal::guarded::GuardedSampler;

pub(crate) use page_queues::{
    FullPageQueue, FullQueue, HugePageQueue, NormalPageQueue, NormalQueue, QueuedPage,
};

#[cfg(any(test, rimalloc_os_process))]
pub(crate) use heap::MainHeap;
pub(crate) use heap::{OwnedHeap, ThreadHeapState};

pub(crate) use arena::{AllowPinned, ArenaAllocation, MatchNuma, SliceRange};
pub(crate) mod atomic;
mod heap;

pub(crate) use atomic::{
    AtomicPageThreadId, AtomicThreadFree, DetachedRemoteList, PublishedRemoteHead,
};
mod padding;

pub(crate) use padding::{Padding, PaddingCanary, PaddingDelta, PaddingPtr};

#[cfg(test)]
mod layout_tests;
#[cfg(test)]
mod linearity_tests;
