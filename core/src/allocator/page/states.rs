//! Required types for page typestate signatures referenced in freelist_wrappers.

use super::{FreePathKind, ThreadId, note_other_thread};
use crate::allocator::block::atomic::{PublishedRemoteHead, RemotePushResult};
use crate::allocator::block::{AtomicThreadFree, AvailableFreeList, BlockPtr, LocalFreeList};
use crate::allocator::block::{DetachedRemoteList, set_block_next_with_keys};
use crate::allocator::free::validation::{FreeBlock, PoppedBlock};
use crate::allocator::model_trace::{model_event, model_step};
use crate::allocator::page::access::{HeldPage, PageRef};
use crate::allocator::page::model::PagePtr;
use crate::allocator::scalar::UsedBlockCount;
use crate::allocator::thread_heap::{ThreadHeapLocal, ThreadScope};
use crate::internal::alloc_debug_assert;
use core::marker::PhantomData;

/// Common statically dispatched capability for page owners that can collect
/// and recycle page-local and remote free lists (`LocalPage`, `OwnedAbandonedPage`).
pub(crate) trait PageFreeListOwner {
    fn page(&self) -> PagePtr;

    /// The page, which every owner holds.
    fn held(&self) -> HeldPage<'_>;

    /// Publish a recycled local list as the page's available list.
    ///
    /// # Safety
    /// `local` must be the current non-empty local free list for this page, the
    /// current available list must be empty, and the caller must hold exclusive
    /// write access to both page-local list fields and `free_is_zero`.
    #[inline(always)]
    unsafe fn transfer_local_to_available(&self, local: LocalFreeList) {
        let page = self.held();
        // SAFETY: the caller proves that `local` is this page's current
        // non-empty local list, and that the current available list is empty.
        // Preserve the allocator publication order: publish free, clear
        // local_free, then clear zero status.
        unsafe {
            page.set_free(local.into_available());
            page.set_local_free(LocalFreeList::empty());
            page.set_free_is_zero(false);
        }
        model_event!(MoveLocal, page.ptr().as_ptr().addr());
    }

    /// Publish an already-spliced recycled list as the page's available list.
    ///
    /// # Safety
    /// `available` must be the new non-empty available list for this page, and
    /// the caller must hold exclusive write access to the available-list field
    /// and `free_is_zero`.
    #[inline(always)]
    unsafe fn publish_recycled_available(&self, available: AvailableFreeList) {
        let page = self.held();
        // SAFETY: the caller proves that `available` is this page's new
        // non-empty recycled list. Preserve free-before-flag ordering.
        unsafe {
            page.set_free(available);
            page.set_free_is_zero(false);
        }
    }

    /// Collect one detached remote free list into `local` for this page.
    ///
    /// # Safety
    /// `detached` must be a uniquely detached chain for `self.page()`.
    #[inline]
    unsafe fn collect_remote<P: crate::pal::Pal>(
        &self,
        detached: DetachedRemoteList,
        local: LocalFreeList,
    ) where
        Self: Sized,
    {
        unsafe { super::lifecycle::collect_remote_for_page::<P, _>(self, detached, local) }
    }
}

#[repr(transparent)]
#[derive(Debug)]
#[must_use = "allocator state capabilities must be consumed or explicitly returned"]
pub(crate) struct PageHandle<S> {
    ptr: PagePtr,
    _state: PhantomData<S>,
}

impl<S> PageHandle<S> {
    #[inline(always)]
    pub(crate) fn ptr(&self) -> PagePtr {
        self.ptr
    }

    /// The page, held by this capability while it is borrowed.
    #[inline(always)]
    pub(crate) fn held(&self) -> HeldPage<'_> {
        // SAFETY: the handle's page is set up and exclusively held.
        unsafe { HeldPage::new_unchecked(self.ptr) }
    }
}

impl PageHandle<Uninit> {
    /// # Safety
    /// `ptr` must identify exclusively held page metadata whose geometry is set
    /// up, that has no owner or free list yet, and that is not represented by
    /// another page-state witness.
    #[inline(always)]
    pub(crate) unsafe fn new_unchecked(ptr: PagePtr) -> Self {
        Self {
            ptr,
            _state: PhantomData,
        }
    }

    /// # Safety
    /// The returned proof is not tied to a heap token: the caller must not use it
    /// past its own borrow of `_owner`'s token.
    #[inline(always)]
    pub(crate) unsafe fn initialize<'h>(self, _owner: ThreadHeapLocal) -> DetachedPage<'h> {
        unsafe { DetachedPage::new_unchecked(self.ptr) }
    }

