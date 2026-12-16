//! Abandoned-page collection from cross-thread free publication.
//!
//! This module owns the free path's temporary `OwnedAbandonedPage` lifecycle:
//! collect the remote free list, then either free, reclaim, reabandon, or
//! release ownership back to the thread-free word.

use crate::allocator::arena::{
    arenas_free_page, arenas_reclaim_abandoned_page, try_reabandon_page_to_arena,
};
use crate::allocator::init::{page_associated_theap_peek, thread_is_initialized};
use crate::allocator::page::{MEDIUM_MAX_OBJ_SIZE, bin_from_block_size, reclaim_page_for_theap};
use crate::internal::{DEBUG_MODE, alloc_debug_assert};

unsafe fn try_free_abandoned(
    page: crate::allocator::page::OwnedAbandonedPage,
) -> Result<crate::allocator::page::DestroyedPage, crate::allocator::page::OwnedAbandonedPage> {
    // SAFETY: the owned witness keeps this page's initialized used count stable
    // while only protocol remote-head publication may race.
    if !unsafe { page.page().all_free() } {
        return Err(page);
    }
    // SAFETY: active claimed ownership keeps heap/MemId/list publication stable
    // while unabandon removes the matching bitmap/list/stat accounting.
    unsafe { arenas_reclaim_abandoned_page(&page, None) };
    let all_free = match page.try_mark_all_free() {
        Ok(all_free) => all_free,
        Err(page) => {
            alloc_debug_assert!(false);
            return Err(page);
        }
    };
    // SAFETY: the retained claim refined into the exact detached all-free page;
    // its atomic heap stats remain live through terminal release.
    Ok(unsafe { arenas_free_page(all_free, None) })
}

/// Try to re-publish a claimed abandoned page through mapped-abandoned state.
///
/// # Safety
/// `page` must be the unique live ownership claim for an initialized abandoned,
/// non-singleton, non-all-free page. Its count fields, flags, MemId, associated heap and stats,
/// arena membership, page-map registration, metadata, and backing must remain
/// live and stable until this call returns or consumes the claim. Concurrent
/// claim, reassignment, relink, backing release, or teardown is excluded;
/// protocol remote-free publication may continue through allocator atomics.
/// Arena, purge, commit, tracking, and diagnostic callbacks and opaque arguments
/// must remain valid for synchronous invocation, must not incompatibly reenter
/// this page, heap, or arena, and must not unwind. Every rejected path returns
/// the original ownership witness unchanged; success consumes it into the exact
/// terminal disposition.
unsafe fn try_reabandon_mapped(
    page: crate::allocator::page::OwnedAbandonedPage,
) -> Result<crate::allocator::page::AbandonedDisposition, crate::allocator::page::OwnedAbandonedPage>
{
    #[cfg(feature = "bench-diagnostics")]
    crate::allocator::bench_diagnostics::reabandon_attempt();
    let page_ptr = page.page();
    let page_raw = page_ptr.as_ptr();
    // SAFETY: the unique claimed witness keeps the initialized used/reserved
    // fields live and stable while protocol remote publication may continue.
    if unsafe { page_ptr.is_mostly_used() } {
        #[cfg(feature = "bench-diagnostics")]
        crate::allocator::bench_diagnostics::reabandon_fail_mostly_used();
        return Err(page);
    }
    // SAFETY: the contract keeps this claimed page's MemId field initialized,
    // readable, and stable through the classification and possible transition.
    let memid = unsafe { (*page_raw).memid };
    let Some(arena_memid) = memid.as_arena() else {
        #[cfg(feature = "bench-diagnostics")]
        crate::allocator::bench_diagnostics::reabandon_fail_non_arena();
        return Err(page);
    };
    // SAFETY: the unique claim keeps the atomic owner/flag word live; protocol
    // remote-head publication does not change its mapped-abandoned flag.
    if unsafe { page_ptr.is_abandoned_mapped() } {
        #[cfg(feature = "bench-diagnostics")]
        crate::allocator::bench_diagnostics::reabandon_fail_already_mapped();
        return Err(page);
    }

    // SAFETY: the claimed page is initialized and count-stable. The preceding
    // mostly-used rejection excludes a full page.
    alloc_debug_assert!(!unsafe { page_ptr.is_full() });
    // SAFETY: the retained unique claim, decoded matching arena MemId, stable
    // backing/map/heap state, and callback obligations establish the complete
    // consuming reabandon transaction. Failure returns the same witness.
    let reabandoned = unsafe { try_reabandon_page_to_arena(page, arena_memid) };
    #[cfg(feature = "bench-diagnostics")]
    {
        if reabandoned.is_ok() {
            crate::allocator::bench_diagnostics::reabandon_success();
        } else {
            crate::allocator::bench_diagnostics::reabandon_fail_arena_reject();
        }
    }
    reabandoned
}

