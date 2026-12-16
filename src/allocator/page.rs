//! Page management

use core::ptr;

use crate::allocator::arena::{ARENA_SLICE_ALIGN, PurgeMode, VisitScope};
use crate::allocator::block::PageKeys;
use crate::allocator::config::KIB;
use crate::allocator::config::{BIN_FULL, ENCODE_FREELIST, PADDING_ENABLED, STATS_ENABLED};
use crate::allocator::heap::HeapPtr;
use crate::allocator::options::error_message;
use crate::allocator::os::os_round_up_alloc_size;
use crate::allocator::page_map::lookup_page;
use crate::allocator::scalar::{Bin, DiagnosticError};
use crate::allocator::thread_heap::{ThreadHeapLocal, ThreadHeapPtr};
use crate::allocator::tracking::track_mem_noaccess;
use crate::internal::{SECURE_MODE, alloc_debug_assert};

pub(crate) use crate::allocator::config::PADDING_SIZE;

pub(crate) mod batch;
pub(crate) mod bins;
mod extend;
mod lifecycle;
pub(crate) mod model;
pub(crate) mod queues;
pub(crate) mod states;

pub(crate) use batch::{BatchValidationError, RemoteFreeBatch, detach_local_free_batch};
pub(crate) use model::{
    AtomicPageThreadId, FreePathKind, Page, PageBlockLayout, PageBlockRange, PageKeysSlot,
    PageOwnerId, PagePtr, ThreadId,
};
#[cfg(test)]
pub(crate) use model::{PageFlags, PageStart, PageThreadId};
pub(crate) use queues::{
    FullPageQueue, FullQueue, HugePageQueue, NormalPageQueue, NormalQueue, PageQueue,
    PageQueueKind, PageQueuePtr, QueuedPage,
};
pub(crate) use states::{
    AbandonedDisposition, AbandonedPageType as AbandonedPage, Active, ActivePage, AllFreePage,
    AvailablePage, DestroyedPage, ForeignPage, FreeRouteSnapshot, Full, FullPage, LocalPage,
    OwnedAbandonedPage, PageAbandonOutcome, PageForAbandon, PageFreeListOwner, PageHandle,
    RemoteFreeTransition, Uninit,
};
#[cfg(test)]
mod tests;
#[cfg(any(rimalloc_os_process, feature = "bench-diagnostics"))]
pub(crate) use bins::bin_block_size;
pub(crate) use bins::{
    bin_from_block_size, bin_from_padded, bin_from_usable, direct_bin_from_padded,
    rounded_alloc_size_typed,
};

pub const DEFAULT_OS_PAGE_SIZE: usize = 4096;
pub(crate) use crate::allocator::config::{
    LARGE_MAX_OBJ_SIZE, LARGE_PAGE_SIZE, MEDIUM_PAGE_SIZE, SMALL_PAGE_SIZE,
};
pub const MAX_SLICE_SHIFT: usize = 6;
pub const MIN_SLICES: usize = 2;
pub const PAGE_OSPAGE_BLOCK_ALIGN2: usize = 4 * KIB;
pub const SMALL_MAX_OBJ_SIZE: usize = (SMALL_PAGE_SIZE - PAGE_OSPAGE_BLOCK_ALIGN2) / 6;
pub const MEDIUM_MAX_OBJ_SIZE: usize = (MEDIUM_PAGE_SIZE - PAGE_OSPAGE_BLOCK_ALIGN2) / 6;
pub const MAX_ALLOC_SIZE: usize = isize::MAX as usize;

const PAGE_ALIGN: usize = ARENA_SLICE_ALIGN;

impl FullPage {
    /// Move a full page back to its owning heap's normal block-size queue.
    ///
    /// # Safety
    /// `self` must identify a live initialized current-thread page linked in its owning heap's
    /// full queue and marked full. The heap must disallow page abandonment and its association,
    /// full queue, target block-size queue, page geometry, and direct-page cache must remain live
    /// and stable. The caller must exclusively own local queue links, counts, cache entries, and
    /// the full-flag transition, excluding relink, non-protocol metadata mutation, and page/heap
    /// teardown. Protocol atomic remote-free publication remains permitted.
    #[cold]
    #[inline(never)]
    pub(crate) unsafe fn move_from_full_queue(self) -> ActivePage {
        // SAFETY: the caller-proven full-page epoch keeps the page, owner, source/target queues,
        // and direct cache live under exclusive local mutation. The temporary flag clear is
        // restored before constructing the linked-full witness; consuming it moves the page and
        // clears the flag once.
        unsafe {
            let page = self.page();
            alloc_debug_assert!(page.is_in_full());
            // C asserts the theap cannot abandon; here a full page may also have been kept while
            // the process had one thread (`PROCESS_MULTI_THREADED`).
            let theap_ptr = page.theap();
            let pqfull = theap_ptr.page_queue(Bin::new_unchecked(BIN_FULL as u16));
            let target_bin = if page.is_huge() {
                Bin::new_unchecked(crate::allocator::config::BIN_HUGE as u16)
            } else {
                bin_from_block_size(page.block_size())
            };
            let pq = theap_ptr.page_queue(target_bin);
            let from = FullPageQueue::new_unchecked(pqfull);
            let queued = QueuedPage::<FullQueue>::new_unchecked(self, from);
            let to = NormalPageQueue::new_unchecked(pq);
            queued.unfull(to)
        }
    }
}

/// Set once a thread other than the main thread initializes its allocator state (Rust-only;
/// `UPSTREAM_DIFF.md`). Until then no other thread can reclaim an abandoned page, so full pages
/// stay in their owner's full queue, where the owner's next free returns them without atomics.
pub(crate) static PROCESS_MULTI_THREADED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

impl ThreadHeapLocal {
    /// Abandon the full pages a theap kept while the process had one thread, as C would have when they
    /// filled, once another thread exists to reclaim them.
    ///
    /// # Safety
    /// `self` must be the live current-thread theap, with exclusive access to its queues.
    pub(crate) unsafe fn abandon_kept_full_pages(self) {
        // SAFETY: the caller owns the live theap and its queues; each iteration abandons (or frees)
        // the first full-queue page, removing it from the queue.
        unsafe {
            if !self.ptr().allow_page_abandon()
                || !PROCESS_MULTI_THREADED.load(core::sync::atomic::Ordering::Relaxed)
            {
                return;
            }
            let full_queue = self.ptr().page_queue(Bin::new_unchecked(BIN_FULL as u16));
            while let Some(first) = full_queue.first() {
                let full = FullPage::new_unchecked(first);
                let _ = full.into_abandon_candidate().abandon(full_queue, true);
            }
        }
    }
}

impl PagePtr {
    /// Move an unavailable active page to the full queue or abandon it according to heap policy.
    ///
    /// # Safety
    /// `self` must identify a live initialized active current-thread page linked in `pq`, its
    /// owning source queue (the matching normal block-size queue or huge-page queue). The page
    /// must have no immediately available blocks. The heap, source/full queues, page geometry,
    /// free-list metadata, direct cache, statistics, and arena backing must remain live and
    /// stable. The caller must exclusively own local queue/page/heap mutation, excluding relink,
    /// non-protocol mutation, and teardown; protocol atomic remote-free publication remains
    /// permitted. If abandonment is enabled, stored arena callbacks and arguments reached
    /// synchronously must remain valid, must not incompatibly reenter these page/heap queues, and
    /// must not unwind.
    #[inline]
    unsafe fn move_to_full_queue(self, pq: PageQueuePtr) {
        // SAFETY: the caller keeps this live active page and exact source queue stable. Preserve
        // the source-queue, immediate-availability, then first full-state assertion reads exactly.
        unsafe {
            alloc_debug_assert!(pq == self.queue());
            alloc_debug_assert!(!self.has_immediate_free());
            alloc_debug_assert!(!self.is_in_full());
        }

        // SAFETY: the caller-proven current-thread ownership keeps the page association live and
        // stable for this owner snapshot after the assertion-only reads.
        let theap_ptr = unsafe { self.theap() };
        // SAFETY: the captured owner remains live and its local abandonment policy is stable under
        // the caller's exclusive heap mutation epoch.
        let allow_page_abandon = unsafe { theap_ptr.allow_page_abandon() }
            && PROCESS_MULTI_THREADED.load(core::sync::atomic::Ordering::Relaxed);
        if allow_page_abandon {
            // SAFETY: the active page remains linked in the exact source queue with stable owner,
            // geometry, backing, and remote-free state. Consume Active through the complete abandon
            // or terminal-release transition, then do not access the page again in this branch.
            unsafe {
                let active = ActivePage::new_unchecked(self);
                let _ = active.into_abandon_candidate().abandon(pq, true);
            }
        } else if !unsafe {
            // SAFETY: only the non-abandon path performs this original second full-state read; the
            // live current-thread page remains stable under exclusive local queue mutation.
            self.is_in_full()
        } {
            // SAFETY: the non-full active page remains linked in its exact compatible normal or
            // huge source queue. Derive the owner's full queue, consume the linked Active
            // capability through move/full-flag publication, then collect only through the
            // returned Full capability.
            unsafe {
                let full_queue = theap_ptr.page_queue(Bin::new_unchecked(BIN_FULL as u16));
                let active = ActivePage::new_unchecked(self);
                let normal_queue = NormalPageQueue::new_unchecked(pq);
                let queued = QueuedPage::<NormalQueue>::new_unchecked(active, normal_queue);
                let full = queued.into_full(FullPageQueue::new_unchecked(full_queue));
                full.page().collect_free_lists(false);
            }
        }
    }
}