    /// Consume a fresh page whose initialization failed after its owner was
    /// returned to the abandoned state.
    ///
    /// # Safety
    /// The page must remain registered with live, stable metadata and backing,
    /// have an initialized MemId and geometry, have `used == 0`, retain the
    /// claimed thread-free owner bit, be marked abandoned, and have empty queue
    /// links. No competing mutation, relink, claim, or teardown may occur.
    #[inline(always)]
    pub(crate) unsafe fn into_all_free_after_failed_init<'h>(self) -> AllFreePage<'h, Abandoned> {
        unsafe { AllFreePage::new_unchecked(self.ptr) }
    }
}

#[derive(Debug)]
pub(crate) enum Uninit {}
#[derive(Debug)]
pub(crate) enum Active {}
#[derive(Debug)]
pub(crate) enum Full {}
#[derive(Debug)]
pub(crate) enum Abandoned {}
/// Owned by a thread heap of this thread and linked in no queue.
#[derive(Debug)]
pub(crate) enum Detached {}

macro_rules! define_page_witness {
    // A proof about a page of the current thread's heap, valid while the heap
    // borrow `'h` lasts (`HeapToken`): an operation that may act on any of the
    // heap's pages needs the heap mutably, so it cannot run while one is live.
    ($name:ident<'h>, $doc:expr) => {
        #[repr(transparent)]
        #[derive(Debug)]
        #[must_use = "allocator state capabilities must be consumed or explicitly returned"]
        pub(crate) struct $name<'h>(PagePtr, PhantomData<&'h ()>);

        impl $name<'_> {
            /// # Safety
            #[doc = $doc]
            ///
            /// For as long as the proof lives, what [`HeapToken::new`] asks
            /// for must hold for the page's heap, whether or not a token was
            /// made: the operations on a proof rely on it.
            ///
            /// [`HeapToken::new`]: crate::allocator::thread_heap::HeapToken::new
            #[inline(always)]
            pub(crate) unsafe fn new_unchecked(page: PagePtr) -> Self {
                Self(page, PhantomData)
            }

            #[inline(always)]
            pub(crate) fn page(&self) -> PagePtr {
                self.0
            }

            /// The page, held by this capability while it is borrowed.
            #[inline(always)]
            pub(crate) fn held(&self) -> HeldPage<'_> {
                // SAFETY: this capability holds its page for as long as it lives.
                unsafe { HeldPage::new_unchecked(self.0) }
            }
        }
    };
    // A proof that keeps a page live (a page another thread holds, or an
    // abandoned one) without holding it.
    ($name:ident, live, $doc:expr) => {
        #[repr(transparent)]
        #[derive(Debug)]
        #[must_use = "allocator state capabilities must be consumed or explicitly returned"]
        pub(crate) struct $name(PagePtr);

        impl $name {
            /// # Safety
            #[doc = $doc]
            #[inline(always)]
            pub(crate) unsafe fn new_unchecked(page: PagePtr) -> Self {
                Self(page)
            }

            /// The page, kept live while this capability is borrowed.
            #[inline(always)]
            pub(crate) fn page_ref(&self) -> PageRef<'_> {
                // SAFETY: this capability keeps its page live for as long as it lives.
                unsafe { PageRef::new_unchecked(self.0) }
            }
        }
    };
    ($name:ident, $doc:expr) => {
        #[repr(transparent)]
        #[derive(Debug)]
        #[must_use = "allocator state capabilities must be consumed or explicitly returned"]
        pub(crate) struct $name(PagePtr);

        impl $name {
            /// # Safety
            #[doc = $doc]
            #[inline(always)]
            pub(crate) unsafe fn new_unchecked(page: PagePtr) -> Self {
                Self(page)
            }

            #[inline(always)]
            pub(crate) fn page(&self) -> PagePtr {
                self.0
            }
        }
    };
}

define_page_witness!(
    ActivePage<'h>,
    "`page` must be live, initialized, exclusively thread-owned, in its own (normal or huge) queue, and not currently full, destroyed, or abandoned. It may be counting down to retirement."
);

define_page_witness!(
    DetachedPage<'h>,
    "`page` must be live and set up, owned by a live thread heap of the current thread (the one its thread-heap field names), linked in no queue, and have its in-full flag clear."
);

