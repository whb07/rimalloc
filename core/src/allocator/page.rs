//! Page management

use core::ptr;

use crate::allocator::arena::{ArenaPageAllocation, PurgeMode, VisitScope};
#[cfg(feature = "bench-diagnostics")]
use crate::allocator::bench_diagnostics;
use crate::allocator::block::PageKeys;
#[cfg(debug_assertions)]
use crate::allocator::block::{ThreadFreeOwner, ThreadFreeWord};
use crate::allocator::config::{
    BIN_FULL, ENCODE_FREELIST, KIB, PADDING_ENABLED, PAGE_ALIGN, STATS_ENABLED,
};
use crate::allocator::heap::HeapRef;
use crate::allocator::init::{default_theap, thread_init};
use crate::allocator::layout::{AllocatedBlock, LayoutRequest, Zeroed};
use crate::allocator::model_trace::model_event;
use crate::allocator::options::{self, error_message};
use crate::allocator::os;
use crate::allocator::page_map;
use crate::allocator::policy::CompatPolicy;
use crate::allocator::ptr::ptr_is_aligned;
use crate::allocator::scalar::{
    Alignment, Bin, BlockSize, DiagnosticError, HugeAlignment, PaddedSize, RequestedSize,
};
use crate::allocator::thread_heap::{HeapToken, ThreadHeapLocal, ThreadHeapPtr, ThreadScope};
use crate::allocator::tracking;
use crate::internal::{SECURE_MODE, alloc_debug_assert};
use crate::pal::Pal;

pub(crate) use crate::allocator::config::PADDING_SIZE;

pub(crate) mod access;
pub(crate) mod batch;
pub(crate) mod bins;
mod extend;
mod lifecycle;
pub(crate) mod model;
pub(crate) mod queues;
pub(crate) mod states;

pub(crate) use access::{HeldPage, PageRef};
pub use batch::{BatchValidationError, RemoteFreeBatch, detach_local_free_batch};
#[cfg(any(test, feature = "bench-diagnostics"))]
pub(crate) use model::PageOwnerId;
pub use model::offsets;
#[cfg(test)]
pub(crate) use model::{AtomicPageThreadId, PageFlags, PageStart, PageThreadId};
pub use model::{
    FreePathKind, Page, PageBlockLayout, PageBlockRange, PagePtr, ThreadId, empty_page,
};
pub(crate) use queues::{
    LocalNormalQueue, NormalPageQueue, PageQueue, PageQueueKind, PageQueuePtr,
};
use queues::{NormalQueue, QueuedPage};
pub(crate) use states::{
    Abandoned, AbandonedDisposition, AbandonedPage, Active, ActivePage, AllFreePage, AvailablePage,
    DestroyedPage, Detached, DetachedPage, ForeignPage, FreeRouteSnapshot, Full, FullPage,
    LocalClass, LocalPage, OwnedAbandonedPage, PageAbandonOutcome, PageFreeListOwner, PageHandle,
    Published, RemoteFreeTransition, Uninit, Unpublished,
};
#[cfg(test)]
mod tests;
pub(crate) use bins::bin_block_size;
pub(crate) use bins::{
    bin_from_block_size, bin_from_padded, bin_from_usable, direct_bin_from_padded,
    rounded_alloc_size_typed,
};

#[cfg(debug_assertions)]
pub const DEFAULT_OS_PAGE_SIZE: usize = 4096;
pub(crate) use crate::allocator::config::{
    LARGE_MAX_OBJ_SIZE, LARGE_PAGE_SIZE, MEDIUM_PAGE_SIZE, SMALL_PAGE_SIZE,
};
pub const PAGE_OSPAGE_BLOCK_ALIGN2: usize = 4 * KIB;
pub const SMALL_MAX_OBJ_SIZE: usize = (SMALL_PAGE_SIZE - PAGE_OSPAGE_BLOCK_ALIGN2) / 6;
pub const MEDIUM_MAX_OBJ_SIZE: usize = (MEDIUM_PAGE_SIZE - PAGE_OSPAGE_BLOCK_ALIGN2) / 6;
pub const MAX_ALLOC_SIZE: usize = isize::MAX as usize;

impl<'h> FullPage<'h> {
    /// Move a full page back to its owning heap's normal block-size queue.
    #[cold]
    #[inline(never)]
    pub(crate) fn move_from_full_queue(self) -> ActivePage<'h> {
        alloc_debug_assert!(self.held().is_in_full());
        self.into_queued().unfull()
    }
}

/// Set once a thread other than the main thread initializes its allocator state or frees a
/// block of a page it does not own (Rust-only). Until then full pages stay in their owner's
/// full queue, where the owner's next free returns them without atomics. A free by another
/// thread does not take a page off that queue, so the owner must stop keeping pages there.
pub(crate) static PROCESS_MULTI_THREADED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Record that a thread other than a page's owner uses the allocator.
#[inline(always)]
pub(crate) fn note_other_thread() {
    use core::sync::atomic::Ordering::Relaxed;
    // Read first: every remote free runs this, and a store would contend.
    if !PROCESS_MULTI_THREADED.load(Relaxed) {
        PROCESS_MULTI_THREADED.store(true, Relaxed);
    }
}

impl HeapToken<'_> {
    /// Abandon the full pages a theap kept while the process had one thread, as C would have when they
    /// filled, once another thread exists to reclaim them.
    // `&mut` is the token's exclusivity: it may free the heap's pages.
    #[allow(clippy::needless_pass_by_ref_mut)]
    pub(crate) fn abandon_kept_full_pages<P: Pal>(&mut self) {
        if !self.allow_page_abandon()
            || !PROCESS_MULTI_THREADED.load(core::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        let full_queue = self.page_queue(Bin::FULL);
        // SAFETY: the token owns the live theap and its queues; each iteration abandons (or frees)
        // the first full-queue page, removing it from the queue.
        unsafe {
            while let Some(first) = full_queue.as_ref().first() {
                let full = FullPage::new_unchecked(first);
                let _ = LocalClass::Full(full).abandon::<P>(true);
            }
        }
    }
}

impl ActivePage<'_> {
    /// Move this page, which has no block available now, to its heap's full
    /// queue, or abandon it when the heap's policy says so.
    #[inline]
    pub(crate) fn move_to_full_queue<P: Pal>(self) {
        let page = self.held();
        alloc_debug_assert!(!page.has_immediate_free());
        alloc_debug_assert!(!page.is_in_full());
        // SAFETY: an active page is owned, and its owning thread heap is live.
        let allow_page_abandon = unsafe { page.theap().as_ref() }.allow_page_abandon()
            && PROCESS_MULTI_THREADED.load(core::sync::atomic::Ordering::Relaxed);
        if allow_page_abandon {
            let _ = LocalClass::Active(self).abandon::<P>(true);
        } else {
            self.into_queued()
                .into_full()
                .collect_free_lists::<P>(false);
        }
    }

    /// [`Self::move_to_full_queue`], out of line: the generic fast path moves
    /// a large-block page it just filled, as C's generic path does.
    #[cold]
    #[inline(never)]
    fn move_to_full_cold<P: Pal>(self) {
        self.move_to_full_queue::<P>();
    }
}