impl AllFreePage<Active> {
    /// Detach an all-free active page from its owning source queue and release it terminally.
    ///
    /// # Safety
    /// `self` must represent a live initialized registered current-thread page with zero used
    /// blocks, linked in `queue`, with a stable owner association, geometry, MemId, page-map/arena
    /// registration, backing, keys, free lists, and thread-free claim. `queue` must be the owning
    /// compatible normal or huge source queue. The caller must exclusively own local queue links,
    /// counts, direct cache, page metadata, heap statistics, and release, excluding competing
    /// claim, relink, non-protocol mutation, and page/heap/TLD/subprocess/arena teardown; protocol
    /// atomic remote-free publication remains permitted. Stored release, purge, or commit
    /// callbacks and their arguments reached synchronously must remain valid and must not unwind.
    /// The page capability is consumed and the returned identity must not be used to access
    /// released metadata.
    pub(crate) unsafe fn free_from_normal(self, queue: NormalPageQueue) -> DestroyedPage {
        // SAFETY: the caller-proven all-free page remains linked in this exact live source queue
        // under exclusive local mutation. Clear auxiliary classification, detach once, then consume
        // the sole all-free capability through terminal arena release without later page access.
        unsafe {
            let page_ptr = self.page();
            alloc_debug_assert!(queue.ptr().contains(page_ptr));
            alloc_debug_assert!(page_ptr.all_free());

            page_ptr.set_has_interior_pointers(false);
            queue.ptr().remove(page_ptr);

            self.free_detached()
        }
    }

    /// Retire a sole all-free normal page, or release it immediately when it cannot be retained.
    ///
    /// # Safety
    /// `self` must represent a live initialized all-free active page linked in its current heap's
    /// live queue, with stable page geometry, backing, keys, countdown, queue links, and owner
    /// association. Its owner must be the live current-thread heap with exclusive local mutation
    /// of the queue, page metadata, retirement bounds, and statistics; the bounds must remain
    /// within the page-queue bin domain. Protocol atomic remote-free publication is permitted, but
    /// queue relink, competing ownership, non-protocol metadata mutation, and
    /// page/heap/TLD/arena teardown must not race this call. Any release or collection callback
    /// reached by the immediate-free path and its opaque argument must remain valid for
    /// synchronous invocation, must not incompatibly reenter and mutate this page, queue, or heap,
    /// and must not unwind. On return the page is either the sole page retained with an
    /// initialized countdown, or it has been detached and terminally released.
    #[cold]
    #[inline(never)]
    pub(crate) unsafe fn retire(self) {
        let page_ptr = self.page();
        // SAFETY: the caller keeps this all-free page, its current queue, and adjacent queue
        // metadata live and stable under exclusive local ownership. This preflight validates the
        // page, clears the interior-pointer flag, and snapshots whether it is the sole non-special
        // queue member.
        let (queue, is_sole) = unsafe {
            alloc_debug_assert!(page_ptr.all_free());

            if page_ptr.retire_expire().is_some() {
                return;
            }
            page_ptr.set_has_interior_pointers(false);

            let queue = page_ptr.queue();
            let is_sole = !queue.is_special()
                && queue.first() == Some(page_ptr)
                && queue.last() == Some(page_ptr);
            (queue, is_sole)
        };

        if is_sole {
            let retired = self.into_retired();
            let retired_page = retired.page();
            // SAFETY: the consumed all-free witness established this live sole-page retirement
            // state; all subsequent metadata reads and writes use the replacement RetiredPage
            // capability.
            unsafe {
                let theap_ptr = retired_page.theap();
                if STATS_ENABLED {
                    (*theap_ptr.stats()).pages_retire.increase(1);
                }
                let block_size = retired_page.block_size();
                retired_page.set_retire_expire(Some(
                    crate::allocator::policy::CompatPolicy::retire_expire(block_size),
                ));
                let index = theap_ptr.queue_index(queue);
                alloc_debug_assert!(index < BIN_FULL);
                let (min, max) = theap_ptr.retired_bounds();
                theap_ptr.set_retired_bounds(min.min(index), max.max(index));
                alloc_debug_assert!(retired_page.all_free());
            }
            return;
        }

        // SAFETY: preflight kept the live queue and all-free page stable; this branch consumes the
        // original witness through queue removal and terminal release, with no later page access.
        unsafe {
            let queue = NormalPageQueue::new_unchecked(queue);
            let _ = self.free_from_normal(queue);
        }
    }
}

impl AllFreePage<Full> {
    /// Detach an all-free full page from its owning full queue and release it terminally.
    ///
    /// # Safety
    /// `self` must represent a live initialized registered current-thread page with zero used
    /// blocks, linked in `queue` and marked full, with a stable owner association, geometry,
    /// MemId, page-map/arena registration, backing, keys, free lists, and thread-free claim.
    /// `queue` must be its owning heap's live full queue. The caller must exclusively own local
    /// queue links, counts, direct cache, full flag, page metadata, heap statistics, and release,
    /// excluding competing claim, relink, non-protocol mutation, and
    /// page/heap/TLD/subprocess/arena teardown; protocol atomic remote-free publication remains
    /// permitted. Stored release, purge, or commit callbacks and their arguments reached
    /// synchronously must remain valid and must not unwind. The page capability is consumed and
    /// the returned identity must not be used to access released metadata.
    #[cold]
    #[inline(never)]
    pub(crate) unsafe fn free_from_full(self, queue: FullPageQueue) -> DestroyedPage {
        // SAFETY: the caller-proven all-free full page remains linked in this exact live full
        // queue under exclusive local mutation. Clear auxiliary classification, detach the original
        // witness once, then consume it through terminal arena release without constructing an
        // alias or later accessing the page.
        unsafe {
            let page_ptr = self.page();
            alloc_debug_assert!(queue.ptr() == page_ptr.queue());
            alloc_debug_assert!(page_ptr.all_free());

            page_ptr.set_has_interior_pointers(false);
            queue.ptr().remove(page_ptr);

            // SAFETY: the raw full-queue removal above cleared both queue links and the full flag
            // while retaining current-thread ownership and the original all-free capability.
            self.into_active_after_detach().free_detached()
        }
    }
}

impl<S> AllFreePage<S> {
    /// Consume a queue-detached all-free page through terminal arena release.
    ///
    /// # Safety
    /// `self` must represent a live initialized registered page with zero used blocks, no queue
    /// links, and the thread-free ownership claim held for this release. Its current `theap` must
    /// identify the live current-thread owner and statistics account, with a nonnull initialized
    /// TLD whose subprocess association remains stable. Page geometry, MemId, page-map
    /// registration, heap arena bit, arena metadata, and backing must remain valid until release
    /// completes. The caller must exclusively own local page/heap mutation and exclude queue
    /// relinking, competing claims, non-protocol metadata mutation, and heap/TLD/subprocess/arena
    /// teardown; protocol atomic remote-free publication remains permitted. Stored release, purge,
    /// or commit callbacks and their arguments reached synchronously must remain valid and must
    /// not unwind. The returned witness is terminal identity only; the released page must not be
    /// accessed again.
    unsafe fn free_detached(self) -> DestroyedPage {
        let page_ptr = self.page();
        // SAFETY: the caller keeps the detached all-free page and its current-thread owner/TLD
        // live and stable. Snapshot both owner capabilities before the terminal page transition
        // begins.
        let (owner, tld) = unsafe {
            let theap = page_ptr.theap();
            let owner = ThreadHeapLocal::new_unchecked(theap);
            let tld = theap.tld_local();
            (owner, tld)
        };
        // SAFETY: the captured owner and caller-proven page state cover this coherent terminal
        // epoch: clear the page association, then consume the all-free page exactly once through
        // arena release.
        let destroyed = unsafe {
            page_ptr.set_theap(None);
            self.release_to_arena(Some(owner))
        };
        // SAFETY: the captured live current-thread TLD and stable subprocess association outlive
        // the released page; collection is synchronous and does not access the terminal page
        // identity.
        unsafe { tld.collect_arenas(PurgeMode::Scheduled, VisitScope::Partial) };
        destroyed
    }
}