/// A [`LocalPage`] classified by its in-full flag ([`LocalPage::classify`]).
#[derive(Debug)]
#[must_use = "allocator state capabilities must be consumed or explicitly returned"]
pub(crate) enum LocalClass<'h> {
    Active(ActivePage<'h>),
    Full(FullPage<'h>),
}

impl LocalClass<'_> {
    /// The page as one of the current thread's heap's pages.
    #[inline(always)]
    pub(crate) fn local(&self) -> LocalPage<'_> {
        let page = match self {
            Self::Active(page) => page.page(),
            Self::Full(page) => page.page(),
        };
        // SAFETY: either class is a page of the current thread's heap.
        unsafe { LocalPage::new_unchecked(page) }
    }
}
define_page_witness!(
    FullPage<'h>,
    "`page` must be live, initialized, thread-owned, and currently present in its stable full queue."
);
define_page_witness!(
    AvailablePage<'h>,
    "`page` must be live, initialized, exclusively thread-owned, have a valid non-empty available list, and satisfy `used < capacity`."
);
define_page_witness!(
    LocalPage<'h>,
    "`page` must be owned by the current thread heap for the operation being performed."
);
define_page_witness!(
    ForeignPage,
    live,
    "`page` must be owned by another thread for the operation being performed."
);
define_page_witness!(
    AbandonedPage,
    live,
    "`page` must be live and initialized, marked abandoned, have a live aligned thread-free atomic governed by the remote-free protocol, and not be owned by a live thread heap."
);
define_page_witness!(
    AbandonedMappedPage,
    "`page` must be marked abandoned-mapped and retain mapped abandoned state."
);
/// An abandoned page the caller owns: it holds the page's thread-free owner
/// bit, so no other thread can claim, reclaim or release the page.
///
/// The state says whether the page is still in its heap's abandoned set:
///
/// * `Published`: it is counted as abandoned, and where that applies it is
///   mapped in its arena's abandoned bitmap (an arena page that is not full)
///   or linked in its heap's list of abandoned OS-backed pages. Every abandoned
///   page whose owner bit is clear is published, so a claim won from another
///   thread's abandoned page starts here.
/// * `Unpublished`: it is in no abandoned set. A page being abandoned starts
///   here, and so does one taken out by [`Self::unpublish`] or by an
///   allocation search that cleared its arena bit itself.
///
/// The moves between the two consume the claim, so a page cannot be taken out
/// of its heap's list twice, or put in twice.
#[repr(transparent)]
#[derive(Debug)]
#[must_use = "allocator state capabilities must be consumed or explicitly returned"]
pub(crate) struct OwnedAbandonedPage<S = Published>(PagePtr, PhantomData<S>);

/// [`OwnedAbandonedPage`] that is still in its heap's abandoned set.
#[derive(Debug)]
pub(crate) enum Published {}
/// [`OwnedAbandonedPage`] that is in no abandoned set.
#[derive(Debug)]
pub(crate) enum Unpublished {}

impl OwnedAbandonedPage<Published> {
    /// # Safety
    /// `page` must be an abandoned page whose thread-free owner bit the caller
    /// holds, and that is in its heap's abandoned set: counted as abandoned,
    /// and mapped in its arena's abandoned bitmap or linked in its heap's
    /// OS-abandoned list where that applies.
    #[inline(always)]
    pub(crate) unsafe fn new_unchecked(page: PagePtr) -> Self {
        Self(page, PhantomData)
    }

    /// The same claim once the caller has taken the page out of its heap's
    /// abandoned set by hand.
    ///
    /// # Safety
    /// The page must no longer be counted as abandoned, mapped in an arena's
    /// abandoned bitmap, or linked in a heap's OS-abandoned list.
    #[inline(always)]
    pub(crate) unsafe fn assume_unpublished(self) -> OwnedAbandonedPage<Unpublished> {
        OwnedAbandonedPage(self.0, PhantomData)
    }
}

impl OwnedAbandonedPage<Unpublished> {
    /// # Safety
    /// `page` must be an abandoned page whose thread-free owner bit the caller
    /// holds, that has no queue or list links, and that is in no abandoned
    /// set: not counted as abandoned, not mapped in an arena's abandoned
    /// bitmap, and not linked in a heap's OS-abandoned list.
    #[inline(always)]
    pub(crate) unsafe fn unpublished_unchecked(page: PagePtr) -> Self {
        Self(page, PhantomData)
    }

    /// The same claim once the caller has put the page in its heap's abandoned
    /// set by hand.
    ///
    /// # Safety
    /// The page must be counted as abandoned, and mapped in its arena's
    /// abandoned bitmap or linked in its heap's OS-abandoned list where that
    /// applies.
    #[inline(always)]
    pub(crate) unsafe fn assume_published(self) -> OwnedAbandonedPage<Published> {
        OwnedAbandonedPage(self.0, PhantomData)
    }
}

impl<S> OwnedAbandonedPage<S> {
    #[inline(always)]
    pub(crate) fn page(&self) -> PagePtr {
        self.0
    }

    /// The page, held by this claim while it is borrowed.
    #[inline(always)]
    pub(crate) fn held(&self) -> HeldPage<'_> {
        // SAFETY: the claim holds its page for as long as it lives.
        unsafe { HeldPage::new_unchecked(self.0) }
    }
}