impl QueuedPage<'_, NormalQueue> {
    /// Move this page, which has no block available now, to its heap's full
    /// queue, or abandon it when the heap's policy says so.
    pub(crate) fn move_to_full_queue<P: Pal>(self) {
        self.into_active().move_to_full_queue::<P>();
    }
}

impl<'h> AllFreePage<'h, Active> {
    /// Unlink an all-free active page from its queue and release it.
    pub(crate) fn free_from_normal<P: Pal>(self) -> DestroyedPage {
        self.unlink().free_detached::<P>()
    }

    /// Retire a sole all-free normal page, or release it immediately when it cannot be retained.
    #[cold]
    #[inline(never)]
    pub(crate) fn retire<P: Pal>(self) {
        let page_ptr = self.held();
        // SAFETY: the caller keeps this all-free page, its current queue, and adjacent queue
        // metadata live and stable under exclusive local ownership. This preflight validates the
        // page and snapshots whether it is the sole non-special queue member.
        let (queue, is_sole) = unsafe {
            alloc_debug_assert!(page_ptr.all_free());

            if page_ptr.retire_expire().is_some() {
                return;
            }

            let queue = page_ptr.ptr().queue();
            let is_sole = !queue.as_ref().is_special()
                && queue.as_ref().first() == Some(page_ptr.ptr())
                && queue.as_ref().last() == Some(page_ptr.ptr());
            (queue, is_sole)
        };

        if is_sole {
            // The sole page stays in its queue and counts down;
            // `collect_retired_pages` releases it if it is still all free then.
            // SAFETY: no block of an all-free page is in use, interior or not;
            // a page linked in a queue is not abandoned.
            let theap_ptr = unsafe {
                page_ptr.clear_has_interior_pointers();
                page_ptr.theap()
            };
            page_ptr.set_retire_expire(Some(CompatPolicy::retire_expire(page_ptr.block_size())));
            // SAFETY: the page's owner is the current, live thread heap, whose
            // statistics and retirement bounds this thread alone changes; `queue`
            // is one of its queues.
            unsafe {
                if STATS_ENABLED {
                    theap_ptr.as_ref().stats().pages_retire.increase(1);
                }
                let index = theap_ptr.as_ref().queue_index_of(queue.as_ref());
                alloc_debug_assert!(index.is_some_and(|i| i < BIN_FULL));
                if let Some(index) = index {
                    let (min, max) = theap_ptr.as_ref().retired_bounds();
                    theap_ptr
                        .as_ref()
                        .set_retired_bounds(min.min(index), max.max(index));
                }
            }
            alloc_debug_assert!(page_ptr.all_free());
            return;
        }

        let _ = self.free_from_normal::<P>();
    }
}

impl<'h> AllFreePage<'h, Full> {
    /// Unlink an all-free full page from the full queue and release it.
    #[cold]
    #[inline(never)]
    pub(crate) fn free_from_full<P: Pal>(self) -> DestroyedPage {
        self.unlink().free_detached::<P>()
    }
}

impl<'h> AllFreePage<'h, Detached> {
    /// Release a detached all-free page to its arena.
    fn free_detached<P: Pal>(self) -> DestroyedPage {
        alloc_debug_assert!(self.held().all_free());
        // SAFETY: no block of an all-free page is in use, interior or not.
        unsafe { self.held().clear_has_interior_pointers() };
        let scope = ThreadScope::new();
        let owner = self.owner(&scope);
        let tld = owner.tld();
        let destroyed = self.abandon().release_to_arena::<P>(Some(owner));
        // The TLD is the thread's, not the released page's.
        tld.collect_arenas::<P>(PurgeMode::Scheduled, VisitScope::Partial);
        destroyed
    }
}

/// Reached only from the assembly fast path of the interposed `free`.
///
/// # Safety
/// `page` must be a live active page owned by the calling thread whose used
/// count just reached zero.
pub unsafe fn retire_page<P: Pal>(page: *mut Page) {
    unsafe {
        let active = ActivePage::new_unchecked(PagePtr::new_unchecked(page));
        let Ok(all_free) = active.try_mark_all_free() else {
            alloc_debug_assert!(false);
            return;
        };
        all_free.retire::<P>();
    }
}

impl HeapToken<'_> {
    // `&mut` is the token's exclusivity: it may free the heap's pages.
    #[allow(clippy::needless_pass_by_ref_mut)]
    pub(crate) fn collect_retired_pages<P: Pal>(&mut self, force: bool) {
        // The bounds are a hint: a bin outside the normal queues holds no
        // counting-down page (`AllFreePage::retire`) and is skipped.
        let (retired_min, retired_max) = self.retired_bounds();

        let mut min = BIN_FULL;
        let mut max = 0usize;
        let local = self.local();
        for bin in retired_min..=retired_max.min(BIN_FULL) {
            let Some(queue) = u16::try_from(bin)
                .ok()
                .and_then(Bin::new)
                .and_then(|bin| local.normal_queue(bin))
            else {
                continue;
            };
            // SAFETY: the front page's capability ends with this iteration, and
            // the loop releases no page but it.
            let Some(front) = (unsafe { queue.pages() }).next() else {
                continue;
            };
            let page = front.held();
            if page.retire_expire().is_none() {
                continue;
            }
            if !page.all_free() {
                page.reset_retire_expire();
                continue;
            }
            let expire = page.decrement_retire_expire();
            if expire.is_none() || force {
                if expire.is_some() {
                    page.reset_retire_expire();
                }
                if let Ok(all_free) = front.into_active().try_mark_all_free() {
                    let _ = all_free.free_from_normal::<P>();
                } else {
                    alloc_debug_assert!(false);
                }
                continue;
            }

            min = min.min(bin);
            max = max.max(bin);
        }

        self.set_retired_bounds(min, max);
    }
}

impl<'h> LocalClass<'h> {
    /// Release the page if every block is free, or give it back.
    pub(crate) fn try_release<P: Pal>(self) -> Result<DestroyedPage, Self> {
        match self {
            Self::Full(page) => page
                .try_mark_all_free()
                .map(AllFreePage::free_from_full::<P>)
                .map_err(Self::Full),
            Self::Active(page) => page
                .try_mark_all_free()
                .map(AllFreePage::free_from_normal::<P>)
                .map_err(Self::Active),
        }
    }

