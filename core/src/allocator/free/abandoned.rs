//! Abandoned-page collection from cross-thread free publication.
//!
//! This module owns the free path's temporary `OwnedAbandonedPage` lifecycle:
//! collect the remote free list, then either free, reclaim, reabandon, or
//! release ownership back to the thread-free word.

#[cfg(feature = "bench-diagnostics")]
use crate::allocator::bench_diagnostics;
use crate::allocator::block::{
    AtomicThreadFree, PublishedRemoteHead, ThreadFreeOwner, ThreadFreeWord,
};
use crate::allocator::init::thread_is_initialized;
use crate::allocator::model_trace::model_step;
use crate::allocator::options;
use crate::allocator::page::{
    AbandonedDisposition, ActivePage, DestroyedPage, MEDIUM_MAX_OBJ_SIZE, OwnedAbandonedPage,
    bin_from_block_size,
};
use crate::allocator::policy::{CompatPolicy, ReclaimContext, RemoteCollectMode};
use crate::allocator::scalar::{BlockSize, PageReclaimLimit, PageReclaimOnFree};
use crate::allocator::thread_heap::{ThreadHeapLocal, ThreadScope};
use crate::internal::{DEBUG_MODE, alloc_debug_assert};
use crate::pal::Pal;

impl OwnedAbandonedPage {
    /// Release the page if every one of its blocks is free.
    fn try_free<P: Pal>(self) -> Result<DestroyedPage, Self> {
        self.unpublish_if_all_free::<P>(None)
            .map(|all_free| all_free.release_to_arena::<P>(None))
    }

    /// Try to re-publish a claimed abandoned page through mapped-abandoned state.
    /// Every rejected path returns the claim unchanged; success consumes it.
    fn try_reabandon_mapped<P: Pal>(self) -> Result<AbandonedDisposition<'static>, Self> {
        #[cfg(feature = "bench-diagnostics")]
        bench_diagnostics::reabandon_attempt();
        let page_ptr = self.held();
        if page_ptr.is_mostly_used() {
            #[cfg(feature = "bench-diagnostics")]
            bench_diagnostics::reabandon_fail_mostly_used();
            return Err(self);
        }
        if !page_ptr.memid().is_arena() {
            #[cfg(feature = "bench-diagnostics")]
            bench_diagnostics::reabandon_fail_non_arena();
            return Err(self);
        }
        if page_ptr.is_abandoned_mapped() {
            #[cfg(feature = "bench-diagnostics")]
            bench_diagnostics::reabandon_fail_already_mapped();
            return Err(self);
        }