impl OwnedAbandonedPage<Unpublished> {
    /// True when the page's queue/list links are both clear. Sound because an
    /// unpublished claim owns the page outside any thread queue or
    /// `heap.os_abandoned` list.
    #[cfg(debug_assertions)]
    #[inline(always)]
    pub(crate) fn is_unlinked(&self) -> bool {
        let page = self.page();
        // SAFETY: an unpublished claim owns the page exclusively outside any list.
        unsafe { page.queue_next().is_none() && page.queue_prev().is_none() }
    }

    /// # Safety
    /// The caller must have reassigned this live page's heap owner to `target`,
    /// collected its abandoned lists into local state, and established exclusive,
    /// non-full active metadata ready for insertion. The page must not yet be
    /// linked in a target queue, and concurrent teardown must remain excluded.
    #[inline(always)]
    pub(crate) unsafe fn into_reclaimed<'h>(
        self,
        _target: ThreadHeapLocal<'_>,
    ) -> DetachedPage<'h> {
        // SAFETY: the caller completed the pre-enqueue ownership/list transfer;
        // the page is owned by `_target` and ready for target-queue insertion.
        unsafe { DetachedPage::new_unchecked(self.page()) }
    }
}
define_page_witness!(
    DestroyedPage,
    "`page` must have completed the transition to destroyed/free-to-arena state."
);

#[repr(transparent)]
#[derive(Debug)]
#[must_use = "allocator state capabilities must be consumed or explicitly returned"]
pub(crate) struct AllFreePage<'h, S> {
    page: PageHandle<S>,
    _heap: PhantomData<&'h ()>,
}

impl<'h, S> AllFreePage<'h, S> {
    /// # Safety
    /// The caller holds `page`, which is in state `S` and has no block in use.
    #[inline(always)]
    unsafe fn new_unchecked(page: PagePtr) -> Self {
        Self {
            page: PageHandle {
                ptr: page,
                _state: PhantomData,
            },
            _heap: PhantomData,
        }
    }

    #[inline(always)]
    pub(crate) fn page(&self) -> PagePtr {
        self.page.ptr()
    }

    /// The page, held by this capability while it is borrowed.
    #[inline(always)]
    pub(crate) fn held(&self) -> HeldPage<'_> {
        self.page.held()
    }
}

impl AllFreePage<'_, Abandoned> {
    /// True when the page's queue/list links are both clear. Sound because an
    /// all-free abandoned page is unpublished and in neither a thread queue nor
    /// `heap.os_abandoned`.
    #[cfg(debug_assertions)]
    #[inline(always)]
    pub(crate) fn is_unlinked(&self) -> bool {
        let page = self.page();
        // SAFETY: an all-free abandoned capability owns the page outside any list.
        unsafe { page.queue_next().is_none() && page.queue_prev().is_none() }
    }

    /// Consume the all-free proof to finish teardown: clear the separated arena
    /// metadata slot's block size when `clear_block_size` is set, run
    /// `free_backing`, and return the terminal [`DestroyedPage`] witness.
    ///
    /// Consuming `self` statically prevents any [`HeldPage`] view from being
    /// used after `block_size` is zeroed or after the backing is released.
    ///
    /// # Safety
    /// The page must already be unregistered from the page map and removed from
    /// its heap's arena page table. `free_backing` must release the page's
    /// backing exactly once.
    #[inline(always)]
    pub(crate) unsafe fn destroy_after_unregister(
        self,
        clear_block_size: bool,
        free_backing: impl FnOnce(),
    ) -> DestroyedPage {
        let page = self.page();
        if clear_block_size {
            // SAFETY: `self` is consumed, so no view of the page remains.
            unsafe { page.set_block_size_raw(0) };
        }
        free_backing();
        // SAFETY: the caller completed arena release; this terminal witness
        // preserves only the consumed page identity and grants no access.
        unsafe { DestroyedPage::new_unchecked(page) }
    }
}

impl<'h> AllFreePage<'h, Active> {
    /// # Safety
    /// `page` must be an active page whose blocks are all free.
    #[inline(always)]
    pub(super) unsafe fn active_unchecked(page: ActivePage<'h>) -> Self {
        unsafe { Self::new_unchecked(page.page()) }
    }
}

impl<'h> ActivePage<'h> {
    /// Return an available-page witness when this active page has a free head.
    /// The consumed active witness carries local ownership and metadata stability.
    #[inline(always)]
    pub(crate) fn try_available(self) -> Result<AvailablePage<'h>, ActivePage<'h>> {
        let page = self.held();
        if page.free_raw().is_null() {
            Err(self)
        } else {
            Ok(unsafe { AvailablePage::new_unchecked(page.ptr()) })
        }
    }

    /// Refine this locally owned active page when its stable used count is zero.
    #[inline(always)]
    pub(crate) fn try_mark_all_free(self) -> Result<AllFreePage<'h, Active>, ActivePage<'h>> {
        let page = self.held();
        if page.all_free() {
            Ok(unsafe { AllFreePage::active_unchecked(self) })
        } else {
            Err(self)
        }
    }
}