    /// Unlink and abandon a current-thread page, or release it when collection
    /// finds every block free.
    /// With `retain_theap_hint` the abandoned page keeps its former thread
    /// heap's address as a reclaim hint. The hint is only ever compared, so it
    /// may outlive that heap.
    pub(crate) fn abandon<P: Pal>(self, retain_theap_hint: bool) -> PageAbandonOutcome {
        let scope = ThreadScope::new();
        self.local().collect_free_lists::<P>(false);
        let detached = match self.try_release::<P>() {
            Ok(_) => return PageAbandonOutcome::Destroyed,
            Err(Self::Full(page)) => page.unlink(),
            Err(Self::Active(page)) => page.unlink(),
        };
        // Snapshot the owner and its TLD before the owner is cleared and the
        // page is possibly released.
        let owner = detached.owner(&scope);
        let tld = owner.tld();
        // Keep the same-thread reclaim hint only when `owner` stays alive; a
        // thread that is exiting leaves none.
        let outcome = detached
            .abandon(retain_theap_hint)
            .abandon_to_arena::<P>(owner);
        tld.collect_arenas::<P>(PurgeMode::Scheduled, VisitScope::Partial);
        outcome
    }
}

impl HeapToken<'_> {
    /// Allocate, reclaim if needed, and publish one page into its home queue:
    /// the queue of this heap that `block_size` selects, or the huge queue.
    /// The token carries the rest of what it needs: an exclusive current-thread
    /// heap, callbacks that neither unwind nor re-enter, and no racing teardown.
    ///
    /// # Safety
    /// The returned proof is not tied to the token: the caller must not use it past
    /// its own borrow of the token.
    #[inline(never)]
    unsafe fn alloc_fresh_page_for_queue<'h, P: Pal>(
        &mut self,
        block_size: BlockSize,
        page_alignment: Option<Alignment>,
    ) -> Option<ActivePage<'h>> {
        // SAFETY: the page it returns is this function's, which ties it to the caller's borrow.
        let allocation = unsafe { self.alloc_page_from_arenas::<P>(block_size, page_alignment) }?;
        let page = match allocation {
            ArenaPageAllocation::Claimed(page) => {
                // SAFETY: the claimed abandoned page, current-thread owner, arena registration,
                // geometry, and free-list metadata remain live and exclusively owned while reclaim
                // consumes the claim and publishes the matching Active capability.
                let page = unsafe { page.reclaim_for::<P>(self.local()) };
                if !page.held().has_immediate_free() {
                    if page.held().is_expandable() {
                        self.extend_page_free::<P>(page.held()).ok()?;
                    } else {
                        alloc_debug_assert!(false);
                        return None;
                    }
                }
                page
            }
            ArenaPageAllocation::Fresh(page) => page.push_front(),
        };
        alloc_debug_assert!(page.held().block_size().get() >= block_size.get());
        Some(page)
    }

    /// Give `page_uninit` this heap as its owner, and its keys, or hand it
    /// back when its geometry is unusable.
    /// The token carries the rest of what it needs: an exclusive current-thread
    /// heap, callbacks that neither unwind nor re-enter, and no racing teardown.
    ///
    /// # Safety
    /// `page_uninit` must be a fresh page registered in the page map, with its MemId,
    /// geometry and backing set up, no used blocks, empty lists and links, and
    /// its thread-free owner bit claimed.
    /// The returned proof is not tied to the token: the caller must not use it past
    /// its own borrow of the token.
    #[inline(never)]
    pub(crate) unsafe fn init_page<'h, P: Pal>(
        &mut self,
        page_uninit: PageHandle<Uninit>,
    ) -> Result<DetachedPage<'h>, PageHandle<Uninit>> {
        let page_heap = self
            .heap()
            .map(HeapRef::ptr)
            .filter(|&heap| !heap.is_main());
        let page_ptr = page_uninit.ptr();
        let page = page_uninit.held();
        // SAFETY: `page_uninit` is the sole capability for this live detached page. Publish the selected
        // heap field before its thread-heap owner, preserving the initialization order exactly.
        unsafe {
            page_ptr.set_heap(page_heap);
            page.set_theap(Some(self.ptr()));
        }

        let Some(area) = page.area() else {
            alloc_debug_assert!(false);
            return Err(page_uninit);
        };
        // SAFETY: the projected live committed block area is placed into tracking no-access state before
        // any geometry validation or free-list initialization, preserving the original transition.
        unsafe {
            tracking::mem_noaccess(area.start().as_ptr(), area.byte_len());
        }
        #[cfg(debug_assertions)]
        {
            alloc_debug_assert!(area.byte_len() / page.block_size().get() < (1usize << 16));
            alloc_debug_assert!(page.reserved().get() > 0);
        }

        if PADDING_ENABLED || ENCODE_FREELIST {
            // SAFETY: the caller exclusively owns the live current-thread random state and fresh page
            // keys. Draw key zero, then key one, then publish both together exactly as before.
            unsafe {
                let key0 = self.random_next();
                let key1 = self.random_next();
                page_ptr.set_keys(PageKeys::from_raw([key0, key1]));
            }
        }

        #[cfg(debug_assertions)]
        // SAFETY: the caller holds the sole fresh-page capability with all metadata and keys
        // initialized above; protocol publication is excluded until activation.
        unsafe {
            alloc_debug_assert!(!page.theap_raw().is_null());
            alloc_debug_assert!(page.theap_raw() == page.theap().as_ptr());
            alloc_debug_assert!(page.capacity().get() == 0);
            alloc_debug_assert!(page.free().is_empty());
            alloc_debug_assert!(page.used().get() == 0);
            alloc_debug_assert!(page.is_owned());
            alloc_debug_assert!(
                page_ptr.thread_free_cell().load_relaxed()
                    == ThreadFreeWord::from_parts(None, ThreadFreeOwner::Owned,)
            );
            alloc_debug_assert!(page_ptr.queue_next().is_none());
            alloc_debug_assert!(page_ptr.queue_prev().is_none());
            alloc_debug_assert!(page.retire_expire().is_none());
            alloc_debug_assert!(!page.has_interior_pointers());
            if ENCODE_FREELIST || PADDING_ENABLED {
                let keys = page.keys();
                alloc_debug_assert!(keys.as_raw()[0] != 0);
                alloc_debug_assert!(keys.as_raw()[1] != 0);
            }
        }

        // SAFETY: the caller exclusively owns the current-thread page's capacity/free-list mutation;
        // backing and commit callback state remain valid. Failure leaves the same Uninit capability.
        model_event!(@record_init page.live());
        if self.extend_page_free::<P>(page).is_err() {
            return Err(page_uninit);
        }
        // Successful extension established the initialized available list; the typed transition
        // consumes the sole Uninit capability exactly once with its matching owner.
        // SAFETY: the proof goes to this function's caller, whose contract ties it.
        let fresh = unsafe { page_uninit.initialize(self.local()) };
        alloc_debug_assert!(fresh.held().has_immediate_free());
        Ok(fresh)
    }
}