// Reached only from the assembly fast path of the interposed `free`.
#[cfg(rimalloc_c_malloc_fast)]
pub(crate) unsafe fn retire_page(page: *mut crate::allocator::page::Page) {
    unsafe {
        let active = ActivePage::new_unchecked(PagePtr::new_unchecked(page));
        let Ok(all_free) = active.try_mark_all_free() else {
            alloc_debug_assert!(false);
            return;
        };
        all_free.retire();
    }
}

impl ThreadHeapLocal {
    /// # Safety
    /// `self` must remain the live current-thread heap with exclusive mutation of its local queues,
    /// retirement countdowns, and bounded retirement min/max fields. Each nonempty retired-bin head
    /// and its page metadata, owner association, keys, geometry, and backing must remain live and
    /// stable until that bin is processed. Protocol atomic remote-free publication is permitted, but
    /// queue relinking, non-protocol page mutation, and heap/page/TLD/arena teardown must not race the
    /// scan. Release and purge callbacks reached by terminal page freeing must remain valid for
    /// synchronous invocation, must not incompatibly reenter and mutate this heap or queues, and must
    /// not unwind. An expired page consumed by terminal release must not be accessed afterward.
    pub(crate) unsafe fn collect_retired_pages(self, force: bool) {
        let theap_ptr = self.ptr();
        // SAFETY: the caller keeps the live current-thread heap stable and exclusively owns its
        // initialized retirement bounds while they are snapshotted for this scan.
        let (retired_min, retired_max) = unsafe { theap_ptr.retired_bounds() };
        alloc_debug_assert!(retired_min <= BIN_FULL);
        alloc_debug_assert!(retired_max < BIN_FULL);

        let mut min = BIN_FULL;
        let mut max = 0usize;
        for bin in retired_min..=retired_max {
            let remains_retired = {
                // SAFETY: the bounded bin belongs to the caller-owned live heap, whose initialized queue
                // array remains stable while its exact queue is projected.
                let queue_ptr = unsafe { theap_ptr.page_queue(Bin::new_unchecked(bin as u16)) };
                // SAFETY: exclusive queue ownership keeps the initialized head link stable for this read.
                let Some(page_ptr) = (unsafe { queue_ptr.first() }) else {
                    continue;
                };
                // SAFETY: the selected live queue-front page and its initialized countdown remain stable
                // under the caller's exclusive retired-page epoch.
                if unsafe { page_ptr.retire_expire() }.is_none() {
                    false
                } else {
                    // SAFETY: the live current-thread normal-queue front has the required nonzero
                    // retirement countdown, and the caller excludes relink, conflicting mutation, and
                    // teardown.
                    let retired = unsafe {
                        crate::allocator::page::states::RetiredPage::new_unchecked(page_ptr)
                    };
                    // SAFETY: the caller keeps the retired page metadata live and stable while its
                    // used-count predicate is snapshotted before any countdown or state transition.
                    let all_free = unsafe { page_ptr.all_free() };
                    if all_free {
                        // SAFETY: the countdown was observed nonzero above and remains exclusively
                        // mutable; preserve the original decrement-before-force-decision order.
                        let expire = unsafe { page_ptr.decrement_retire_expire() };
                        if expire.is_none() || force {
                            // SAFETY: the caller owns this coherent reset-and-terminal-transition epoch.
                            // A forced nonzero countdown is cleared before consuming RetiredPage into
                            // Active; the all-free refinement then consumes the sole active capability
                            // into terminal queue removal and release, with no subsequent access through
                            // `page_ptr` or `retired`.
                            unsafe {
                                if expire.is_some() {
                                    page_ptr.reset_retire_expire();
                                }
                                let active = retired.into_active_after_countdown_cleared();
                                if let Ok(all_free) = active.try_mark_all_free() {
                                    let queue = NormalPageQueue::new_unchecked(queue_ptr);
                                    let _ = all_free.free_from_normal(queue);
                                } else {
                                    alloc_debug_assert!(false);
                                }
                            }
                            false
                        } else {
                            true
                        }
                    } else {
                        // SAFETY: the caller exclusively owns the non-all-free retired page. Clear its
                        // countdown, then consume the retired witness into the matching active state
                        // without accessing the old capability afterward.
                        unsafe {
                            page_ptr.reset_retire_expire();
                            let _ = retired.into_active_after_countdown_cleared();
                        }
                        false
                    }
                }
            };

            if remains_retired {
                min = min.min(bin);
                max = max.max(bin);
            }
        }

        // SAFETY: the caller exclusively owns these live heap fields. All page epochs are complete, so
        // publishing the recomputed bounded range cannot access any page released during the scan.
        unsafe {
            theap_ptr.set_retired_bounds(min, max);
        }
    }
}

/// Detach and abandon a current-thread page, or terminally release it when collection makes every
/// block free.
///
/// # Safety
/// `page_wrapper` must identify a live initialized current-thread page linked in `queue`, whose
/// variant matches its active/full state. The caller must exclusively own local queue links, page
/// lists and metadata, owner association, heap statistics, and the abandon transition. Page
/// geometry, backing, keys, MemId, page-map/arena publication, the owning heap, and its nonnull TLD
/// must remain live and stable. Protocol atomic remote-free publication is permitted, but competing
/// claim, queue relink, non-protocol mutation, and page/heap/TLD/subprocess/arena teardown must not
/// race this call. Stored release, purge, or commit callbacks and their arguments must remain valid
/// for synchronous invocation, must not incompatibly reenter and mutate this page, queue, or heap,
/// and must not unwind. The input capability is consumed; the result reports whether arena abandon
/// publication retained the page or terminal release destroyed it.
impl PageForAbandon {
    pub(crate) unsafe fn abandon(
        self,
        queue: PageQueuePtr,
        retain_theap_hint: bool,
    ) -> PageAbandonOutcome {
        let page_ptr = match &self {
            Self::Active(page) => page.page(),
            Self::Full(page) => page.page(),
        };
        // SAFETY: the caller keeps this live locally owned page and its free-list metadata stable
        // while protocol remote frees are collected and the terminal all-free decision is
        // snapshotted.
        let all_free = unsafe {
            page_ptr.collect_free_lists(false);
            page_ptr.all_free()
        };
        if all_free {
            // SAFETY: the caller-proven queue/page epoch remains exclusive. Each arm consumes the
            // all-free capability through queue removal and terminal release, with no later page
            // use.
            unsafe {
                let _ = match self {
                    Self::Full(page) => {
                        let Ok(all_free) = page.try_mark_all_free() else {
                            alloc_debug_assert!(false);
                            return PageAbandonOutcome::Abandoned;
                        };
                        let queue = FullPageQueue::new_unchecked(queue);
                        all_free.free_from_full(queue)
                    }
                    Self::Active(page) => {
                        let Ok(all_free) = page.try_mark_all_free() else {
                            alloc_debug_assert!(false);
                            return PageAbandonOutcome::Abandoned;
                        };
                        if let Some(queue) = NormalPageQueue::new_non_full(queue) {
                            all_free.free_from_normal(queue)
                        } else {
                            queue.remove(all_free.page());
                            all_free.free_detached()
                        }
                    }
                };
                PageAbandonOutcome::Destroyed
            }
        } else {
            // SAFETY: the input capability and live queue still describe the same
            // exclusively owned page. `queue.remove` unlinks it and
            // clears the in-full flag before converting `PageForAbandon` to Active.
            let detached = unsafe {
                alloc_debug_assert!(queue.contains(page_ptr));
                queue.remove(page_ptr);
                match self {
                    Self::Full(page) => page.into_active_after_detach(),
                    Self::Active(page) => page,
                }
            };
            let detached_page = detached.page();
            // SAFETY: the detached page retains its live current-thread association. Snapshot the
            // matching local heap and nonnull TLD before owner mutation and possible terminal
            // release.
            let (owner, tld) = unsafe {
                let theap_ptr = detached_page.theap();
                let owner = ThreadHeapLocal::new_unchecked(theap_ptr);
                let tld = theap_ptr.tld_local();
                (owner, tld)
            };
            // SAFETY: the page is detached and exclusively locally owned. Clearing its owner
            // publishes abandoned state while retaining the claimed thread-free bit. Restore the
            // same-thread reclaim hint only when `owner` itself remains alive
            // (`retain_theap_hint`); when `owner` is abandoning pages for thread exit, leave
            // `page->theap` null so no dangling `ThreadHeap` pointer survives `theaps_done`.
            let owned = unsafe {
                detached_page.set_theap(None);
                if retain_theap_hint {
                    detached_page.set_theap_raw(owner.ptr().as_ptr());
                }
                detached.into_owned_abandoned_after_owner_clear()
            };
            // SAFETY: the typed owned-abandoned page and matching current-thread heap cover
            // synchronous arena publication/unown; the outcome consumes the page capability.
            let outcome = unsafe { owned.abandon_to_arena(owner) };
            // SAFETY: the captured TLD and subprocess association remain live independently of a
            // possibly destroyed page; collection does not access the consumed page capability.
            unsafe { tld.collect_arenas(PurgeMode::Scheduled, VisitScope::Partial) };
            outcome
        }
    }
}