impl<'h> DetachedPage<'h> {
    /// The thread heap that owns the page: the current thread's, which lives
    /// for as long as `scope`.
    #[inline(always)]
    pub(crate) fn owner<'s>(&self, scope: &'s ThreadScope) -> ThreadHeapLocal<'s> {
        // SAFETY: a detached page belongs to the current thread's heap.
        unsafe { ThreadHeapLocal::new_unchecked(scope, self.held().theap()) }
    }

    /// Clear the page's owner. The page becomes an abandoned page whose claim
    /// this thread holds and that is in no abandoned set yet.
    ///
    /// With `keep_hint` the page keeps its former thread heap's address as a
    /// reclaim hint. The hint is only ever compared, so it may outlive that
    /// heap; a thread that is exiting leaves none.
    #[inline]
    pub(crate) fn abandon(self, keep_hint: bool) -> OwnedAbandonedPage<Unpublished> {
        let page = self.held();
        let former = page.theap_raw();
        // SAFETY: a detached page is linked in no queue, which is what an
        // ownerless page must be, and clearing the owner keeps the thread-free
        // claim. The hint is the former owner (see `set_theap_raw`).
        unsafe {
            page.set_theap(None);
            model_event!(Abandon, page.ptr().as_ptr().addr());
            if keep_hint {
                page.set_theap_raw(former);
            }
            OwnedAbandonedPage::unpublished_unchecked(self.page())
        }
    }
}

impl<'h> FullPage<'h> {
    /// The page as one of the current thread's heap's pages.
    #[inline(always)]
    pub(crate) fn local(&self) -> LocalPage<'_> {
        // SAFETY: a full page belongs to the current thread's heap.
        unsafe { LocalPage::new_unchecked(self.page()) }
    }

    /// Refine this owned full page when its stable used count is zero.
    #[inline(always)]
    pub(crate) fn try_mark_all_free(self) -> Result<AllFreePage<'h, Full>, FullPage<'h>> {
        let page = self.held();
        if page.all_free() {
            Ok(unsafe { AllFreePage::full_unchecked(self) })
        } else {
            Err(self)
        }
    }
}

impl OwnedAbandonedPage<Unpublished> {
    /// For heap destroy: count the blocks still in use as freed and treat the
    /// page as all free, to release it with those blocks.
    ///
    /// # Safety
    /// The caller holds the exclusive heap-destroy epoch for this detached,
    /// abandoned, owned page, and no block of the page is used again.
    pub(crate) unsafe fn into_all_free_for_destroy(self) -> AllFreePage<'static, Abandoned> {
        // SAFETY: the claim gives exclusive access to the count; the caller
        // ensures no block still counted is used again.
        unsafe {
            self.held().set_used(UsedBlockCount::new(0));
            AllFreePage::new_unchecked(self.page())
        }
    }
}

impl<'h> AvailablePage<'h> {
    /// Pop one block while consuming the witness that proves a non-empty
    /// available list and exclusive local ownership of its accounting transition.
    #[inline(always)]
    pub(crate) fn pop_free_block<P: crate::pal::Pal>(self) -> (PoppedBlock, ActivePage<'h>) {
        let page = self.page();
        let (block, next) = unsafe { AvailableFreeList::pop_one_raw::<P>(self) };
        // SAFETY: the pop consumed the capability, but this thread still holds
        // the page, as the `ActivePage` returned below says. `next` is the rest
        // of the page's free list, and one more of its blocks is now allocated.
        unsafe {
            let held = page.as_held();
            held.set_free_raw(next);
            held.set_used(held.used().increment_wrapping());
        }
        let active = unsafe { ActivePage::new_unchecked(page) };
        model_event!(
            Alloc,
            page.as_ptr().addr(),
            crate::allocator::model_trace::block_index(
                &active.held(),
                block.as_ptr().as_ptr().cast()
            ),
            active.held().used().get()
        );
        (block, active)
    }
}

impl PageFreeListOwner for LocalPage<'_> {
    #[inline(always)]
    fn page(&self) -> PagePtr {
        self.0
    }

    #[inline(always)]
    fn held(&self) -> HeldPage<'_> {
        LocalPage::held(self)
    }
}

impl<S> PageFreeListOwner for OwnedAbandonedPage<S> {
    #[inline(always)]
    fn page(&self) -> PagePtr {
        self.0
    }

    #[inline(always)]
    fn held(&self) -> HeldPage<'_> {
        OwnedAbandonedPage::held(self)
    }
}