impl OwnedAbandonedPage<Unpublished> {
    #[inline(never)]
    /// # Safety
    /// `self` must carry the caller's active ownership claim for a live initialized abandoned
    /// page that is detached from thread-owned queues and not concurrently claimed, destroyed, or
    /// non-protocol mutated. Its slice/block geometry, backing, encoded keys, and abandoned/local/
    /// remote free-list metadata must remain stable; protocol atomic remote-free publication is
    /// permitted. `target` must remain the live current-thread heap selected to receive the page,
    /// with exclusive mutation of its local queues, page association, free lists, and statistics
    /// and no concurrent teardown or relinking. The target queue derived from the page block size
    /// must remain live and belong to `target`. Any registered diagnostic callback reached while
    /// collecting lists must remain valid for synchronous invocation and must not unwind. This
    /// call consumes the owned-abandoned transition, reassigns the owner, publishes the page in
    /// the target normal queue, and returns the resulting active-page witness.
    pub(crate) unsafe fn reclaim_for<'h, P: Pal>(
        self,
        target: ThreadHeapLocal<'_>,
    ) -> ActivePage<'h> {
        let page_ptr = self.held();
        // SAFETY: the caller supplies the live exclusively claimed abandoned page, stable geometry
        // and free-list metadata, plus the live current-thread target with exclusive queue
        // mutation. This coherent epoch validates the claim/geometry, reassigns ownership,
        // collects protocol remote frees, derives the target queue, and consumes the claim into
        // its sole queue publication.
        let queued = unsafe {
            alloc_debug_assert!(ptr_is_aligned(page_ptr.slice_start(), PAGE_ALIGN,));
            alloc_debug_assert!(
                page_map::lookup::<P, _>(page_ptr.start().as_ptr()) == Some(page_ptr.ptr())
            );
            alloc_debug_assert!(page_ptr.is_owned());
            alloc_debug_assert!(page_ptr.is_abandoned());

            page_ptr.set_theap(Some(target.ptr()));
            model_event!(Reclaim, page_ptr.ptr().as_ptr().addr());

            self.collect_free_lists::<P>(false);
            self.into_reclaimed(target).push_back()
        };
        queued.into_active()
    }
}

/// Validate one queue's linked-page topology and classification against its owning thread heap.
///
/// # Safety
/// `theap` must be a live initialized locally owned thread heap, under current-thread ownership or
/// exclusive initialization/teardown access, and `pq` must be the exact live queue selected from
/// that heap's fixed bin table. The queue's endpoints, count, and block-size classification and the
/// finite linked chain's page links, owner association, classification, geometry, metadata, and
/// backing must remain initialized, live, readable, and stable throughout traversal. The caller
/// must exclude concurrent relink, non-protocol metadata mutation, page or heap teardown, and
/// incompatible diagnostic callback reentry. Protocol atomic remote-free publication is permitted
/// because this validation does not inspect or mutate remote free-list heads. Any diagnostic
/// callback and opaque callback arguments reached by a failed assertion must remain valid and must
/// not unwind.
#[cfg(test)]
#[inline]
pub(crate) unsafe fn page_queue_is_valid(theap: ThreadHeapLocal, pq: PageQueuePtr) -> bool {
    let theap = theap.ptr().as_ptr();
    let mut count = 0usize;
    let mut prev = None;
    // SAFETY: the caller keeps this queue's initialized classification stable.
    let kind = unsafe { pq.as_ref().kind() };
    for page_ptr in unsafe { pq.iter() } {
        alloc_debug_assert!(unsafe { page_ptr.queue_prev() } == prev);
        if unsafe { page_ptr.as_live().is_in_full() } {
            alloc_debug_assert!(kind == PageQueueKind::Full);
        } else if unsafe { page_ptr.as_live().is_huge() } {
            alloc_debug_assert!(kind == PageQueueKind::Huge);
        } else {
            alloc_debug_assert!(
                kind.block_size()
                    .is_some_and(|sz| unsafe { page_ptr.as_live().block_size() } == sz)
            );
        }
        alloc_debug_assert!(unsafe { page_ptr.as_held().theap_raw() } == theap);
        if unsafe { page_ptr.queue_next() }.is_none() {
            alloc_debug_assert!(unsafe { pq.as_ref().last() }.is_some_and(|last| last == page_ptr));
        }
        count += 1;
        prev = Some(page_ptr);
    }
    // SAFETY: the caller keeps the queue count initialized and stable. Keeping this read in the
    // assertion operand preserves its assertion-only evaluation.
    alloc_debug_assert!(unsafe { pq.as_ref().count() } == count);
    true
}

impl ThreadHeapPtr {
    /// Select the owning heap queue implied by one page's classification.
    ///
    /// # Safety
    /// `self` must be nonnull and point to the live initialized locally owned
    /// thread heap associated with `page`, under current-thread ownership or
    /// exclusive initialization/reclaim/teardown access. `page` must be nonnull
    /// live initialized allocator metadata with a nonzero block size; its full
    /// flag, huge-page geometry/MemId/reserved metadata, block size, and owner
    /// association must remain stable. The heap's complete fixed queue table and
    /// every selected queue block-size field must remain live, initialized, and
    /// stable. The page need not yet be linked in the selected queue. Concurrent
    /// local classification, owner, geometry, queue-table mutation, or teardown is
    /// excluded; protocol atomic remote-free publication is permitted. Any
    /// diagnostic callback and opaque argument reached by an assertion must remain
    /// valid, must not incompatibly reenter these page/heap metadata, and must not
    /// unwind.
    #[inline]
    pub(super) unsafe fn page_queue_of(self, page: PagePtr) -> PageQueuePtr {
        // SAFETY: the caller keeps the page's initialized classification and geometry live and stable;
        // the helper preserves the full-then-huge-then-normal read order.
        let bin = unsafe { page.as_live().bin() };
        // `PagePtr::bin` already selected the full, huge, or size-class bin; index the
        // queue table with it rather than recomputing the bin.
        // SAFETY: the bin is bounded by `PagePtr::bin`, and the caller keeps the complete
        // initialized queue table live through its exact address projection.
        let pq = unsafe { self.as_ref().page_queue(bin) };
        // SAFETY: the caller keeps the page and selected queue classification metadata stable. Keeping
        // every repeated read in this assertion operand preserves its block-size, huge, then full
        // short-circuit order and assertion-only evaluation.
        alloc_debug_assert!(unsafe {
            pq.as_ref()
                .block_size()
                .is_some_and(|sz| page.as_live().block_size() == sz)
                || (page.as_live().is_huge() && pq.as_ref().is_huge())
                || (page.as_live().is_in_full() && pq.as_ref().is_full())
        });
        pq
    }
}