impl ThreadHeapLocal {
    /// Allocate, reclaim if needed, and publish one page into its target queue.
    ///
    /// # Safety
    /// `self` must identify the live current-thread heap that owns `queue`, which must remain a live
    /// initialized normal or huge queue for `block_size`. The heap, TLD, subprocess arena registry,
    /// page-map and arena backing, page metadata, OS configuration, and stored release, purge, and
    /// commit callbacks and their opaque arguments must remain stable throughout the synchronous
    /// allocation/reclaim/queue epoch. Callbacks must not unwind or incompatibly reenter allocator
    /// operations that mutate the participating heap, queue, page, arena, or backing. Teardown and
    /// non-protocol queue/page relinking must not race; atomic abandoned claims and remote-free
    /// publication remain permitted by their protocols.
    #[inline(never)]
    unsafe fn alloc_fresh_page_for_queue(
        self,
        queue: crate::allocator::page::PageQueuePtr,
        block_size: crate::allocator::scalar::BlockSize,
        page_alignment: Option<crate::allocator::scalar::Alignment>,
    ) -> Option<crate::allocator::page::ActivePage> {
        // SAFETY: the caller keeps the current-thread heap, exact target queue, arena/page-map
        // registry, backing, and synchronous allocation callbacks live and stable for this allocation
        // or abandoned-page claim. The typed request values pass through unchanged.
        let allocation = (unsafe { self.alloc_page_from_arenas(block_size, page_alignment) })?;
        let page = match allocation {
            crate::allocator::arena::ArenaPageAllocation::Claimed(page) => {
                // SAFETY: the claimed abandoned page, current-thread owner, arena registration,
                // geometry, and free-list metadata remain live and exclusively owned while reclaim
                // consumes the claim and publishes the matching Active capability.
                let page = unsafe { page.reclaim_for(self) };
                // SAFETY: the reclaimed Active page remains live with stable available-list metadata
                // for this read before any optional extension.
                let immediate_available = unsafe { page.page().has_immediate_free() };
                if !immediate_available {
                    // SAFETY: the same reclaimed page keeps its count and commit geometry stable while
                    // expandability is classified after the failed availability read.
                    let expandable = unsafe { page.page().is_expandable() };
                    if expandable {
                        // SAFETY: the live reclaimed page and current-thread heap remain exclusively
                        // locally mutable; commit callbacks and backing stay valid through extension.
                        let extended = unsafe { self.extend_page_free(page.page()) };
                        if !extended {
                            return None;
                        }
                    } else {
                        alloc_debug_assert!(false);
                        return None;
                    }
                }
                page
            }
            crate::allocator::arena::ArenaPageAllocation::Active(page) => {
                // SAFETY: the active page and owning heap remain live and exclusively locally
                // mutable; publishing directly into `queue` works uniformly for normal and huge queues.
                unsafe {
                    self.push_page_front(queue, page.page());
                }
                page
            }
        };
        // SAFETY: either publication path returned a live Active page owned by this heap. Preserve the
        // final block-size assertion before the expensive validity assertion, with metadata stable.
        unsafe {
            alloc_debug_assert!(page.page().block_size().get() >= block_size.get());
        }
        Some(page)
    }

    /// # Safety
    /// `self` must be the live current-thread owner selected for the registered detached fresh page
    /// carried exclusively by `page_uninit`. The page's initialized MemId, geometry, backing,
    /// thread-free owner bit, empty links/lists, zero counts, and page-map registration must remain live
    /// and stable through initialization or failure return. The owner's heap/TLD association, random
    /// state, statistics, and relevant tracking and OS commit configuration must remain live, with
    /// exclusive local mutation and no concurrent teardown or non-protocol page mutation. Tracking
    /// hooks and any commit or diagnostic callback and opaque argument reached synchronously must remain
    /// valid; callbacks must not incompatibly reenter the participating heap/page state and must not
    /// unwind. No other page-state witness may exist; failure returns the same `PageHandle<Uninit>`
    /// capability, while success consumes it exactly once into `ActivePage`.
    #[inline(never)]
    pub(crate) unsafe fn init_page(
        self,
        page_uninit: crate::allocator::page::PageHandle<crate::allocator::page::Uninit>,
    ) -> Result<
        crate::allocator::page::ActivePage,
        crate::allocator::page::PageHandle<crate::allocator::page::Uninit>,
    > {
        // SAFETY: the caller keeps the live current-thread owner's initialized heap association stable
        // for this read, before any page metadata is published.
        let page_heap = unsafe { self.ptr().heap() }
            .filter(|&heap| !heap.is_main())
            .map_or(ptr::null_mut(), HeapPtr::as_ptr);
        let page_ptr = page_uninit.ptr();
        // SAFETY: `page_uninit` is the sole capability for this live detached page. Publish the selected
        // heap field before its thread-heap owner, preserving the initialization order exactly.
        unsafe {
            page_ptr.set_heap(page_heap);
            page_ptr.set_theap(Some(self.ptr()));
        }

        // SAFETY: the registered fresh page's initialized start, reserved count, block size, and backing
        // remain stable for this checked area projection after owner publication.
        let Some(area) = (unsafe { page_ptr.area() }) else {
            alloc_debug_assert!(false);
            return Err(page_uninit);
        };
        // SAFETY: the projected live committed block area is placed into tracking no-access state before
        // any geometry validation or free-list initialization, preserving the original transition.
        unsafe {
            track_mem_noaccess(area.start().as_ptr(), area.byte_len());
        }
        #[cfg(debug_assertions)]
        // SAFETY: the caller keeps the fresh page's initialized geometry and reserved count stable.
        unsafe {
            alloc_debug_assert!(area.byte_len() / page_ptr.block_size().get() < (1usize << 16));
            alloc_debug_assert!(page_ptr.reserved().get() > 0);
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
            alloc_debug_assert!(!page_ptr.theap_raw().is_null());
            alloc_debug_assert!(page_ptr.theap_raw() == page_ptr.theap().as_ptr());
            alloc_debug_assert!(page_ptr.capacity().get() == 0);
            alloc_debug_assert!(page_ptr.free().is_empty());
            alloc_debug_assert!(page_ptr.used().get() == 0);
            alloc_debug_assert!(page_ptr.is_owned());
            alloc_debug_assert!(
                page_ptr.thread_free_cell().load_relaxed()
                    == crate::allocator::block::ThreadFreeWord::from_parts(
                        None,
                        crate::allocator::block::ThreadFreeOwner::Owned,
                    )
            );
            alloc_debug_assert!(page_ptr.queue_next().is_none());
            alloc_debug_assert!(page_ptr.queue_prev().is_none());
            alloc_debug_assert!(page_ptr.retire_expire().is_none());
            alloc_debug_assert!(!page_ptr.has_interior_pointers());
            if ENCODE_FREELIST || PADDING_ENABLED {
                let keys = page_ptr.keys();
                alloc_debug_assert!(keys.as_raw()[0] != 0);
                alloc_debug_assert!(keys.as_raw()[1] != 0);
            }
        }

        // SAFETY: the caller exclusively owns the current-thread page's capacity/free-list mutation;
        // backing and commit callback state remain valid. Failure leaves the same Uninit capability.
        if !unsafe { self.extend_page_free(page_ptr) } {
            return Err(page_uninit);
        }
        // Successful extension established the initialized available list; the typed transition
        // consumes the sole Uninit capability exactly once with its matching owner.
        let active = page_uninit.initialize(self);
        // SAFETY: the newly active page remains live and its available-list metadata is stable. Keeping
        // this check in the assertion operand preserves assertion-only evaluation after consumption.
        alloc_debug_assert!(unsafe { active.page().has_immediate_free() });
        Ok(active)
    }
}