/// Outcome of pushing a block onto a foreign or abandoned page's atomic
/// thread-free stack.
#[must_use = "remote free outcomes must be handled to release abandoned claims"]
pub(crate) enum RemoteFreeTransition {
    /// The block was published to an already-owned page; no collection needed.
    Published,
    /// The CAS transitioned the page from unowned to owned, minting an
    /// exclusive [`OwnedAbandonedPage`] claim together with the published head.
    ClaimedAbandoned {
        page: OwnedAbandonedPage,
        head: PublishedRemoteHead,
    },
}

impl ForeignPage {
    /// Push a validated block onto this foreign page's atomic `xthread_free`
    /// stack. If the CAS flips the ownership bit from unowned to owned, this
    /// mints an [`OwnedAbandonedPage`] witness directly where ownership is proved.
    ///
    /// # Safety
    /// `self` must remain a live foreign page and `block` must belong to it with
    /// exclusive write permission on its link word until CAS publication succeeds.
    #[inline]
    pub(crate) unsafe fn push_remote_free(self, block: BlockPtr) -> RemoteFreeTransition {
        let page_ptr = self.page_ref();
        let keys = page_ptr.keys();
        let atomic_tf = unsafe { page_ptr.ptr().thread_free_cell() };
        // The page may be released the moment the push publishes the block, so
        // the trace reads what it needs from the page before then.
        #[cfg(rimalloc_model_trace)]
        let (page_addr, block_index) = (
            page_ptr.ptr().as_ptr().addr(),
            crate::allocator::model_trace::block_index(&page_ptr, block.as_ptr().cast()),
        );
        let mut expected = atomic_tf.load_relaxed();
        let (previous, published) = loop {
            unsafe { set_block_next_with_keys(page_ptr.ptr(), block, expected.head(), keys) };
            // SAFETY: the page is live until this push publishes the block.
            let pushed = model_step!(
                unsafe { AtomicThreadFree::try_push::<false>(atomic_tf, expected, block) },
                |pushed| {
                    if let RemotePushResult::Published { previous, .. } = &pushed {
                        model_event!(Push, page_addr, block_index, !previous.is_owned());
                    }
                }
            );
            match pushed {
                RemotePushResult::Published { previous, head } => break (previous, head),
                RemotePushResult::Retry { observed } => expected = observed,
            }
        };
        if !previous.is_owned() {
            RemoteFreeTransition::ClaimedAbandoned {
                // SAFETY: the CAS above atomically flipped `xthread_free`'s
                // ownership bit from unowned (0) to owned (1), proving exclusive
                // temporary ownership of this abandoned page.
                page: unsafe { OwnedAbandonedPage::new_unchecked(page_ptr.ptr()) },
                head: published,
            }
        } else {
            published.leave_published();
            note_other_thread();
            RemoteFreeTransition::Published
        }
    }

    /// Attempt a single non-claiming push onto an already-owned foreign page's
    /// atomic `xthread_free` stack (`OWNED_BIT == 1`). Returns `true` if
    /// published, or `false` if the page is unowned/abandoned or the exchange
    /// contended.
    ///
    /// On `false`, `block`'s first word may have been overwritten if the page
    /// was initially observed owned and the strong CAS lost a race.
    ///
    /// # Safety
    /// `self` must remain a live foreign page and `block` must belong to it
    /// with exclusive write permission on its link word until CAS publication
    /// succeeds.
    #[inline]
    pub(crate) unsafe fn try_push_remote_free_owned_once(self, block: BlockPtr) -> bool {
        let page_ptr = self.page_ref();
        let keys = page_ptr.keys();
        let atomic_tf = unsafe { page_ptr.ptr().thread_free_cell() };
        let expected = atomic_tf.load_relaxed();
        if !expected.is_owned() {
            return false;
        }
        #[cfg(rimalloc_model_trace)]
        let (page_addr, block_index) = (
            page_ptr.ptr().as_ptr().addr(),
            crate::allocator::model_trace::block_index(&page_ptr, block.as_ptr().cast()),
        );
        unsafe { set_block_next_with_keys(page_ptr.ptr(), block, expected.head(), keys) };
        // SAFETY: the page is live until this push publishes the block.
        let pushed = model_step!(
            unsafe { AtomicThreadFree::try_push::<true>(atomic_tf, expected, block) },
            |pushed| {
                if matches!(pushed, RemotePushResult::Published { .. }) {
                    model_event!(Push, page_addr, block_index, false);
                }
            }
        );
        match pushed {
            RemotePushResult::Published { previous, head } => {
                alloc_debug_assert!(previous.is_owned());
                head.leave_published();
                note_other_thread();
                true
            }
            RemotePushResult::Retry { .. } => false,
        }
    }
}