impl HeapToken<'_> {
    /// Single scan-and-allocate pass over `queue` for [`Self::find_free_page_in_queue`].
    ///
    /// # Safety
    /// The returned proof is not tied to the token: the caller must not use it past
    /// its own borrow of the token.
    #[inline(never)]
    unsafe fn find_free_page_in_queue_once<'h, P: Pal>(
        &mut self,
        local_queue: LocalNormalQueue<'_>,
    ) -> Option<ActivePage<'h>> {
        let queue = local_queue.queue();
        let block_size = local_queue.block_size();
        let mut count = 0usize;
        let mut candidate_limit = 0usize;
        // Full pages the search meets wait at the end of the queue, at most
        // `retain` of them; the walk stops when it reaches
        // the first one it moved there.
        let retain = CompatPolicy::initial_full_retain(block_size, self.page_full_retain());
        let mut first_moved: Option<PagePtr> = None;
        let mut page_candidate: Option<QueuedPage<'h, NormalQueue>> = None;
        #[cfg(feature = "bench-diagnostics")]
        let mut failed_extend = false;
        #[cfg(feature = "bench-diagnostics")]
        let mut selected_position = 0usize;

        // SAFETY: the capabilities stay within this call, under the caller's
        // borrow of the token; the loop changes only the pages it holds.
        for current in unsafe { local_queue.pages::<'h>() } {
            if first_moved == Some(current.page()) {
                break;
            }
            count += 1;
            candidate_limit = candidate_limit.saturating_sub(1);

            let mut immediate_available = current.held().has_immediate_free();
            // With a candidate in hand the walk stops at a waiting page that no
            // other thread has freed into, rather than collect it again: a
            // page's free list is extended a few blocks at a time, so a search
            // comes every few allocations. One with remote frees is collected,
            // so freed memory is reused; with no candidate, all are looked at
            // before a fresh page is taken.
            if !immediate_available && page_candidate.is_some() && !current.held().is_expandable() {
                // SAFETY: the capability is used here, under the token's borrow.
                let (_, _, waiting) =
                    unsafe { local_queue.waiting_full_pages::<'h>(retain, current.page()) };
                // SAFETY: a page linked in this heap's queue.
                if waiting
                    && unsafe { current.page().thread_free_cell() }
                        .load_relaxed()
                        .head_raw()
                        .is_null()
                {
                    break;
                }
            }
            if !immediate_available {
                current.collect_free_lists::<P>(false);
                immediate_available = current.held().has_immediate_free();
            }

            if !immediate_available && !current.held().is_expandable() {
                let here = current.page();
                // SAFETY: the capability is used here, under the token's borrow.
                let (waiting, first_filled, already_waiting) =
                    unsafe { local_queue.waiting_full_pages::<'h>(retain, here) };
                // A page already waiting stays put: moving it again on every
                // search cost a fill-and-drain loop half its instructions.
                if already_waiting {
                    continue;
                }
                // The walk has already read the page after this one, so that
                // page stays where it is.
                // SAFETY: a page linked in this heap's queue.
                let ahead = unsafe { here.queue_next() };
                let evict = first_filled.filter(|page| Some(page.page()) != ahead);
                if waiting < retain || evict.is_some() {
                    // At the cap, the page that filled first gives way: it is
                    // the least likely to get blocks back from its owner soon.
                    if let Some(evict) = evict.filter(|_| waiting >= retain) {
                        evict.move_to_full_queue::<P>();
                    }
                    first_moved.get_or_insert(here);
                    let _ = current.move_to_back();
                } else {
                    alloc_debug_assert!(
                        !current.held().is_in_full() && !current.held().has_immediate_free()
                    );
                    current.move_to_full_queue::<P>();
                }
            } else {
                let replace = match page_candidate.take() {
                    None => {
                        candidate_limit = options::page_candidate_limit();
                        true
                    }
                    Some(prev) if prev.held().all_free() => {
                        // SAFETY: the candidate is an all-free page linked in `queue`.
                        unsafe {
                            let all_free =
                                prev.into_active().try_mark_all_free().unwrap_unchecked();
                            let _ = all_free.free_from_normal::<P>();
                        }
                        true
                    }
                    Some(prev) => {
                        let better = current.held().used() >= prev.held().used()
                            && !current.held().is_mostly_used();
                        if !better {
                            page_candidate = Some(prev);
                        }
                        better
                    }
                };
                if replace {
                    page_candidate = Some(current);
                    #[cfg(feature = "bench-diagnostics")]
                    {
                        selected_position = count;
                    }
                }
                if immediate_available || candidate_limit == 0 {
                    alloc_debug_assert!(page_candidate.is_some());
                    break;
                }
            }
        }

        let stats = self.stats();
        stats.page_searches.increase(count);
        stats.page_searches_count.increase(1);

        let page = page_candidate.and_then(|candidate| {
            if !candidate.held().has_immediate_free() {
                alloc_debug_assert!(candidate.held().is_expandable());
                if self.extend_page_free::<P>(candidate.held()).is_err() {
                    #[cfg(feature = "bench-diagnostics")]
                    {
                        failed_extend = true;
                    }
                    return None;
                }
            }
            alloc_debug_assert!(candidate.held().has_immediate_free());
            Some(candidate)
        });

        let Some(candidate) = page else {
            #[cfg(feature = "bench-diagnostics")]
            bench_diagnostics::page_queue_search(count, false, failed_extend);
            self.collect_retired_pages::<P>(false);
            let fresh = unsafe { self.alloc_fresh_page_for_queue::<P>(block_size, None) }?;
            alloc_debug_assert!(block_size.get() == fresh.held().block_size().get());
            alloc_debug_assert!(unsafe { queue.ptr() == self.ptr().page_queue_of(fresh.page()) });
            #[cfg(feature = "bench-diagnostics")]
            bench_diagnostics::page_queue_fresh_allocation();
            return Some(fresh);
        };

        alloc_debug_assert!(queue.ptr() == unsafe { candidate.page().queue() });
        let queued = candidate.move_to_front();
        queued.held().reset_retire_expire();
        model_event!(@lpage LSelect, &queued.held());
        model_event!(@record_queue self, &local_queue);
        #[cfg(feature = "bench-diagnostics")]
        {
            bench_diagnostics::page_queue_search(count, true, failed_extend);
            bench_diagnostics::page_queue_selected(selected_position);
        }
        Some(queued.into_active())
    }

    /// Search a normal queue for an available page, extending, retiring, releasing, or allocating a
    /// page as required (retrying once if the first pass fails to allocate or extend). A successful
    /// result is the sole active capability returned from this search.
    ///
    /// # Safety
    /// The returned proof is not tied to the token: the caller must not use it past
    /// its own borrow of the token.
    #[inline]
    unsafe fn find_free_page_in_queue<'h, P: Pal>(
        &mut self,
        queue: LocalNormalQueue<'_>,
    ) -> Option<ActivePage<'h>> {
        // SAFETY: the proof goes to this function's caller, whose contract ties it.
        if let Some(page) = unsafe { self.find_free_page_in_queue_once::<P>(queue) } {
            return Some(page);
        }
        #[cfg(feature = "bench-diagnostics")]
        bench_diagnostics::page_queue_retry();
        // SAFETY: as above.
        unsafe { self.find_free_page_in_queue_once::<P>(queue) }
    }

    /// Return an available page from the front of a normal queue or from the complete queue-search
    /// and fresh-page fallback.
    #[inline]
    fn find_free_page_for_size<P: Pal>(
        &mut self,
        queue: LocalNormalQueue<'_>,
    ) -> Option<AvailablePage<'_>> {
        // SAFETY: the return type ties the proof to this call's borrow of the token.
        if let Some(available) = unsafe { self.find_free_page_at_front::<P>(queue) } {
            return Some(available);
        }
        // SAFETY: as above.
        unsafe { self.find_free_page_in_queue::<P>(queue) }
            .and_then(|active| active.try_available().ok())
    }

    /// Fast case for `find_free_page_for_size`: the queue's first page after a quick local collect.
    /// A miss writes nothing.
    ///
    /// # Safety
    /// The returned proof is not tied to the token: the caller must not use it past
    /// its own borrow of the token.
    #[inline(always)]
    unsafe fn find_free_page_at_front<'h, P: Pal>(
        &mut self,
        queue: LocalNormalQueue<'_>,
    ) -> Option<AvailablePage<'h>> {
        if let Some(page) = queue.first() {
            // SAFETY: the caller proves the front page is live and current-thread owned with stable
            // local/available free lists; construct and consume the Local capability exactly once.
            let local = unsafe { LocalPage::new_unchecked(page) };
            // SAFETY: the same exclusive page-local epoch permits the one availability refinement,
            // including its ordered local-to-available transfer when required.
            if let Ok(available) = unsafe { local.try_ensure_available() } {
                let avail_page = available.held();
                if SECURE_MODE
                    && avail_page.capacity().get() < avail_page.reserved().get()
                    && ((self.random_next() & 1) == 1)
                {
                    let _ = self.extend_page_free::<P>(avail_page);
                }
                avail_page.reset_retire_expire();
                return Some(available);
            }
        }
        None
    }

    /// Allocate one singleton huge page into this heap's huge queue and return its
    /// available-list capability.
    #[inline]
    fn alloc_huge_page<P: Pal>(
        &mut self,
        layout: LayoutRequest,
        page_alignment: Option<HugeAlignment>,
    ) -> Option<AvailablePage<'_>> {
        // SAFETY: the return type ties the proof to the token. A page for a
        // huge request is a huge page, so its home queue is the huge queue.
        let active = unsafe {
            self.alloc_fresh_page_for_queue::<P>(
                BlockSize::from_padded(layout.padded()),
                page_alignment.map(HugeAlignment::get),
            )
        }?;
        let page = active.held();
        #[cfg(debug_assertions)]
        alloc_debug_assert!(page.block_size().get() >= layout.padded().get());
        alloc_debug_assert!(page.is_huge());
        alloc_debug_assert!(page.is_singleton());
        if STATS_ENABLED {
            let stats = self.stats();
            stats.malloc_huge.increase(page.block_size().get());
            stats.malloc_huge_count.increase(1);
        }
        active.try_available().ok()
    }

    /// Select an available page for a padded allocation request; an oversized
    /// request is reported and fails.
    #[inline(always)]
    fn find_page_for_size<P: Pal, const EXACT_HUGE: bool>(
        &mut self,
        size: PaddedSize,
        huge_alignment: Option<HugeAlignment>,
    ) -> Option<AvailablePage<'_>> {
        let req_size = size.get().wrapping_sub(PADDING_SIZE);
        if req_size > MAX_ALLOC_SIZE {
            error_message::<P>(
                DiagnosticError::Overflow,
                format_args!("allocation request is too large ({req_size} bytes)\n"),
            );
            return None;
        }

        if huge_alignment.is_some() || size.get() > LARGE_MAX_OBJ_SIZE {
            // SAFETY: the caller keeps the live current-thread heap, OS configuration,
            // heap/arena registries, backing, stats, and callbacks valid through allocation.
            unsafe {
                // Guarded huge blocks keep their exact OS-page-aligned `req_size`
                // so trailing guard placement cannot push the user pointer past the
                // clamped huge-page `PAGE_MAP` registration window (`LARGE_PAGE_SIZE - ARENA_SLICE_SIZE`).
                let block_size = if EXACT_HUGE {
                    size.get()
                } else {
                    os::round_up_alloc_size::<P>(size.get())
                };
                let layout = LayoutRequest::from_padded_unchecked(
                    PaddedSize::new_unchecked(block_size),
                    Zeroed::No,
                );
                self.alloc_huge_page::<P>(layout, huge_alignment)
            }
        } else {
            // SAFETY: `size <= LARGE_MAX_OBJ_SIZE` always maps to a normal bin (`1..BIN_HUGE`).
            let Some(queue) = self.normal_queue(bin_from_padded(size)) else {
                alloc_debug_assert!(false);
                return None;
            };
            self.find_free_page_for_size::<P>(queue)
        }
    }
}