/// Release a claimed abandoned page back to the remote-free ownership protocol.
///
/// # Safety
/// `page` must be the unique live ownership claim for an initialized abandoned,
/// non-all-free page. Its atomic thread-free word, metadata, backing, encoded
/// links and keys, counts, MemId, arena/page-map registration, associated heap,
/// and stats must remain live through return or a terminal consuming path.
/// `tf_expect` must be an owned observation of that page's thread-free word
/// produced by the preceding collection transaction; its optional head must be
/// the exact head still published there. Protocol remote pushes may race only
/// through the atomic thread-free word; competing ownership transitions,
/// relinking, reclamation, backing release, and teardown are excluded. Arena,
/// purge, commit, tracking, and diagnostic callbacks plus opaque arguments must
/// remain valid for synchronous invocation, must not incompatibly reenter this
/// page, heap, or arena, and must not unwind. A successful release CAS consumes
/// the claim into `StillAbandoned`; nested collection may instead consume it
/// into `Destroyed` or `Mapped`, after which this function performs no page
/// access.
unsafe fn release_abandoned_ownership(
    mut page: crate::allocator::page::OwnedAbandonedPage,
    mut tf_expect: crate::allocator::block::ThreadFreeWord,
) -> crate::allocator::page::AbandonedDisposition {
    // SAFETY: the unique claimed witness and function contract keep the page's
    // initialized state and atomic thread-free field live. Snapshot the atomic
    // field only after validating the exact abandoned, owned, non-all-free state.
    let atomic_tf = unsafe {
        let page_ptr = page.page();
        alloc_debug_assert!(page_ptr.is_owned());
        alloc_debug_assert!(page_ptr.is_abandoned());
        alloc_debug_assert!(!page_ptr.all_free());
        page_ptr.thread_free_cell()
    };

    #[cfg(feature = "bench-diagnostics")]
    crate::allocator::bench_diagnostics::ownership_release_cas_attempt();
    // SAFETY: `atomic_tf` projects the retained live page's thread-free word;
    // `tf_expect` is the caller-provided owned observation and each failed CAS
    // refreshes it before the retry body examines the newly published head.
    while let Err(observed) = atomic_tf.release_ownership(tf_expect) {
        tf_expect = observed;
        #[cfg(feature = "bench-diagnostics")]
        crate::allocator::bench_diagnostics::ownership_release_cas_retry();
        alloc_debug_assert!(tf_expect.is_owned());
        while tf_expect.head().is_some() {
            #[cfg(feature = "bench-diagnostics")]
            crate::allocator::bench_diagnostics::ownership_release_nested_collection();
            // SAFETY: the retained unique claim keeps the page, encoded links,
            // keys, counts, and backing stable while the observed remote head is
            // collected into its abandoned-page free lists.
            unsafe { crate::allocator::page::collect_page_free_lists_abandoned(&page, false) };
            // SAFETY: after collection the same unique claim and terminal
            // lifecycle contract permit freeing an all-free page. Success
            // consumes it, so this function returns without further page use.
            page = match unsafe { try_free_abandoned(page) } {
                Ok(page) => return crate::allocator::page::AbandonedDisposition::Destroyed(page),
                Err(page) => page,
            };
            // SAFETY: a non-all-free retained claim still satisfies the stable
            // MemId/arena/map and callback contract for the consuming mapped-
            // reabandon attempt. Success is terminal; failure returns the claim.
            page = match unsafe { try_reabandon_mapped(page) } {
                Ok(disposition) => return disposition,
                Err(page) => page,
            };
            tf_expect = atomic_tf.load_relaxed();
        }
        #[cfg(feature = "bench-diagnostics")]
        crate::allocator::bench_diagnostics::ownership_release_cas_attempt();
    }
    crate::allocator::page::AbandonedDisposition::StillAbandoned
}