impl<'h> LocalPage<'h> {
    /// The page as full or active, by its in-full flag: the flag is set
    /// exactly for pages in the full queue (`in_full_iff` in
    /// `formal/Rimalloc/Proofs/Lifecycle.lean`, checked against rimalloc by
    /// trace replay).
    #[inline(always)]
    pub(crate) fn classify(self) -> LocalClass<'h> {
        let page = self.held();
        if page.is_in_full() {
            // SAFETY: an owned page whose flag is set is in the full queue.
            LocalClass::Full(unsafe { FullPage::new_unchecked(page.ptr()) })
        } else {
            // SAFETY: an owned page whose flag is clear is in its own queue.
            LocalClass::Active(unsafe { ActivePage::new_unchecked(page.ptr()) })
        }
    }

    /// Ensure this locally owned page has an available block.
    ///
    /// # Safety
    /// This witness must represent the current thread's live page ownership,
    /// and its available and local free lists must be valid for that page. The
    /// caller must have exclusive write access to the page-local list fields
    /// and `free_is_zero` if a local-list transfer is required.
    #[inline(always)]
    pub(crate) unsafe fn try_ensure_available(self) -> Result<AvailablePage<'h>, LocalPage<'h>> {
        let page = self.held();
        if page.has_immediate_free() {
            // SAFETY: the observed non-empty available list establishes the
            // available-page witness for the same locally owned page.
            return Ok(unsafe { AvailablePage::new_unchecked(page.ptr()) });
        }
        let local = page.local_free();
        if local.is_empty() {
            return Err(self);
        }
        // SAFETY: the available list was observed empty and `local` is the
        // current non-empty local list loaded from this same owner.
        unsafe { self.transfer_local_to_available(local) };
        // SAFETY: the ordered transfer just published a non-empty available
        // list for this same locally owned page.
        Ok(unsafe { AvailablePage::new_unchecked(page.ptr()) })
    }

    /// Push a block freed by the owner onto the available list (LIFO reuse),
    /// returning the updated used count and preserving the `LocalPage` capability
    /// so the caller can perform any consuming retire/unfull transition directly.
    ///
    /// # Safety
    /// `self` must remain the current thread's live page. `block` must be a
    /// valid free block owned by that page, and the caller must exclusively own
    /// its link word plus the page's available-list head, `free_is_zero`, and
    /// used-count transition.
    #[inline(always)]
    pub(crate) unsafe fn push_free_block(self, block: FreeBlock) -> (UsedBlockCount, Self) {
        let page = self.held();
        #[cfg(rimalloc_model_trace)]
        let index =
            crate::allocator::model_trace::block_index(&page, block.as_ptr().as_ptr().cast());
        let free = page.free();
        let new_free = unsafe { free.push(&self, block) };
        let used = unsafe {
            self.publish_recycled_available(new_free);
            let used = page.used().decrement();
            // Negative control for the trace replay: lose one free's count.
            #[cfg(rimalloc_model_trace_mutant = "lost-free-count")]
            let used = if crate::allocator::model_trace::mutate_once() {
                page.used()
            } else {
                used
            };
            page.set_used(used);
            used
        };
        model_event!(Free, page.ptr().as_ptr().addr(), index, used.get());
        (used, self)
    }
}

impl AbandonedPage {
    /// Atomically refine an abandoned-page witness into temporary ownership.
    /// The consumed abandoned witness carries the live atomic-field protocol.
    #[inline(always)]
    pub(crate) fn try_claim_ownership(self) -> Result<OwnedAbandonedPage, AbandonedPage> {
        let page = self.page_ref();
        let atomic = unsafe { page.ptr().thread_free_cell() };
        // SAFETY: the consumed abandoned witness keeps this atomic field live
        // and permits only its atomic ownership transition.
        if atomic.claim_ownership() {
            Ok(unsafe { OwnedAbandonedPage::new_unchecked(page.ptr()) })
        } else {
            Err(self)
        }
    }

    #[inline(always)]
    pub(crate) fn remote_free_page(self) -> ForeignPage {
        unsafe { ForeignPage::new_unchecked(self.page_ref().ptr()) }
    }
}

impl AbandonedMappedPage {
    #[inline(always)]
    pub(crate) fn remote_free_page(self) -> ForeignPage {
        unsafe { ForeignPage::new_unchecked(self.page()) }
    }
}

impl OwnedAbandonedPage<Unpublished> {
    #[inline(always)]
    /// The all-free page belongs to no heap, so its proof is `'static`.
    pub(crate) fn try_mark_all_free(self) -> Result<AllFreePage<'static, Abandoned>, Self> {
        let page = self.held();
        if page.all_free() {
            // SAFETY: the claim holds the page, which has no block in use.
            Ok(unsafe { AllFreePage::new_unchecked(page.ptr()) })
        } else {
            Err(self)
        }
    }
}

impl<'h> AllFreePage<'h, Detached> {
    /// # Safety
    /// `page` must have no block in use.
    #[inline(always)]
    pub(super) unsafe fn detached_unchecked(page: DetachedPage<'h>) -> Self {
        unsafe { Self::new_unchecked(page.page()) }
    }