/// Generic allocation boundary used by the C-compatible fast allocation path.
///
/// # Safety
/// `theap` must be null, a supported allocator sentinel, or a live initialized current-thread
/// heap; any nonnull metadata must remain live and readable through localization, and the caller
/// must exclude concurrent local mutation or teardown of the selected heap's TLD, counters, page
/// queues, free lists, and stats. Protocol atomic remote-free publication is permitted. `size`
/// must be the allocator's raw padded-size word (zero is the supported minimum-size sentinel, and
/// nonzero words resulting from caller arithmetic are forwarded unchanged). Bit zero of
/// `zero_huge_alignment` selects zeroing and the remaining bits are the huge-alignment payload;
/// invalid payloads are validated downstream and return null. Process/TLS initialization and all
/// synchronously reached deferred-free, collection, arena commit/purge, and error callbacks plus
/// opaque arguments must remain valid, must not incompatibly reenter the selected heap's local
/// allocation state, and must not unwind.
pub(crate) unsafe fn malloc_generic<P: Pal>(
    theap: Option<ThreadHeapPtr>,
    size: usize,
    zero: bool,
) -> Option<AllocatedBlock> {
    // SAFETY: forwards this function's contract unchanged.
    unsafe { malloc_generic_entry::<P>(theap, size, zero) }
}

impl ThreadHeapPtr {
    /// [`malloc_generic`] for entry points that return a bare pointer.
    ///
    /// Returning one register lets their inlined fast path tail-call this on a miss
    /// instead of setting up a stack frame to unpack the block.
    ///
    /// # Safety
    /// Same contract as [`malloc_generic`].
    #[inline(never)]
    pub(crate) unsafe fn malloc_generic_raw<P: Pal>(
        self,
        size: usize,
        zero: bool,
    ) -> *mut core::ffi::c_void {
        // SAFETY: forwards this function's contract unchanged.
        unsafe { malloc_generic_entry::<P>(Some(self), size, zero) }
            .map_or(ptr::null_mut(), AllocatedBlock::as_c_void)
    }
}

