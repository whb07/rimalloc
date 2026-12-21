use static_assertions::assert_not_impl_any;

use crate::allocator::block::atomic::{DetachedRemoteList, PublishedRemoteHead};
use crate::allocator::block::{AvailableFreeList, LocalFreeList};
use crate::allocator::free::validation::{
    BlockForFree, FreeBlock, GuardedBlock, LivePtr, LocatedPtr, PointerLookup, PoppedBlock,
    ValidatedFree,
};
use crate::allocator::page::batch::{LocalFreeBatch, RemoteFreeBatch};
use crate::allocator::page::queues::{NormalQueue, QueuedPage};
use crate::allocator::page::states::{
    AbandonedMappedPage, AbandonedPage, Active, ActivePage, AllFreePage, AvailablePage,
    DestroyedPage, ForeignPage, FreeRouteSnapshot, FullPage, LocalClass, LocalPage,
    OwnedAbandonedPage, PageAbandonOutcome, PageHandle, Uninit, Unpublished,
};

assert_not_impl_any!(GuardedBlock: Copy, Clone);
assert_not_impl_any!(LivePtr<'static>: Copy, Clone);
assert_not_impl_any!(LocatedPtr<'static>: Copy, Clone);
assert_not_impl_any!(BlockForFree: Copy, Clone);
assert_not_impl_any!(ValidatedFree<'static>: Copy, Clone);
assert_not_impl_any!(PointerLookup<'static>: Copy, Clone);

assert_not_impl_any!(PoppedBlock: Copy, Clone);
assert_not_impl_any!(FreeBlock: Copy, Clone);
assert_not_impl_any!(AvailableFreeList: Copy, Clone);
assert_not_impl_any!(LocalFreeList: Copy, Clone);
assert_not_impl_any!(PublishedRemoteHead: Copy, Clone);
assert_not_impl_any!(DetachedRemoteList: Copy, Clone);
assert_not_impl_any!(RemoteFreeBatch: Copy, Clone);
assert_not_impl_any!(LocalFreeBatch: Copy, Clone);

assert_not_impl_any!(PageHandle<Uninit>: Copy, Clone);
assert_not_impl_any!(ActivePage<'_>: Copy, Clone);
assert_not_impl_any!(FullPage<'_>: Copy, Clone);
assert_not_impl_any!(AvailablePage<'_>: Copy, Clone);
assert_not_impl_any!(LocalPage<'_>: Copy, Clone);
assert_not_impl_any!(ForeignPage: Copy, Clone);
assert_not_impl_any!(AbandonedPage: Copy, Clone);
assert_not_impl_any!(AbandonedMappedPage: Copy, Clone);
assert_not_impl_any!(OwnedAbandonedPage: Copy, Clone);
assert_not_impl_any!(OwnedAbandonedPage<Unpublished>: Copy, Clone);
assert_not_impl_any!(DestroyedPage: Copy, Clone);
assert_not_impl_any!(AllFreePage<'_, Active>: Copy, Clone);
assert_not_impl_any!(LocalClass<'_>: Copy, Clone);
assert_not_impl_any!(PageAbandonOutcome: Copy, Clone);
assert_not_impl_any!(FreeRouteSnapshot<'_>: Copy, Clone);
assert_not_impl_any!(QueuedPage<'_, NormalQueue>: Copy, Clone);
// The heap token's exclusivity is what keeps page proofs valid.
assert_not_impl_any!(HeapToken<'_>: Copy, Clone);

// Proofs about the current thread's heap mean nothing on another thread.
use crate::allocator::thread_heap::{HeapToken, ThreadHeapLocal, ThreadHeapProbe, ThreadScope};
assert_not_impl_any!(ThreadScope: Send, Sync, Copy, Clone);
assert_not_impl_any!(ThreadHeapLocal<'static>: Send, Sync);
assert_not_impl_any!(ThreadHeapProbe<'static>: Send, Sync);
assert_not_impl_any!(HeapToken<'static>: Send, Sync);