impl OwnedAbandonedPage {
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
    pub(crate) unsafe fn reclaim_for(self, target: ThreadHeapLocal) -> ActivePage {
        let page_ptr = self.page();
        // SAFETY: the caller supplies the live exclusively claimed abandoned page, stable geometry
        // and free-list metadata, plus the live current-thread target with exclusive queue
        // mutation. This coherent epoch validates the claim/geometry, reassigns ownership,
        // collects protocol remote frees, derives the target queue, and consumes the claim into
        // its sole queue publication.
        let queued = unsafe {
            alloc_debug_assert!(crate::allocator::ptr::ptr_is_aligned(
                page_ptr.slice_start(),
                PAGE_ALIGN,
            ));
            alloc_debug_assert!(lookup_page(page_ptr.start().as_ptr()) == Some(page_ptr));
            alloc_debug_assert!(page_ptr.is_owned());
            alloc_debug_assert!(page_ptr.is_abandoned());

            page_ptr.set_theap(Some(target.ptr()));

            self.collect_free_lists(false);
            let pq = target.ptr().page_queue_of(page_ptr);
            target.push_page_back(
                NormalPageQueue::new_unchecked(pq),
                self.into_reclaimed(target),
            )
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
pub(crate) unsafe fn page_queue_is_valid(
    theap: crate::allocator::thread_heap::ThreadHeapLocal,
    pq: crate::allocator::page::PageQueuePtr,
) -> bool {
    let theap = theap.ptr().as_ptr();
    let mut count = 0usize;
    let mut prev = None;
    // SAFETY: the caller keeps this queue's initialized classification stable.
    let kind = unsafe { pq.kind() };
    for page_ptr in unsafe { pq.iter() } {
        alloc_debug_assert!(unsafe { page_ptr.queue_prev() } == prev);
        if unsafe { page_ptr.is_in_full() } {
            alloc_debug_assert!(kind == crate::allocator::page::PageQueueKind::Full);
        } else if unsafe { page_ptr.is_huge() } {
            alloc_debug_assert!(kind == crate::allocator::page::PageQueueKind::Huge);
        } else {
            alloc_debug_assert!(
                kind.block_size()
                    .is_some_and(|sz| unsafe { page_ptr.block_size() } == sz)
            );
        }
        alloc_debug_assert!(unsafe { page_ptr.theap_raw() } == theap);
        if unsafe { page_ptr.queue_next() }.is_none() {
            alloc_debug_assert!(unsafe { pq.last() }.is_some_and(|last| last == page_ptr));
        }
        count += 1;
        prev = Some(page_ptr);
    }
    // SAFETY: the caller keeps the queue count initialized and stable. Keeping this read in the
    // assertion operand preserves its assertion-only evaluation.
    alloc_debug_assert!(unsafe { pq.count() } == count);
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
        let bin = unsafe { page.bin() };
        // `PagePtr::bin` already selected the full, huge, or size-class bin; index the
        // queue table with it rather than recomputing the bin.
        // SAFETY: the bin is bounded by `PagePtr::bin`, and the caller keeps the complete
        // initialized queue table live through its exact address projection.
        let pq = unsafe { self.page_queue(bin) };
        // SAFETY: the caller keeps the page and selected queue classification metadata stable. Keeping
        // every repeated read in this assertion operand preserves its block-size, huge, then full
        // short-circuit order and assertion-only evaluation.
        alloc_debug_assert!(unsafe {
            pq.block_size().is_some_and(|sz| page.block_size() == sz)
                || (page.is_huge() && pq.is_huge())
                || (page.is_in_full() && pq.is_full())
        });
        pq
    }
}

impl ThreadHeapLocal {
    /// Single scan-and-allocate pass over `queue` for [`Self::find_free_page_in_queue`].
    ///
    /// # Safety
    /// Same contract as [`Self::find_free_page_in_queue`].
    #[inline(never)]
    unsafe fn find_free_page_in_queue_once(
        self,
        queue: crate::allocator::page::NormalPageQueue,
        block_size: crate::allocator::scalar::BlockSize,
    ) -> Option<crate::allocator::page::ActivePage> {
        let theap_ptr = self.ptr();
        let mut count = 0usize;
        let mut candidate_limit = 0usize;
        // SAFETY: the caller keeps the live current-thread heap initialized and stable.
        let mut page_full_retain =
            crate::allocator::policy::CompatPolicy::initial_full_retain(block_size, unsafe {
                theap_ptr.page_full_retain()
            });
        let mut page_candidate: Option<PagePtr> = None;
        #[cfg(feature = "bench-diagnostics")]
        let mut failed_extend = false;
        #[cfg(feature = "bench-diagnostics")]
        let mut selected_position = 0usize;

        for current in unsafe { queue.ptr().iter() } {
            count += 1;
            candidate_limit = candidate_limit.saturating_sub(1);

            let mut immediate_available = unsafe { current.has_immediate_free() };
            if !immediate_available {
                unsafe { current.collect_free_lists(false) };
                immediate_available = unsafe { current.has_immediate_free() };
            }

            if !immediate_available && !unsafe { current.is_expandable() } {
                if let Some(remaining) = page_full_retain.checked_sub(1) {
                    page_full_retain = remaining;
                } else {
                    unsafe {
                        alloc_debug_assert!(!current.is_in_full() && !current.has_immediate_free());
                        current.move_to_full_queue(queue.ptr());
                    }
                }
            } else {
                let replace = match page_candidate {
                    None => {
                        candidate_limit =
                            crate::allocator::policy::CompatPolicy::page_candidate_limit();
                        true
                    }
                    Some(prev) if unsafe { prev.all_free() } => {
                        unsafe {
                            let active = ActivePage::new_unchecked(prev);
                            let all_free = active.try_mark_all_free().unwrap_unchecked();
                            let _ = all_free.free_from_normal(queue);
                        }
                        true
                    }
                    Some(prev) => unsafe {
                        current.used() >= prev.used() && !current.is_mostly_used()
                    },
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

        unsafe {
            let stats = &mut *theap_ptr.stats();
            stats.page_searches.increase(count);
            stats.page_searches_count.increase(1);
        }

        let page = page_candidate.and_then(|page_ptr| {
            if !unsafe { page_ptr.has_immediate_free() } {
                alloc_debug_assert!(unsafe { page_ptr.is_expandable() });
                if !unsafe { self.extend_page_free(page_ptr) } {
                    #[cfg(feature = "bench-diagnostics")]
                    {
                        failed_extend = true;
                    }
                    return None;
                }
            }
            alloc_debug_assert!(unsafe { page_ptr.has_immediate_free() });
            Some(page_ptr)
        });

        let Some(page_ptr) = page else {
            #[cfg(feature = "bench-diagnostics")]
            crate::allocator::bench_diagnostics::page_queue_search(count, false, failed_extend);
            unsafe {
                self.collect_retired_pages(false);
            }
            let fresh = unsafe { self.alloc_fresh_page_for_queue(queue.ptr(), block_size, None) }?;
            alloc_debug_assert!(block_size.get() == unsafe { fresh.page().block_size().get() });
            alloc_debug_assert!(unsafe { queue.ptr() == self.ptr().page_queue_of(fresh.page()) });
            #[cfg(feature = "bench-diagnostics")]
            crate::allocator::bench_diagnostics::page_queue_fresh_allocation();
            return Some(fresh);
        };

        let queued = unsafe {
            let active = crate::allocator::page::ActivePage::new_unchecked(page_ptr);
            let queued = crate::allocator::page::QueuedPage::<crate::allocator::page::NormalQueue>::new_unchecked(active, queue);
            let queued = queued.move_to_front(self);
            queued.page().reset_retire_expire();
            queued
        };
        #[cfg(feature = "bench-diagnostics")]
        {
            crate::allocator::bench_diagnostics::page_queue_search(count, true, failed_extend);
            crate::allocator::bench_diagnostics::page_queue_selected(selected_position);
        }
        Some(queued.into_active())
    }

    /// Search a normal queue for an available page, extending, retiring, releasing, or allocating a
    /// page as required (retrying once if the first pass fails to allocate or extend).
    ///
    /// # Safety
    /// `self` must be the live current-thread owner of `queue`, and `queue` must be its live normal
    /// queue for `block_size`. Every linked page, its backing, geometry, keys, free lists, queue links,
    /// owner association, retirement state, and commit metadata must remain valid through the search.
    /// The caller must exclusively own local queue, direct-cache, free-list, page-state, random-state,
    /// and statistics mutation and exclude teardown, relinking, or other non-protocol page mutation;
    /// protocol atomic remote-free publication and abandoned-page claims remain permitted. TLD,
    /// subprocess, arena and page-map registries, OS configuration, and any stored release, purge, or
    /// commit callbacks and their opaque arguments reached during extension, collection, or fresh
    /// allocation must remain valid. Synchronous callbacks must not unwind or incompatibly reenter
    /// operations that mutate the participating heap, queue, page, arena, or backing. A successful
    /// result is the sole active capability returned from this search epoch.
    #[inline]
    unsafe fn find_free_page_in_queue(
        self,
        queue: crate::allocator::page::NormalPageQueue,
        block_size: crate::allocator::scalar::BlockSize,
    ) -> Option<crate::allocator::page::ActivePage> {
        if let Some(page) = unsafe { self.find_free_page_in_queue_once(queue, block_size) } {
            return Some(page);
        }
        #[cfg(feature = "bench-diagnostics")]
        crate::allocator::bench_diagnostics::page_queue_retry();
        unsafe { self.find_free_page_in_queue_once(queue, block_size) }
    }

    /// Return an available page from the front of a normal queue or from the complete queue-search
    /// and fresh-page fallback.
    ///
    /// # Safety
    /// `self` must be the live current-thread owner of `queue`, and `queue` must be its live normal
    /// queue for `block_size`. Every linked page, its backing, geometry, keys, free lists, queue links,
    /// owner association, retirement state, and commit metadata must remain valid. The caller must
    /// exclusively own local queue, direct-cache, free-list, page-state, random-state, and statistics
    /// mutation while excluding teardown, relinking, or non-protocol metadata mutation; protocol
    /// atomic remote-free publication and abandoned-page claims remain permitted. TLD, subprocess,
    /// arena/page-map registries, OS configuration, and stored release, purge, and commit callbacks
    /// and their opaque arguments must remain valid. Synchronous callbacks must not unwind or
    /// incompatibly reenter mutation of the participating heap, queue, page, arena, or backing.
    #[inline]
    unsafe fn find_free_page_for_size(
        self,
        queue: crate::allocator::page::NormalPageQueue,
        block_size: crate::allocator::scalar::BlockSize,
    ) -> Option<crate::allocator::page::AvailablePage> {
        // SAFETY: forwarded contract; the front probe writes nothing on a miss.
        if let Some(available) = unsafe { self.find_free_page_at_front(queue) } {
            return Some(available);
        }
        // SAFETY: only front-page absence or failed availability refinement reaches this fallback. The
        // caller-proven current-thread queue epoch covers the complete active search; success
        // establishes immediate availability before the returned Active capability is consumed once.
        unsafe { self.find_free_page_in_queue(queue, block_size) }
            .and_then(|active| active.try_available().ok())
    }

    /// Fast case for `find_free_page_for_size`: the queue's first page after a quick local collect.
    ///
    /// # Safety
    /// Same contract as `find_free_page_for_size`. A miss writes nothing.
    #[inline(always)]
    unsafe fn find_free_page_at_front(
        self,
        queue: crate::allocator::page::NormalPageQueue,
    ) -> Option<crate::allocator::page::AvailablePage> {
        // SAFETY: the caller keeps the exact live queue and its initialized head stable under
        // exclusive local ownership for this single front-page snapshot.
        if let Some(page) = unsafe { queue.ptr().first() } {
            // SAFETY: the caller proves the front page is live and current-thread owned with stable
            // local/available free lists; construct and consume the Local capability exactly once.
            let local = unsafe { crate::allocator::page::LocalPage::new_unchecked(page) };
            // SAFETY: the same exclusive page-local epoch permits the one availability refinement,
            // including its ordered local-to-available transfer when required.
            if let Ok(available) = unsafe { local.try_ensure_available() } {
                let avail_page = available.page();
                if SECURE_MODE
                    && unsafe {
                        // SAFETY: the available page and current-thread heap remain live. Preserve the
                        // capacity read, reserved read, comparison short circuit, then random-state
                        // mutation only when every preceding condition succeeds.
                        avail_page.capacity().get() < avail_page.reserved().get()
                            && ((self.random_next() & 1) == 1)
                    }
                {
                    // SAFETY: the selected page and owner remain live and exclusively locally mutable;
                    // extension may synchronously use the caller-proven commit callback and its state.
                    let _ = unsafe { self.extend_page_free(avail_page) };
                }
                // SAFETY: extension has completed or was skipped, and the same live selected page's
                // retirement countdown is exclusively locally mutable before returning its witness.
                unsafe { avail_page.reset_retire_expire() };
                return Some(available);
            }
        }
        None
    }

    /// Allocate one singleton huge page and return its available-list capability.
    ///
    /// # Safety
    /// `self` must be the live current-thread owner of `queue`, and `queue` must be its live huge
    /// queue. `layout` and `page_alignment` must describe the requested huge-page allocation. The
    /// caller must exclusively own local huge-queue and statistics mutation while heap/TLD/subprocess,
    /// arena/page-map registries, page backing and metadata remain live and stable against teardown,
    /// relinking, or non-protocol mutation. Protocol abandoned claims and atomic remote-free
    /// publication remain permitted. Stored release, purge, and commit callbacks and their opaque
    /// arguments reached synchronously must remain valid and must not unwind or incompatibly reenter
    /// operations that mutate the participating heap, queue, page, arena, or backing.
    #[inline]
    unsafe fn alloc_huge_page(
        self,
        layout: crate::allocator::layout::LayoutRequest,
        page_alignment: Option<crate::allocator::scalar::Alignment>,
        queue: crate::allocator::page::HugePageQueue,
    ) -> Option<crate::allocator::page::AvailablePage> {
        // SAFETY: the caller-proven current-thread heap and exact huge queue remain live under
        // exclusive local queue/stat mutation. The typed layout/alignment are passed unchanged through
        // the outlined arena/reclaim/publication transaction; backing registries and synchronous
        // release, purge, and commit callbacks remain stable, nonunwinding, and nonreentrant under its
        // contract.
        let active = unsafe {
            self.alloc_fresh_page_for_queue(
                queue.ptr(),
                crate::allocator::scalar::BlockSize::from_padded(layout.padded()),
                page_alignment,
            )
        }?;
        let page = active.page();
        #[cfg(debug_assertions)]
        // SAFETY: fresh allocation returned a live initialized huge singleton page.
        unsafe {
            alloc_debug_assert!(page.block_size().get() >= layout.padded().get());
            alloc_debug_assert!(page.is_huge());
            alloc_debug_assert!(page.is_singleton());
        }
        if STATS_ENABLED {
            // SAFETY: the caller exclusively owns the live current-thread heap statistics and keeps the
            // returned page metadata stable. Preserve the second block-size read and bytes update before
            // the count update in one coherent statistics epoch.
            unsafe {
                let stats = &mut *self.ptr().stats();
                stats.malloc_huge.increase(page.block_size().get());
                stats.malloc_huge_count.increase(1);
            }
        }
        active.try_available().ok()
    }

    #[inline(always)]
    /// Select an available page for a validated padded allocation request.
    ///
    /// # Safety
    /// `self` must remain the live current-thread heap, with exclusive access to
    /// its local direct cache, page queues, free lists, random state, and statistics
    /// while protocol atomic remote-free publication and abandoned-page claims may
    /// proceed. `size` must be the exact nonzero padded size for the request and
    /// `huge_alignment` its validated optional huge alignment. The heap's TLD and
    /// subprocess association, queue links and page metadata, arena/page-map
    /// registries, backing allocations, and initialized OS configuration must remain
    /// live and stable against teardown, relinking, or non-protocol mutation.
    /// Registered diagnostic, release, purge, and commit callbacks and their opaque
    /// arguments must remain valid for synchronous invocation, must not unwind, and
    /// must not incompatibly reenter mutation of the participating heap, queue,
    /// page, arena, or backing.
    unsafe fn find_page_for_size<const EXACT_HUGE: bool>(
        self,
        size: crate::allocator::scalar::PaddedSize,
        huge_alignment: Option<crate::allocator::scalar::Alignment>,
    ) -> Option<crate::allocator::page::AvailablePage> {
        let req_size = size.get().wrapping_sub(PADDING_SIZE);
        if req_size > MAX_ALLOC_SIZE {
            error_message(
                DiagnosticError::Overflow,
                format_args!("allocation request is too large ({req_size} bytes)\n"),
            );
            return None;
        }

        if huge_alignment.is_some() || size.get() > LARGE_MAX_OBJ_SIZE {
            // SAFETY: the caller keeps the live current-thread heap, OS configuration,
            // heap/arena registries, backing, stats, and callbacks valid through allocation.
            unsafe {
                let pq = self.ptr().page_queue(Bin::new_unchecked(
                    crate::allocator::config::BIN_HUGE as u16,
                ));
                let Some(queue) = crate::allocator::page::HugePageQueue::new(pq) else {
                    alloc_debug_assert!(false);
                    return None;
                };
                // Guarded huge blocks keep their exact OS-page-aligned `req_size`
                // so trailing guard placement cannot push the user pointer past the
                // clamped huge-page `PAGE_MAP` registration window (`LARGE_PAGE_SIZE - ARENA_SLICE_SIZE`).
                let block_size = if EXACT_HUGE {
                    size.get()
                } else {
                    os_round_up_alloc_size(size.get())
                };
                let layout = crate::allocator::layout::LayoutRequest::from_padded_unchecked(
                    crate::allocator::scalar::PaddedSize::new_unchecked(block_size),
                    crate::allocator::layout::Zeroed::No,
                );
                self.alloc_huge_page(layout, huge_alignment, queue)
            }
        } else {
            // SAFETY: `size <= LARGE_MAX_OBJ_SIZE` always maps to a normal bin (`1..BIN_HUGE`).
            unsafe {
                let pq = self.ptr().page_queue(bin_from_padded(size));
                let Some(block_size) = pq.block_size() else {
                    alloc_debug_assert!(false);
                    return None;
                };
                let queue = crate::allocator::page::NormalPageQueue::new_unchecked(pq);
                self.find_free_page_for_size(queue, block_size)
            }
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
pub(crate) unsafe fn malloc_generic(
    theap: Option<ThreadHeapPtr>,
    size: usize,
    zero: bool,
) -> Option<crate::allocator::layout::AllocatedBlock> {
    // SAFETY: forwards this function's contract unchanged.
    unsafe { malloc_generic_entry(theap, size, zero) }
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
    pub(crate) unsafe fn malloc_generic_raw(
        self,
        size: usize,
        zero: bool,
    ) -> *mut core::ffi::c_void {
        // SAFETY: forwards this function's contract unchanged.
        unsafe { malloc_generic_entry(Some(self), size, zero) }.map_or(
            ptr::null_mut(),
            crate::allocator::layout::AllocatedBlock::as_c_void,
        )
    }

    /// Allocate from the generic page path for a current-thread heap.
    ///
    /// # Safety
    /// `self` must identify a live initialized heap owned by the current thread. The caller must
    /// exclude concurrent local mutation of its counters, TLD, page queues, free lists, and stats;
    /// protocol atomic remote-free publication is permitted. `layout` must describe a supported
    /// padded allocation request, and `huge_alignment` must be `None` or a valid huge alignment.
    /// Heap collection, deferred-free, arena commit/purge, and error callbacks plus their opaque
    /// arguments must remain valid for synchronous invocation, must not incompatibly reenter this
    /// heap's local allocation state, and must not unwind.
    #[inline(always)]
    unsafe fn malloc_generic_request_inner<const EXACT_HUGE: bool>(
        self,
        layout: crate::allocator::layout::LayoutRequest,
        huge_alignment: Option<crate::allocator::scalar::Alignment>,
    ) -> Option<crate::allocator::layout::AllocatedBlock> {
        // SAFETY: forwards this function's contract unchanged.
        unsafe {
            match self.malloc_generic_fast(layout.padded().get(), layout.zeroed(), huge_alignment) {
                GenericFast::Hit(block) => Some(block),
                GenericFast::Counted => {
                    self.malloc_generic_outlined::<true, EXACT_HUGE>(layout, huge_alignment)
                }
                GenericFast::NotCounted => {
                    self.malloc_generic_outlined::<false, EXACT_HUGE>(layout, huge_alignment)
                }
            }
        }
    }

    pub(crate) unsafe fn malloc_generic_request(
        self,
        layout: crate::allocator::layout::LayoutRequest,
        huge_alignment: Option<crate::allocator::scalar::Alignment>,
    ) -> Option<crate::allocator::layout::AllocatedBlock> {
        unsafe { self.malloc_generic_request_inner::<false>(layout, huge_alignment) }
    }

    /// Like [`Self::malloc_generic_request`], but keeps exact OS-page-aligned huge block
    /// sizes for guarded allocations so trailing guard placement stays inside the
    /// registered `PAGE_MAP` window.
    ///
    /// # Safety
    /// Same contract as [`Self::malloc_generic_request`].
    pub(crate) unsafe fn malloc_generic_guarded_request(
        self,
        layout: crate::allocator::layout::LayoutRequest,
    ) -> Option<crate::allocator::layout::AllocatedBlock> {
        unsafe { self.malloc_generic_request_inner::<true>(layout, None) }
    }

    /// C `malloc_generic` for an ordinary size class when maintenance is not due and the
    /// queue's first page has a free block: count the call (first, as C does), quick-collect the
    /// first page, and pop a block. Every other case returns without allocating, so the caller
    /// continues with exactly C's remaining steps.
    ///
    /// # Safety
    /// `self` must satisfy the `malloc_generic_entry` contract.
    // Unoptimized builds give every inlined temporary its own stack slot, so inlining this would
    // keep its frame live under the generic body; loom's 32 KiB model stacks, which run this crate
    // as the test global allocator, overflow on a fresh-page allocation.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline(never))]
    unsafe fn malloc_generic_fast(
        self,
        size: usize,
        zeroed: crate::allocator::layout::Zeroed,
        huge_alignment: Option<crate::allocator::scalar::Alignment>,
    ) -> GenericFast {
        // Bound the requested size, so a padded size that wrapped still reaches C's overflow error.
        let req_size = size.wrapping_sub(PADDING_SIZE);
        if zeroed != crate::allocator::layout::Zeroed::No
            || huge_alignment.is_some()
            || req_size.wrapping_sub(1) >= LARGE_MAX_OBJ_SIZE - PADDING_SIZE
        {
            return GenericFast::NotCounted;
        }
        // SAFETY: the contract keeps `self` live, initialized, and exclusively current-thread
        // owned; an ordinary size (at most `LARGE_MAX_OBJ_SIZE`) selects a normal queue whose
        // first page and free lists are locally owned for this allocation.
        unsafe {
            let count = self.generic_count() + 1;
            if crate::allocator::policy::CompatPolicy::generic_maintenance_interval()
                .reached_by(count)
            {
                return GenericFast::NotCounted;
            }
            self.set_generic_count(count);
            let local_theap = crate::allocator::thread_heap::ThreadHeapLocal::new_unchecked(self);
            let padded = crate::allocator::scalar::PaddedSize::new_unchecked(size);
            let queue = crate::allocator::page::NormalPageQueue::new_unchecked(
                self.page_queue(bin_from_padded(padded)),
            );
            let Some(available) = local_theap.find_free_page_at_front(queue) else {
                return GenericFast::Counted;
            };
            let page = available.page();
            alloc_debug_assert!(page.block_size().get() >= size);
            alloc_debug_assert!(crate::allocator::ptr::ptr_is_aligned(
                page.slice_start(),
                PAGE_ALIGN
            ));
            alloc_debug_assert!(lookup_page(page.start().as_ptr()) == Some(page));
            let block = local_theap.alloc_from_page(
                available,
                padded,
                crate::allocator::layout::Zeroed::No,
            );
            if page.block_size().get() > SMALL_MAX_OBJ_SIZE && page.is_full() {
                page.move_to_full_cold();
            }
            GenericFast::Hit(block)
        }
    }

    /// The generic path when the fast path did not allocate; `COUNTED` when it already counted the
    /// call and found maintenance not due. Out of line so the entries keep small frames.
    ///
    /// # Safety
    /// Same contract as `Self::malloc_generic_request`.
    #[inline(never)]
    unsafe fn malloc_generic_outlined<const COUNTED: bool, const EXACT_HUGE: bool>(
        self,
        layout: crate::allocator::layout::LayoutRequest,
        huge_alignment: Option<crate::allocator::scalar::Alignment>,
    ) -> Option<crate::allocator::layout::AllocatedBlock> {
        let size = layout.padded().get();
        let zeroed = layout.zeroed();

        // SAFETY: the contract keeps `self` live, initialized, current-thread owned, and exclusively
        // mutable for local allocator state. This epoch preserves the original counter update order,
        // then performs deferred-free, retired-page, and optional full collection synchronously while
        // their callbacks and heap metadata remain valid and incompatible reentry is excluded.
        let local_theap = unsafe {
            let local_theap = crate::allocator::thread_heap::ThreadHeapLocal::new_unchecked(self);
            // A fast-path miss already counted this call and found maintenance not due.
            if !COUNTED {
                let generic_count = self.generic_count() + 1;
                self.set_generic_count(generic_count);
                if crate::allocator::policy::CompatPolicy::generic_maintenance_interval()
                    .reached_by(generic_count)
                {
                    let collect_count = self.generic_collect_count() + generic_count;
                    self.set_generic_collect_count(collect_count);
                    self.set_generic_count(0);
                    local_theap.collect_retired_pages(false);
                    local_theap.abandon_kept_full_pages();

                    let generic_collect =
                        crate::allocator::policy::CompatPolicy::generic_collect_limit();
                    if generic_collect.reached_by(collect_count) {
                        self.set_generic_collect_count(0);
                        local_theap.ptr().collect(false);
                    }
                }
            }
            local_theap
        };

        // SAFETY: the current-thread heap, queue registry, arenas, backing, and synchronous callbacks
        // remain live through this search epoch. Preserve the original first search, forced collection
        // only on failure, and single retry order; concurrent remote frees remain protocol-atomic.
        let available = unsafe {
            let mut available =
                local_theap.find_page_for_size::<EXACT_HUGE>(layout.padded(), huge_alignment);
            if available.is_none() {
                local_theap.ptr().collect(true);
                available =
                    local_theap.find_page_for_size::<EXACT_HUGE>(layout.padded(), huge_alignment);
            }
            available
        };

        let Some(available) = available else {
            let req_size = size.wrapping_sub(PADDING_SIZE);
            error_message(
                DiagnosticError::OutOfMemory,
                format_args!("unable to allocate memory ({req_size} bytes)\n"),
            );
            return None;
        };

        // SAFETY: `available` was selected from this exclusively locally mutated heap and keeps its
        // live page/free-list/backing relation through allocation. The layout supplies the required
        // padded-size fit. Block allocation and zeroing consume `available`, after which the page
        // remains live for the original large-page fullness test and possible queue transition.
        unsafe {
            let page = available.page();

            alloc_debug_assert!(page.block_size().get() >= size);
            alloc_debug_assert!(crate::allocator::ptr::ptr_is_aligned(
                page.slice_start(),
                PAGE_ALIGN
            ));
            alloc_debug_assert!(lookup_page(page.start().as_ptr()) == Some(page));

            let block = local_theap.alloc_from_page(available, layout.padded(), zeroed);

            if page.block_size().get() > SMALL_MAX_OBJ_SIZE && page.is_full() {
                page.move_to_full_queue(page.queue());
            }
            Some(block)
        }
    }
}

/// The body of [`malloc_generic`], inlined into each of its entry points so
/// none of them adds a call layer.
///
/// # Safety
/// Same contract as [`malloc_generic`].
#[inline(always)]
pub(crate) unsafe fn malloc_generic_entry(
    theap: Option<ThreadHeapPtr>,
    size: usize,
    zero: bool,
) -> Option<crate::allocator::layout::AllocatedBlock> {
    let zeroed = crate::allocator::layout::Zeroed::from_bool(zero);
    // SAFETY: an initialized heap is live and current-thread owned; the empty and wrong-thread
    // sentinels fail the check and take the full path below, which initializes the thread.
    if let Some(theap) = theap
        && unsafe { theap.is_initialized() }
    {
        let fast = unsafe { theap.malloc_generic_fast(size, zeroed, None) };
        match fast {
            GenericFast::Hit(block) => return Some(block),
            // SAFETY: the fast path accepted this initialized heap and size.
            GenericFast::Counted => {
                return unsafe {
                    theap.malloc_generic_outlined::<true, false>(
                        crate::allocator::layout::LayoutRequest::from_padded_unchecked(
                            crate::allocator::scalar::PaddedSize::new_unchecked(size),
                            zeroed,
                        ),
                        None,
                    )
                };
            }
            GenericFast::NotCounted => {}
        }
    }
    // SAFETY: forwards this function's contract unchanged.
    unsafe { malloc_generic_slow(theap, size, zeroed) }
}

/// `malloc_generic` when the fast path did not apply; out of line so the entry keeps no
/// frame.
///
/// # Safety
/// Same contract as `malloc_generic`.
#[inline(never)]
unsafe fn malloc_generic_slow(
    theap: Option<ThreadHeapPtr>,
    size: usize,
    zeroed: crate::allocator::layout::Zeroed,
) -> Option<crate::allocator::layout::AllocatedBlock> {
    // SAFETY: the raw-boundary contract supplies the allocator's padded-size word. Zero is
    // normalized exactly as before; every nonzero word is representable by `PaddedSize`, including
    // a result wrapped by caller arithmetic.
    let layout = unsafe {
        let padded = if size == 0 {
            crate::allocator::scalar::RequestedSize::new(
                crate::allocator::scalar::RequestedSize::MIN_ZERO_SIZE,
            )
            .padded_unchecked()
        } else {
            crate::allocator::scalar::PaddedSize::new_unchecked(size)
        };
        crate::allocator::layout::LayoutRequest::from_padded_unchecked(padded, zeroed)
    };

    // SAFETY: the contract permits the supported raw heap states and current-thread
    // initialization, keeps the selected heap's local allocation state exclusive, and keeps all
    // callbacks, backing, and registries valid through generic dispatch.
    unsafe {
        let theap = resolve_theap_or_default(theap)?;
        theap.malloc_generic_outlined::<false, false>(layout, None)
    }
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
pub(crate) unsafe fn resolve_theap_or_default(
    theap: Option<ThreadHeapPtr>,
) -> Option<ThreadHeapPtr> {
    // SAFETY: the input contract limits `theap` to `None`, static allocator sentinels, or live
    // readable allocator metadata, so the initialization probe may read its heap pointer field.
    if let Some(theap) = theap
        && unsafe { theap.is_initialized() }
    {
        return Some(theap);
    }
    crate::allocator::init::thread_init();
    // SAFETY: initialization completed for this thread and its default TLS slot remains stable
    // against concurrent teardown or mutation during this lookup.
    let theap = unsafe { crate::allocator::init::default_theap() };
    // SAFETY: the default lookup returns a static sentinel or live allocator thread heap, so
    // its heap pointer field is readable for this post-initialization check.
    if !unsafe { theap.is_initialized() } {
        return None;
    }
    // SAFETY: preserve the original assertion-conditional second default-slot read after
    // successful initialization; the current thread's TLS slot remains stable for both reads.
    alloc_debug_assert!(unsafe { crate::allocator::init::default_theap() } == theap);
    Some(theap)
}

/// Outcome of the generic fast path.
enum GenericFast {
    /// Allocated from the size class's first page.
    Hit(crate::allocator::layout::AllocatedBlock),
    /// Counted toward maintenance (not due) but the first page had no free block.
    Counted,
    /// Not eligible or maintenance due; nothing was written.
    NotCounted,
}

impl PagePtr {
    /// Move a large-block page that the fast path just filled to the full queue, as C's generic
    /// path does after allocating.
    ///
    /// # Safety
    /// `self` must belong to the current thread's heap and have just been allocated from.
    #[cold]
    #[inline(never)]
    unsafe fn move_to_full_cold(self) {
        // SAFETY: forwarded contract; the page's queue is the current thread heap's.
        unsafe { self.move_to_full_queue(self.queue()) }
    }
}