impl HeapToken<'_> {
    /// Allocate from the generic page path. By value, so the out-of-line part
    /// takes the heap in one register; `&mut` callers lend theirs with
    /// [`HeapToken::reborrow`].
    #[inline(always)]
    fn malloc_generic_request_inner<P: Pal, const EXACT_HUGE: bool>(
        mut self,
        layout: LayoutRequest,
        huge_alignment: Option<HugeAlignment>,
    ) -> Option<AllocatedBlock> {
        match self.malloc_generic_fast::<P>(layout.padded().get(), layout.zeroed(), huge_alignment)
        {
            GenericFast::Hit(block) => Some(block),
            GenericFast::Counted => self.malloc_generic_outlined::<P, true, EXACT_HUGE>(
                // SAFETY: `malloc_generic_fast` returns `Counted` only when
                // `zeroed == Zeroed::No` and `huge_alignment.is_none()`.
                unsafe { LayoutRequest::from_padded_unchecked(layout.padded(), Zeroed::No) },
                None,
            ),
            GenericFast::NotCounted => {
                self.malloc_generic_outlined::<P, false, EXACT_HUGE>(layout, huge_alignment)
            }
        }
    }

    pub(crate) fn malloc_generic_request<P: Pal>(
        &mut self,
        layout: LayoutRequest,
        huge_alignment: Option<HugeAlignment>,
    ) -> Option<AllocatedBlock> {
        self.reborrow()
            .malloc_generic_request_inner::<P, false>(layout, huge_alignment)
    }

    /// Like [`Self::malloc_generic_request`], but keeps exact OS-page-aligned huge block
    /// sizes for guarded allocations so trailing guard placement stays inside the
    /// registered `PAGE_MAP` window.
    pub(crate) fn malloc_generic_guarded_request<P: Pal>(
        &mut self,
        layout: LayoutRequest,
    ) -> Option<AllocatedBlock> {
        self.reborrow()
            .malloc_generic_request_inner::<P, true>(layout, None)
    }

    /// C `malloc_generic` for an ordinary size class when maintenance is not due and the
    /// queue's first page has a free block: count the call (first, as C does), quick-collect the
    /// first page, and pop a block. Every other case returns without allocating, so the caller
    /// continues with exactly C's remaining steps. `size` is the raw padded-size word.
    // Unoptimized builds give every inlined temporary its own stack slot, so inlining this would
    // keep its frame live under the generic body; loom's 32 KiB model stacks, which run this crate
    // as the test global allocator, overflow on a fresh-page allocation.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline(never))]
    fn malloc_generic_fast<P: Pal>(
        &mut self,
        size: usize,
        zeroed: Zeroed,
        huge_alignment: Option<HugeAlignment>,
    ) -> GenericFast {
        // Bound the requested size, so a padded size that wrapped still reaches C's overflow error.
        let req_size = size.wrapping_sub(PADDING_SIZE);
        if zeroed != Zeroed::No
            || huge_alignment.is_some()
            || req_size.wrapping_sub(1) >= LARGE_MAX_OBJ_SIZE - PADDING_SIZE
        {
            return GenericFast::NotCounted;
        }
        let count = self.generic_count() + 1;
        if CompatPolicy::generic_maintenance_interval().reached_by(count) {
            return GenericFast::NotCounted;
        }
        self.set_generic_count(count);
        let local_theap = self.local();
        // SAFETY: an ordinary size (checked above to be at most `LARGE_MAX_OBJ_SIZE`) is a
        // padded size whose bin is one of this heap's normal queues.
        let (padded, queue) = unsafe {
            let padded = PaddedSize::new_unchecked(size);
            let queue = LocalNormalQueue::new_unchecked(
                local_theap,
                NormalPageQueue::new_unchecked(local_theap.page_queue(bin_from_padded(padded))),
            );
            (padded, queue)
        };
        // SAFETY: the proof is consumed by `alloc_from_page` below, within this
        // borrow of the token.
        let Some(available) = (unsafe { self.find_free_page_at_front::<P>(queue) }) else {
            return GenericFast::Counted;
        };
        let page = available.page();
        {
            let held = available.held();
            alloc_debug_assert!(held.block_size().get() >= size);
            alloc_debug_assert!(ptr_is_aligned(held.slice_start(), PAGE_ALIGN));
            // SAFETY: a live page's block area is registered in the page map.
            alloc_debug_assert!(
                unsafe { page_map::lookup::<P, _>(held.start().as_ptr()) } == Some(page)
            );
        }
        // SAFETY: `available` is a page of this heap with a free block of at least
        // `padded` bytes.
        let block = unsafe { local_theap.alloc_from_page::<P>(available, padded, Zeroed::No) };
        // SAFETY: the page was just allocated from, so it is still an active page
        // of this heap.
        let active = unsafe { ActivePage::new_unchecked(page) };
        if active.held().block_size().get() > SMALL_MAX_OBJ_SIZE && active.held().is_full() {
            active.move_to_full_cold::<P>();
        }
        GenericFast::Hit(block)
    }

    /// The generic path when the fast path did not allocate; `COUNTED` when it already counted the
    /// call and found maintenance not due. Out of line so the entries keep small frames.
    #[inline(never)]
    fn malloc_generic_outlined<P: Pal, const COUNTED: bool, const EXACT_HUGE: bool>(
        mut self,
        layout: LayoutRequest,
        huge_alignment: Option<HugeAlignment>,
    ) -> Option<AllocatedBlock> {
        let size = layout.padded().get();
        let zeroed = layout.zeroed();
        let local_theap = self.local();

        // A fast-path miss already counted this call and found maintenance not due.
        if !COUNTED {
            let generic_count = self.generic_count() + 1;
            self.set_generic_count(generic_count);
            if CompatPolicy::generic_maintenance_interval().reached_by(generic_count) {
                let collect_count = self.generic_collect_count() + generic_count;
                self.set_generic_collect_count(collect_count);
                self.set_generic_count(0);
                self.collect_retired_pages::<P>(false);
                self.abandon_kept_full_pages::<P>();

                let generic_collect = options::generic_collect_limit::<P>();
                if generic_collect.reached_by(collect_count) {
                    self.set_generic_collect_count(0);
                    self.collect::<P>(false);
                }
            }
        }

        // The first search, a forced collection only on failure, and a single retry.
        let mut available =
            self.find_page_for_size::<P, EXACT_HUGE>(layout.padded(), huge_alignment);
        if available.is_none() {
            self.collect::<P>(true);
            available = self.find_page_for_size::<P, EXACT_HUGE>(layout.padded(), huge_alignment);
        }

        let Some(available) = available else {
            let req_size = size.wrapping_sub(PADDING_SIZE);
            error_message::<P>(
                DiagnosticError::OutOfMemory,
                format_args!("unable to allocate memory ({req_size} bytes)\n"),
            );
            return None;
        };

        // SAFETY: `available` was selected from this exclusively locally mutated heap and keeps its
        // live page/free-list/backing relation through allocation. The layout supplies the required
        // padded-size fit. Block allocation and zeroing consume `available`, after which the page
        // remains live for the original large-page fullness test and possible queue transition.
        let page = available.page();
        {
            let held = available.held();
            alloc_debug_assert!(held.block_size().get() >= size);
            alloc_debug_assert!(ptr_is_aligned(held.slice_start(), PAGE_ALIGN));
            // SAFETY: a live page's block area is registered in the page map.
            alloc_debug_assert!(
                unsafe { page_map::lookup::<P, _>(held.start().as_ptr()) } == Some(page)
            );
        }
        // SAFETY: see the comment above.
        let block = unsafe { local_theap.alloc_from_page::<P>(available, layout.padded(), zeroed) };
        // SAFETY: as in the fast path: just allocated from, so still an active
        // page of this heap.
        let active = unsafe { ActivePage::new_unchecked(page) };
        if active.held().block_size().get() > SMALL_MAX_OBJ_SIZE && active.held().is_full() {
            active.move_to_full_queue::<P>();
        }
        Some(block)
    }
}