    /// The thread heap that owns the page: the current thread's, which lives
    /// for as long as `scope`.
    #[inline(always)]
    pub(crate) fn owner<'s>(&self, scope: &'s ThreadScope) -> ThreadHeapLocal<'s> {
        // SAFETY: a detached page belongs to the current thread's heap.
        unsafe { ThreadHeapLocal::new_unchecked(scope, self.held().theap()) }
    }
}

impl AllFreePage<'_, Detached> {
    /// Clear the page's owner. An all-free, detached page with no owner is an
    /// abandoned page whose claim this thread still holds, in no abandoned set,
    /// which is what a release takes.
    #[inline]
    pub(crate) fn abandon(self) -> AllFreePage<'static, Abandoned> {
        // SAFETY: the page is linked in no queue, which is what an ownerless
        // page must be.
        unsafe { self.held().set_theap(None) };
        model_event!(Abandon, self.page().as_ptr().addr());
        // SAFETY: still held and all free; ownerless now, so abandoned.
        unsafe { AllFreePage::new_unchecked(self.page()) }
    }
}

impl<'h> AllFreePage<'h, Full> {
    /// # Safety
    /// `page` must be a full-queue page whose blocks are all free.
    #[inline(always)]
    pub(super) unsafe fn full_unchecked(page: FullPage<'h>) -> Self {
        unsafe { Self::new_unchecked(page.page()) }
    }
}

#[must_use = "allocator state capabilities must be consumed or explicitly returned"]
/// A single-load snapshot coupling a page's free path with the corresponding
/// owner capability.
pub(crate) enum FreeRouteSnapshot<'h> {
    LocalFast(LocalPage<'h>),
    LocalSlow(LocalPage<'h>),
    ForeignPlain(ForeignPage),
    ForeignSlow(ForeignPage),
    Abandoned(AbandonedPage),
    AbandonedMapped(AbandonedMappedPage),
}

#[must_use = "allocator state capabilities must be consumed or explicitly returned"]
pub(crate) enum PageAbandonOutcome {
    Abandoned,
    Destroyed,
}

#[must_use = "abandoned dispositions must be consumed or explicitly returned"]
pub(crate) enum AbandonedDisposition<'h> {
    StillAbandoned,
    Mapped,
    Reclaimed(ActivePage<'h>),
    Destroyed(DestroyedPage),
}

impl<'h> AbandonedDisposition<'h> {
    /// Explicitly discharge the terminal disposition at a caller that does
    /// not need to continue with the resulting page state.
    #[inline(always)]
    pub(crate) fn discard(self) {
        match self {
            Self::StillAbandoned | Self::Mapped => {}
            Self::Reclaimed(page) => {
                let _ = page.held();
            }
            Self::Destroyed(page) => {
                let _ = page.page();
            }
        }
    }
}

impl PagePtr {
    /// Load and classify this page's current free-route owner state once.
    ///
    /// # Safety
    /// `self` must identify live initialized page metadata registered for the
    /// free operation, and `current` must identify the executing thread.
    #[inline(always)]
    pub(crate) unsafe fn snapshot_free_route<'h>(self, current: ThreadId) -> FreeRouteSnapshot<'h> {
        let tid = unsafe { self.thread_id_cell().load() };
        match tid.classify_free_path(current) {
            FreePathKind::LocalFast => {
                // SAFETY: the owner bits classify this page as local to `current`.
                FreeRouteSnapshot::LocalFast(unsafe { LocalPage::new_unchecked(self) })
            }
            FreePathKind::LocalSlowFlags => {
                // SAFETY: the owner bits classify this page as local to `current`.
                FreeRouteSnapshot::LocalSlow(unsafe { LocalPage::new_unchecked(self) })
            }
            remote_path => {
                if tid.is_abandoned() {
                    // SAFETY: the thread-id word marks this page as abandoned.
                    FreeRouteSnapshot::Abandoned(unsafe { AbandonedPage::new_unchecked(self) })
                } else if tid.is_abandoned_mapped() {
                    // SAFETY: the thread-id word marks this page as abandoned-mapped.
                    FreeRouteSnapshot::AbandonedMapped(unsafe {
                        AbandonedMappedPage::new_unchecked(self)
                    })
                } else if matches!(remote_path, FreePathKind::RemotePlain) {
                    // SAFETY: the owner bits classify this page as foreign to `current`.
                    FreeRouteSnapshot::ForeignPlain(unsafe { ForeignPage::new_unchecked(self) })
                } else {
                    // SAFETY: the owner bits classify this page as foreign to `current`.
                    FreeRouteSnapshot::ForeignSlow(unsafe { ForeignPage::new_unchecked(self) })
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "states_tests.rs"]
mod tests;