/// # Safety
/// `page` must be the unique live ownership claim for an abandoned, non-all-free page whose remote
/// free head has already been collected. Its registration, backing, geometry, associated-heap
/// pointer, MemId, and abandoned arena/list accounting must remain live and stable until this call
/// returns or consumes the claim. Any heap selected for reclaim must be initialized, current-thread
/// local, and exclusively mutable for its TLD, queue array, page links, and stats; remote publication
/// may occur only through allocator atomics. Teardown, backing release, heap relink, and incompatible
/// callback reentry must be excluded. Arena, purge, commit, tracking, and diagnostic callbacks and
/// opaque arguments must remain valid for synchronous invocation and must not unwind. `decision`
/// must describe the active reclaim-on-free policy for this operation.
unsafe fn try_reclaim_abandoned(
    page: crate::allocator::page::OwnedAbandonedPage,
    block_size: crate::allocator::scalar::BlockSize,
    reclaim_on_free: crate::allocator::scalar::PageReclaimOnFree,
) -> Result<crate::allocator::page::ActivePage, crate::allocator::page::OwnedAbandonedPage> {
    #[cfg(feature = "bench-diagnostics")]
    crate::allocator::bench_diagnostics::abandoned_reclaim_attempt();

    // SAFETY: the unique claimed page remains live with stable owner, used count, geometry, MemId,
    // and associated-heap metadata while this epoch validates its invariants.
    let (page_ptr, page_raw) = unsafe {
        let page_ptr = page.page();
        let page_raw = page_ptr.as_ptr();
        alloc_debug_assert!(page_ptr.is_owned());
        alloc_debug_assert!(page_ptr.is_abandoned());
        alloc_debug_assert!(!page_ptr.all_free());
        alloc_debug_assert!(page_ptr.block_size() == block_size);
        alloc_debug_assert!(block_size.get() <= MEDIUM_MAX_OBJ_SIZE);
        alloc_debug_assert!(reclaim_on_free.is_enabled());
        (page_ptr, page_raw)
    };

    // SAFETY: allocator lifecycle keeps the current thread-state slot initialized and readable.
    if !unsafe { thread_is_initialized() } {
        #[cfg(feature = "bench-diagnostics")]
        crate::allocator::bench_diagnostics::abandoned_reclaim_fail_thread_uninit();
        return Err(page);
    }

    // SAFETY: the claimed page's associated-heap field remains live and stable. A returned heap
    // remains initialized and current-thread local through the reclaim decision and transition.
    let Some(associated) = (unsafe { page_associated_theap_peek(page_ptr) }) else {
        #[cfg(feature = "bench-diagnostics")]
        crate::allocator::bench_diagnostics::abandoned_reclaim_fail_no_theap();
        return Err(page);
    };
    let theap = associated.as_ptr();

    // SAFETY: the associated heap and its TLD, reclaim flag, arena selection, queue metadata, and
    // stats remain live and stable. Current-thread ownership gives exclusive local mutation rights;
    // the claimed page's owner, used count, MemId, and associated-heap identity remain stable.
    let (owner, max_reclaim) = unsafe {
        if !(*theap).allow_page_reclaim {
            #[cfg(feature = "bench-diagnostics")]
            crate::allocator::bench_diagnostics::abandoned_reclaim_fail_reclaim_disabled();
            return Err(page);
        }

        let mut max_reclaim = crate::allocator::scalar::PageReclaimLimit::Bounded(0);
        if theap == (*page_raw).theap {
            let context = if (*associated.tld_local().as_ptr()).is_in_threadpool {
                crate::allocator::policy::ReclaimContext::ThreadPool
            } else {
                crate::allocator::policy::ReclaimContext::SameThreadHeap
            };
            max_reclaim = crate::allocator::policy::CompatPolicy::reclaim_limit(context);
        } else if reclaim_on_free.is_cross_thread_allowed()
            && !(*associated.tld_local().as_ptr()).is_in_threadpool
            && !page_ptr.is_mostly_used()
            && (*page_raw).memid.is_arena()
        {
            max_reclaim = crate::allocator::policy::CompatPolicy::reclaim_limit(
                crate::allocator::policy::ReclaimContext::CrossThreadHeap,
            );
        }
        (
            crate::allocator::thread_heap::ThreadHeapLocal::new_unchecked(associated),
            max_reclaim,
        )
    };

    if let crate::allocator::scalar::PageReclaimLimit::Bounded(max_reclaim) = max_reclaim {
        // SAFETY: `owner` retains the live current-thread heap witness. The validated block size
        // selects its matching live queue, whose count remains stable under exclusive local access.
        let within_limit = unsafe {
            let pq = owner.ptr().page_queue(bin_from_block_size(block_size));
            (*pq.as_ptr()).count <= max_reclaim
        };
        if !within_limit {
            #[cfg(feature = "bench-diagnostics")]
            crate::allocator::bench_diagnostics::abandoned_reclaim_fail_queue_limit();
            return Err(page);
        }
    }

    // SAFETY: the unique claimed page, its backing/MemId and abandoned publication, and `owner`
    // remain live through this terminal epoch. Unabandon first removes matching arena/list/stats
    // accounting; reclaim then consumes the claim and publishes the Active page to `owner`; only
    // owner stats are touched afterward. Neither `page` nor `page_raw` is used after consumption,
    // and callbacks cannot incompatibly reenter or unwind.
    let active = unsafe {
        arenas_reclaim_abandoned_page(&page, Some(owner));
        let active = reclaim_page_for_theap(page, owner);
        (*theap).stats.pages_reclaim_on_free.increase(1);
        active
    };
    #[cfg(feature = "bench-diagnostics")]
    crate::allocator::bench_diagnostics::abandoned_reclaim_success();
    Ok(active)
}

