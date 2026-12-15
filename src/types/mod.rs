//! Core types for rimalloc.
//! Includes DT-1 scalar domain types and DT-2 pointer domain types.
//
pub(crate) mod arena;
pub mod constants;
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

pub use constants::*;

pub(crate) use ptr::{
    ArenaPtr, BlockPtr, HeapPtr, OsMemPtr, PageBlockLayout, PageBlockRange, PagePtr,
    PageQueuePtr, SliceStart, SubprocPtr, ThreadHeapPtr, TldPtr, UserPtr, ptr_addr_diff,
    ptr_align_down, ptr_align_up, ptr_exposed_addr, ptr_is_aligned,
};

pub(crate) use scalar::{
    Alignment, AllocFailure, ArenaIndex, BatchLen, Bin, BlockSize, DiagnosticError, DirectBin,
    EffectiveSize, NumaNode, OsPageSize, PaddedSize, PageCapacity, PageMapIndex, PageMapSubIndex,
    PageReclaimLimit, PageReclaimOnFree, RequestedSize, ReservedBlockCount, SliceCount,
    ThreadLocalKey, UsableSize, UsedBlockCount,
};
#[cfg(any(mi_os_process, feature = "bench-diagnostics", test))]
pub(crate) use scalar::StatsBin;

#[cfg(any(
    test,
    all(mi_export_libc_aliases, not(mi_c_malloc_fast)),
    mi_export_msvc_aliases
))]
pub(crate) use layout::CallocRequest;
pub(crate) use layout::{
    AllocatedBlock, LayoutRequest, MallocGenericFlags, OldAllocation, PreserveBytes,
    ReallocOutcome, Zeroed,
};

pub(crate) use page::{
    FreePathKind, PageFlags, PageMapLocation, PageOwnerId, PageThreadId,
    ThreadId,
};

pub(crate) use freelist::{ThreadFreeOwner, ThreadFreeWord};

#[cfg(test)]
pub(crate) use validation::FreeBlock;
pub(crate) use validation::{
    BlockForFree, BlockOffset, GuardedBlock, PointerLocation, PointerLookup, ValidatedFree,
    WasGuarded,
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

#[cfg(any(test, mi_os_process))]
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