/// The body of [`malloc_generic`], inlined into each of its entry points so
/// none of them adds a call layer.
///
/// # Safety
/// Same contract as [`malloc_generic`].
#[inline(always)]
pub unsafe fn malloc_generic_entry<P: Pal>(
    theap: Option<ThreadHeapPtr>,
    size: usize,
    zero: bool,
) -> Option<AllocatedBlock> {
    let zeroed = Zeroed::from_bool(zero);
    // SAFETY: an initialized heap is live and current-thread owned; the empty and wrong-thread
    // sentinels fail the check and take the full path below, which initializes the thread.
    if let Some(theap) = theap
        && unsafe { theap.as_ref().is_initialized() }
    {
        let scope = ThreadScope::new();
        // SAFETY: an initialized heap passed here is the current thread's, and the contract
        // excludes any other token or page proof of it.
        let mut token = unsafe { HeapToken::new(ThreadHeapLocal::new_unchecked(&scope, theap)) };
        match token.malloc_generic_fast::<P>(size, zeroed, None) {
            GenericFast::Hit(block) => return Some(block),
            // SAFETY: the fast path accepted this size as an ordinary padded size.
            GenericFast::Counted => {
                return token.malloc_generic_outlined::<P, true, false>(
                    // SAFETY: `malloc_generic_fast` returns `Counted` only for
                    // an ordinary padded size with `Zeroed::No`.
                    unsafe {
                        LayoutRequest::from_padded_unchecked(
                            PaddedSize::new_unchecked(size),
                            Zeroed::No,
                        )
                    },
                    None,
                );
            }
            GenericFast::NotCounted => {}
        }
    }
    // SAFETY: forwards this function's contract unchanged.
    unsafe { malloc_generic_slow::<P>(theap, size, zeroed) }
}

/// `malloc_generic` when the fast path did not apply; out of line so the entry keeps no
/// frame.
///
/// # Safety
/// Same contract as `malloc_generic`.
#[inline(never)]
unsafe fn malloc_generic_slow<P: Pal>(
    theap: Option<ThreadHeapPtr>,
    size: usize,
    zeroed: Zeroed,
) -> Option<AllocatedBlock> {
    // SAFETY: the raw-boundary contract supplies the allocator's padded-size word. Zero is
    // normalized exactly as before; every nonzero word is representable by `PaddedSize`, including
    // a result wrapped by caller arithmetic.
    let layout = unsafe {
        let padded = if size == 0 {
            RequestedSize::new(RequestedSize::MIN_ZERO_SIZE).padded_unchecked()
        } else {
            PaddedSize::new_unchecked(size)
        };
        LayoutRequest::from_padded_unchecked(padded, zeroed)
    };

    let scope = ThreadScope::new();
    // SAFETY: the contract permits the supported raw heap states and current-thread
    // initialization; resolution returns the current thread's initialized heap, of which the
    // caller holds no token or page proof.
    let token = unsafe {
        let theap = resolve_theap_or_default::<P>(theap)?;
        HeapToken::new(ThreadHeapLocal::new_unchecked(&scope, theap))
    };
    token.malloc_generic_outlined::<P, false, false>(layout, None)
}

#[inline(always)]
/// Resolve an optional or lazy thread-heap pointer to an initialized thread heap for the current
/// allocation path.
///
/// # Safety
/// `theap` must be `None`, one of the allocator's static empty/wrong-thread sentinels, or a live,
/// aligned allocator thread-heap pointer whose `heap` pointer field is initialized and readable.
/// Any `Some` input metadata must remain live and readable through its probe. The allocator
/// process/TLS lifecycle must permit current-thread initialization and default-heap lookup, with
/// no concurrent teardown or mutation of this thread's default TLS slot. Primitive/TLS dynamic
/// dispatch may already be initialized, or the lifecycle must permit `thread_init` to establish
/// it before subsequent reads. Any initialization callbacks and opaque arguments reached
/// synchronously must remain valid, must not incompatibly reenter thread initialization, and must
/// not unwind.
pub(crate) unsafe fn resolve_theap_or_default<P: Pal>(
    theap: Option<ThreadHeapPtr>,
) -> Option<ThreadHeapPtr> {
    // SAFETY: the input contract limits `theap` to `None`, static allocator sentinels, or live
    // readable allocator metadata, so the initialization probe may read its heap pointer field.
    if let Some(theap) = theap
        && unsafe { theap.as_ref().is_initialized() }
    {
        return Some(theap);
    }
    thread_init::<P>();
    // SAFETY: initialization completed for this thread and its default TLS slot remains stable
    // against concurrent teardown or mutation during this lookup.
    let theap = unsafe { default_theap::<P>() };
    // SAFETY: the default lookup returns a static sentinel or live allocator thread heap, so
    // its heap pointer field is readable for this post-initialization check.
    if !unsafe { theap.as_ref().is_initialized() } {
        return None;
    }
    // SAFETY: preserve the original assertion-conditional second default-slot read after
    // successful initialization; the current thread's TLS slot remains stable for both reads.
    alloc_debug_assert!(unsafe { default_theap::<P>() } == theap);
    Some(theap)
}

/// Outcome of the generic fast path.
enum GenericFast {
    /// Allocated from the size class's first page.
    Hit(AllocatedBlock),
    /// Counted toward maintenance (not due) but the first page had no free block.
    Counted,
    /// Not eligible or maintenance due; nothing was written.
    NotCounted,
}