/// Collect a remote free after its publication acquired abandoned-page ownership.
///
/// # Safety
/// `page` must be the unique live ownership claim for the initialized abandoned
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
pub(super) unsafe fn collect_after_remote_free(
    page: crate::allocator::page::OwnedAbandonedPage,
    published: crate::allocator::block::PublishedRemoteHead,
) -> crate::allocator::page::AbandonedDisposition {
    // SAFETY: the unique claim keeps this page's initialized state, backing,
    // owner word, and block-size field live and stable while protocol remote
    // pushes may prepend to the published chain.
    let (page_ptr, block_size_typed) = unsafe {
        let page_ptr = page.page();
        let block_size = page_ptr.block_size();
        alloc_debug_assert!(page_ptr.is_owned());
        alloc_debug_assert!(page_ptr.is_abandoned());
        (page_ptr, block_size)
    };
    let block_size = block_size_typed.get();

    let mt_free = published.head();
    let expected_thread_free =
        match crate::allocator::policy::CompatPolicy::remote_collect_mode(block_size_typed) {
            crate::allocator::policy::RemoteCollectMode::PartialKeepPublishedHead => {
                // SAFETY: the claimed owner and matching captured publication keep
                // its link and tail structurally valid. Newer pushes may prepend but
                // cannot mutate that tail; no competing collector or page transition
                // can race this partial collection. The policy requires at least 16
                // reserved blocks before using the partial path.
                unsafe {
                    alloc_debug_assert!(page_ptr.reserved().get() >= 16);
                    crate::allocator::page::page_collect_abandoned_remote_tail(&page, published);
                }
                crate::allocator::block::ThreadFreeWord::from_parts(
                    Some(mt_free),
                    crate::allocator::block::ThreadFreeOwner::Owned,
                )
            }
            crate::allocator::policy::RemoteCollectMode::FullDetach => {
                published.leave_published();
                // SAFETY: the unique abandoned-page claim keeps the complete
                // published chain, page-local lists, counts, keys, and backing live
                // while this full collection atomically detaches and consumes it.
                unsafe {
                    crate::allocator::page::collect_page_free_lists_abandoned(&page, false);
                }
                crate::allocator::block::ThreadFreeWord::from_parts(
                    None,
                    crate::allocator::block::ThreadFreeOwner::Owned,
                )
            }
        };

    let reclaim_on_free = crate::allocator::policy::CompatPolicy::reclaim_on_free_mode();
    if DEBUG_MODE {
        // SAFETY: the retained unique claim keeps the page's initialized flags
        // and counts readable for these debug-only consistency checks.
        unsafe {
            if page_ptr.is_singleton() {
                alloc_debug_assert!(page_ptr.all_free());
            }
            if page_ptr.is_full() {
                alloc_debug_assert!(page_ptr.is_mostly_used());
            }
        }
    }

    // SAFETY: remote collection has updated the retained claimed page's counts;
    // its arena registration and backing remain live for the terminal all-free
    // check and possible destruction. Success consumes the page exactly once.
    let mut page = match unsafe { try_free_abandoned(page) } {
        Ok(page) => return crate::allocator::page::AbandonedDisposition::Destroyed(page),
        Err(page) => page,
    };
    if block_size <= MEDIUM_MAX_OBJ_SIZE && reclaim_on_free.is_enabled() {
        // SAFETY: the non-all-free claimed page retains stable backing, MemId,
        // associated-heap, and arena state. The validated policy permits this
        // consuming reclaim attempt; failure returns the same claim.
        page = match unsafe { try_reclaim_abandoned(page, block_size_typed, reclaim_on_free) } {
            Ok(page) => return crate::allocator::page::AbandonedDisposition::Reclaimed(page),
            Err(page) => page,
        };
    }
    // SAFETY: the retained non-all-free claim and stable arena/MemId state
    // permit the consuming mapped-reabandon attempt. Failure returns the claim.
    let page = match unsafe { try_reabandon_mapped(page) } {
        Ok(disposition) => return disposition,
        Err(page) => page,
    };

    // SAFETY: the retained claim remains live and `expected_thread_free` is the
    // exact owned observation produced by the preceding partial/full collection.
    // A stale captured head is intentional: newer pushes force the release CAS
    // into its collect/retry path before ownership can be cleared.
    unsafe { release_abandoned_ownership(page, expected_thread_free) }
}