        alloc_debug_assert!(!page_ptr.is_full());
        let reabandoned = self.try_reabandon_to_arena::<P>();
        #[cfg(feature = "bench-diagnostics")]
        {
            if reabandoned.is_ok() {
                bench_diagnostics::reabandon_success();
            } else {
                bench_diagnostics::reabandon_fail_arena_reject();
            }
        }
        reabandoned
    }

    /// Release a claimed abandoned page back to the remote-free ownership protocol.
    ///
    /// `tf_expect` is the thread-free word this thread last saw. If the word has
    /// changed, the remote frees that arrived are collected first, and the page
    /// is released or mapped again if that became possible. A stale `tf_expect`
    /// only costs a retry.
    fn release_ownership<P: Pal>(
        mut self,
        mut tf_expect: ThreadFreeWord,
    ) -> AbandonedDisposition<'static> {
        // SAFETY: the unique claimed witness and function contract keep the page's
        // initialized state and atomic thread-free field live. Snapshot the atomic
        // field only after validating the exact abandoned, owned, non-all-free state.
        let atomic_tf = unsafe {
            let page_ptr = self.held();
            alloc_debug_assert!(page_ptr.is_owned());
            alloc_debug_assert!(page_ptr.is_abandoned());
            alloc_debug_assert!(!page_ptr.all_free());
            page_ptr.ptr().thread_free_cell()
        };

        #[cfg(feature = "bench-diagnostics")]
        bench_diagnostics::ownership_release_cas_attempt();
        // SAFETY: `atomic_tf` projects the retained live page's thread-free word;
        // `tf_expect` is the caller-provided owned observation and each failed CAS
        // refreshes it before the retry body examines the newly published head.
        #[cfg(rimalloc_model_trace)]
        let page_addr = self.page().as_ptr().addr();
        while let Err(observed) = model_step!(
            unsafe { AtomicThreadFree::release_ownership(atomic_tf, tf_expect) },
            |released| {
                if released.is_ok() {
                    crate::allocator::model_trace::model_event!(Unown, page_addr);
                }
            }
        ) {
            tf_expect = observed;
            #[cfg(feature = "bench-diagnostics")]
            bench_diagnostics::ownership_release_cas_retry();
            alloc_debug_assert!(tf_expect.is_owned());
            while tf_expect.head().is_some() {
                #[cfg(feature = "bench-diagnostics")]
                bench_diagnostics::ownership_release_nested_collection();
                self.collect_free_lists::<P>(false);
                self = match self.try_free::<P>() {
                    Ok(page) => return AbandonedDisposition::Destroyed(page),
                    Err(page) => page,
                };
                self = match self.try_reabandon_mapped::<P>() {
                    Ok(disposition) => return disposition,
                    Err(page) => page,
                };
                tf_expect = atomic_tf.load_relaxed();
            }
            #[cfg(feature = "bench-diagnostics")]
            bench_diagnostics::ownership_release_cas_attempt();
        }
        AbandonedDisposition::StillAbandoned
    }

    /// # Safety
    /// `self` must be the unique live ownership claim for an abandoned, non-all-free page whose
    /// remote free head has already been collected. Its registration, backing, geometry,
    /// associated-heap pointer, MemId, and abandoned arena/list accounting must remain live and
    /// stable until this call returns or consumes the claim. Any heap selected for reclaim must be
    /// initialized, current-thread local, and exclusively mutable for its TLD, queue array, page
    /// links, and stats; remote publication may occur only through allocator atomics. Teardown,
    /// backing release, heap relink, and incompatible callback reentry must be excluded. Arena,
    /// purge, commit, tracking, and diagnostic callbacks and opaque arguments must remain valid
    /// for synchronous invocation and must not unwind. `reclaim_on_free` must describe the active
    /// reclaim-on-free policy for this operation.
    unsafe fn try_reclaim<'h, P: Pal>(
        self,
        block_size: BlockSize,
        reclaim_on_free: PageReclaimOnFree,
    ) -> Result<ActivePage<'h>, Self> {
        let scope = ThreadScope::new();
        #[cfg(feature = "bench-diagnostics")]
        bench_diagnostics::abandoned_reclaim_attempt();

        let page_ptr = {
            let page_ptr = self.held();
            alloc_debug_assert!(page_ptr.is_owned());
            alloc_debug_assert!(page_ptr.is_abandoned());
            alloc_debug_assert!(!page_ptr.all_free());
            alloc_debug_assert!(page_ptr.block_size() == block_size);
            alloc_debug_assert!(block_size.get() <= MEDIUM_MAX_OBJ_SIZE);
            alloc_debug_assert!(reclaim_on_free.is_enabled());
            page_ptr
        };

        // SAFETY: allocator lifecycle keeps the current thread-state slot initialized and readable.
        if !unsafe { thread_is_initialized::<P>() } {
            #[cfg(feature = "bench-diagnostics")]
            bench_diagnostics::abandoned_reclaim_fail_thread_uninit();
            return Err(self);
        }

        // SAFETY: the claimed page's associated-heap field remains live and stable. A returned
        // heap remains initialized and current-thread local through the reclaim decision and
        // transition.
        let Some(associated) = (unsafe { page_ptr.ptr().associated_theap_peek::<P>() }) else {
            #[cfg(feature = "bench-diagnostics")]
            bench_diagnostics::abandoned_reclaim_fail_no_theap();
            return Err(self);
        };

        // SAFETY: the peek returns the current thread's initialized heap for the
        // page's heap, which stays so through the reclaim decision and transition.
        let owner = unsafe { ThreadHeapLocal::new_unchecked(&scope, associated) };

        let own_page = associated.as_ptr() == page_ptr.theap_raw();
        let max_reclaim = if own_page {
            let context = if owner.tld().is_in_threadpool() {
                ReclaimContext::ThreadPool
            } else {
                ReclaimContext::SameThreadHeap
            };
            options::reclaim_limit(context)
        } else if reclaim_on_free.is_cross_thread_allowed()
            && !owner.tld().is_in_threadpool()
            && !page_ptr.is_mostly_used()
        {
            options::reclaim_limit(ReclaimContext::CrossThreadHeap)
        } else {
            // Another thread's page that this mode or the page itself rules
            // out: it stays abandoned. A thread that allocates its size can
            // still take an arena page (`try_find_abandoned_page`), but that
            // search does not see an OS-backed one, which goes unused until a
            // later free adopts or empties it. C 3.3.2 falls through here with
            // a limit of 0, which adopts the page whenever this thread has none
            // of its size, past every check above.
            #[cfg(feature = "bench-diagnostics")]
            bench_diagnostics::abandoned_reclaim_fail_reclaim_disabled();
            return Err(self);
        };

        // Check the L1 thread-local queue cap before consulting NUMA locality
        // so full queues reject immediately with zero OS/topology lookups.
        if let PageReclaimLimit::Bounded(max_reclaim) = max_reclaim {
            // SAFETY: `owner` retains the live current-thread heap witness. The validated block
            // size selects its matching live queue, whose count remains stable under exclusive
            // local access.
            let within_limit = unsafe {
                let pq = owner.page_queue(bin_from_block_size(block_size));
                pq.as_ref().count() <= max_reclaim
            };
            if !within_limit {
                #[cfg(feature = "bench-diagnostics")]
                bench_diagnostics::abandoned_reclaim_fail_queue_limit();
                return Err(self);
            }
        }

        // Another thread's page is adopted only from a local arena. A thread takes
        // its own page back wherever it now runs: a refusal would send every later
        // free of the page through this path again.
        let numa_local = own_page
            || page_ptr.memid().as_arena().is_none_or(|a| {
                let arena_numa = a.arena().numa_node();
                arena_numa.is_any()
                    || arena_numa.is_suitable_for(crate::allocator::os::effective_numa_node::<P>())
            });
        if !numa_local {
            #[cfg(feature = "bench-diagnostics")]
            bench_diagnostics::abandoned_reclaim_fail_reclaim_disabled();
            return Err(self);
        }

        crate::pal::probe::page_reclaim(
            page_ptr.start().as_ptr().addr(),
            block_size.get(),
            usize::from(page_ptr.used().get()),
            1,
        );
        // SAFETY: the unique claimed page, its backing/MemId and abandoned publication, and
        // `owner` remain live through this terminal epoch. Unabandon first removes matching
        // arena/list/stats accounting; reclaim then consumes the claim and publishes the Active
        // page to `owner`; only owner stats are touched afterward. Neither `self` nor `page_ptr`
        // is used after consumption, and callbacks cannot incompatibly reenter or unwind.
        let active = unsafe {
            let active = self.unpublish::<P>(Some(owner)).reclaim_for::<P>(owner);
            associated
                .as_ref()
                .stats()
                .pages_reclaim_on_free
                .increase(1);
            active
        };
        #[cfg(feature = "bench-diagnostics")]
        bench_diagnostics::abandoned_reclaim_success();
        Ok(active)
    }

    /// Collect a remote free after its publication acquired abandoned-page ownership.
    ///
    /// # Safety
    /// `self` must be the unique live ownership claim for the initialized abandoned
    /// page containing `published`. `published` must be the exact block link whose
    /// successful remote publication acquired that ownership; newer remote pushes
    /// may precede it, but it must remain reachable in the page's published remote
    /// chain until consumed here. The page's atomic thread-free word, backing,
    /// encoded-link keys, counts, free lists, MemId, arena/page-map registration,
    /// associated heap, and stats must remain live through return or a terminal
    /// consuming transition. Remote pushes may race only through the allocator's
    /// atomic protocol; competing collection, ownership transitions, relinking,
    /// reclaim, reabandon, backing release, and teardown are excluded. Arena,
    /// purge, commit, tracking, and diagnostic callbacks and their opaque arguments
    /// must remain valid for synchronous invocation, must not incompatibly reenter
    /// this page, heap, or arena, and must not unwind. Any heap selected for reclaim
    /// must be initialized and current-thread local, with exclusive local mutation
    /// of its TLD, queues, page links, and stats.
    ///
    /// Partial collection carries the captured block as the deliberately possibly
    /// stale release-CAS expectation, including when final-block collection has
    /// already detached it; full collection carries a null expectation. The claim
    /// is consumed exactly once into `Destroyed`, `Reclaimed`, `Mapped`, or
    /// `StillAbandoned`, with no page access after a terminal transition.
    #[cold]
    #[inline(never)]
    pub(super) unsafe fn collect_after_remote_free<'h, P: Pal>(
        self,
        published: PublishedRemoteHead,
    ) -> AbandonedDisposition<'h> {
        let (page_ptr, block_size_typed) = {
            let page_ptr = self.held();
            let block_size = page_ptr.block_size();
            alloc_debug_assert!(page_ptr.is_owned());
            alloc_debug_assert!(page_ptr.is_abandoned());
            (page_ptr, block_size)
        };
        let block_size = block_size_typed.get();

        let mt_free = published.head();
        let expected_thread_free = match CompatPolicy::remote_collect_mode(block_size_typed) {
            RemoteCollectMode::PartialKeepPublishedHead => {
                // SAFETY: the claimed owner and matching captured publication keep
                // its link and tail structurally valid. Newer pushes may prepend but
                // cannot mutate that tail; no competing collector or page transition
                // can race this partial collection. The policy requires at least 16
                // reserved blocks before using the partial path.
                unsafe {
                    alloc_debug_assert!(page_ptr.reserved().get() >= 16);
                    self.collect_remote_tail::<P>(published);
                }
                ThreadFreeWord::from_parts(Some(mt_free), ThreadFreeOwner::Owned)
            }
            RemoteCollectMode::FullDetach => {
                published.leave_published();
                self.collect_free_lists::<P>(false);
                ThreadFreeWord::from_parts(None, ThreadFreeOwner::Owned)
            }
        };

        let reclaim_on_free = options::reclaim_on_free_mode();
        if DEBUG_MODE {
            if page_ptr.is_singleton() {
                alloc_debug_assert!(page_ptr.all_free());
            }
            if page_ptr.is_full() {
                alloc_debug_assert!(page_ptr.is_mostly_used());
            }
        }

        let mut page = match self.try_free::<P>() {
            Ok(page) => return AbandonedDisposition::Destroyed(page),
            Err(page) => page,
        };
        if block_size <= MEDIUM_MAX_OBJ_SIZE && reclaim_on_free.is_enabled() {
            // SAFETY: the non-all-free claimed page retains stable backing, MemId,
            // associated-heap, and arena state. The validated policy permits this
            // consuming reclaim attempt; failure returns the same claim.
            page = match unsafe { page.try_reclaim::<P>(block_size_typed, reclaim_on_free) } {
                Ok(page) => return AbandonedDisposition::Reclaimed(page),
                Err(page) => page,
            };
        }
        let page = match page.try_reabandon_mapped::<P>() {
            Ok(disposition) => return disposition,
            Err(page) => page,
        };

        page.release_ownership::<P>(expected_thread_free)
    }
}
