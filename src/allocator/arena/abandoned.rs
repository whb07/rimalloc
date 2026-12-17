//! Abandoned-page ownership and per-heap arena page-table helpers.
//!
//! This module owns the small unsafe surface where abandoned pages are claimed
//! back into a thread heap and where the heap-local arena page table is lazily
//! published for those ownership checks.

use core::ptr::{self, NonNull};
use core::sync::atomic::Ordering;

use super::model::PageArenaMembership;
use crate::allocator::arena::{ArenaPages, ArenaRef};
use crate::allocator::block::AtomicThreadFree;
#[cfg(debug_assertions)]
use crate::allocator::config::PAGE_ALIGN;
use crate::allocator::heap::HeapRef;
#[cfg(debug_assertions)]
use crate::allocator::init::current_thread_id;
use crate::allocator::model_trace::model_event;
use crate::allocator::page::{
    Abandoned, AbandonedPage, AllFreePage, OwnedAbandonedPage, PageAbandonOutcome,
    PageFreeListOwner, PageOwnerId, Published, Unpublished, bin_from_block_size,
};
#[cfg(debug_assertions)]
use crate::allocator::page_map;
#[cfg(debug_assertions)]
use crate::allocator::ptr::ptr_is_aligned;
use crate::allocator::thread_heap::ThreadHeapLocal;
use crate::internal::alloc_debug_assert;
use crate::internal::bitmap::ClaimDecision;

impl OwnedAbandonedPage<Published> {
    /// Give up the claim on a published abandoned page, first collecting any
    /// remote frees. If that leaves every block free, the page is taken out of
    /// its heap's abandoned set and released instead.
    ///
    /// `current_theap` is the calling thread's heap, for the statistics of a
    /// release.
    pub(super) fn release_claim(
        mut self,
        current_theap: ThreadHeapLocal<'_>,
    ) -> PageAbandonOutcome {
        alloc_debug_assert!(self.held().is_owned());
        alloc_debug_assert!(self.held().is_abandoned());
        #[cfg(debug_assertions)]
        alloc_debug_assert!(current_thread_id() == current_theap.tld().thread_id());
        // SAFETY: the claim keeps the page, and with it its thread-free word,
        // live until the claim is given up below.
        let atomic_tf = unsafe { self.page().thread_free_cell() };
        let mut tf_old = atomic_tf.load_relaxed();
        loop {
            alloc_debug_assert!(tf_old.is_owned());
            // Remote frees that arrived while this thread held the claim:
            // collect them before giving it up, or nobody would.
            while tf_old.head().is_some() {
                let local_free = self.held().local_free();
                let detached = atomic_tf.detach_head();
                #[cfg(rimalloc_model_trace)]
                let collect = crate::allocator::model_trace::CollectStamp::new(self.page());
                // SAFETY: the page's owner just detached this chain from its
                // thread-free word.
                unsafe { self.collect_remote(detached, local_free) };
                #[cfg(rimalloc_model_trace)]
                collect.finish();
                let local_free = self.held().local_free();
                if self.held().free().is_empty() && !local_free.is_empty() {
                    // SAFETY: `local_free` is the page's current, non-empty
                    // local list, and its available list is empty.
                    unsafe { self.transfer_local_to_available(local_free) };
                }
                self = match self.unpublish_if_all_free(Some(current_theap)) {
                    Ok(all_free) => {
                        let destroyed = all_free.release_to_arena(Some(current_theap));
                        let _ = destroyed.page();
                        return PageAbandonOutcome::Destroyed;
                    }
                    Err(page) => page,
                };
                tf_old = atomic_tf.load_relaxed();
            }
            // SAFETY: this thread owns the page until the exchange succeeds.
            match unsafe { AtomicThreadFree::release_ownership(atomic_tf, tf_old) } {
                Ok(()) => {
                    model_event!(Unown, self.page().as_ptr().addr());
                    return PageAbandonOutcome::Abandoned;
                }
                Err(observed) => tf_old = observed,
            }
        }
    }
}

impl ArenaRef {
    /// # Safety
    /// `slice_index` must be within this arena and start a live abandoned page
    /// with a valid atomic thread-free field.
    /// Concurrent page destruction or metadata relocation is excluded; competing
    /// claims may occur only through the atomic ownership protocol.
    pub(super) unsafe fn try_claim_abandoned_at(self, slice_index: usize) -> ClaimDecision {
        alloc_debug_assert!(slice_index < self.slice_count().get() as usize);
        let page_ptr = self.page_at_slice(slice_index);
        // SAFETY: the caller guarantees this projected live page is initialized and
        // abandoned, with atomic ownership available for a competing claim.
        let abandoned = unsafe { AbandonedPage::new_unchecked(page_ptr) };
        // The bitmap search has just cleared this page's bit.
        model_event!(Find, page_ptr.as_ptr().addr());
        if abandoned.try_claim_ownership().is_err() {
            model_event!(Claim, page_ptr.as_ptr().addr(), 0);
            // The search sets the bit again right after this returns.
            model_event!(Rearm, page_ptr.as_ptr().addr());
            ClaimDecision::DeclineAndRestore
        } else {
            model_event!(Claim, page_ptr.as_ptr().addr(), 1);
            ClaimDecision::Claimed
        }
    }
}

impl HeapRef<'_> {
    /// This heap's page table for `arena`, created on first use. The table is
    /// published once, under the heap's lock, and lives as long as the heap.
    pub(super) fn ensure_arena_pages(self, arena: ArenaRef) -> Option<NonNull<ArenaPages>> {
        if let Some(arena_pages) = self.arena_pages(arena) {
            return Some(arena_pages);
        }

        // Holding the lock serializes table allocation and publication.
        let _lock = self.arena_pages_lock().lock();
        if let Some(arena_pages) = self.arena_pages(arena) {
            return Some(arena_pages);
        }

        let arena_pages = if self.is_main() {
            Some(arena.pages_main_ptr())
        } else {
            // SAFETY: lock ownership grants exclusive allocation/publication.
            unsafe { arena.alloc_pages_table() }
        };
        // The release store publishes null or the fully initialized table.
        self.arena_pages_slot(arena.index()).store(
            arena_pages.map_or(ptr::null_mut(), NonNull::as_ptr),
            Ordering::Release,
        );
        if self.is_main() {
            alloc_debug_assert!(arena_pages.is_some());
        }
        arena_pages
    }
}

impl OwnedAbandonedPage<Unpublished> {
    /// Put a claimed page in its heap's abandoned set (map it in its arena's
    /// abandoned bitmap, or link it in the heap's OS-abandoned list, and count
    /// it), then give up the claim.
    ///
    /// `current_theap` is the calling thread's heap, for the statistics.
    pub(crate) fn abandon_to_arena(self, current_theap: ThreadHeapLocal<'_>) -> PageAbandonOutcome {
        let page_ptr = self.held();
        #[cfg(debug_assertions)]
        // SAFETY: the owned abandon witness and caller contract keep this detached, non-all-free
        // page's geometry, page-map entry, ownership, and links live and stable.
        unsafe {
            alloc_debug_assert!(ptr_is_aligned(page_ptr.slice_start(), PAGE_ALIGN));
            alloc_debug_assert!(
                page_map::lookup(page_ptr.start().as_ptr()) == Some(page_ptr.ptr())
            );
            alloc_debug_assert!(page_ptr.is_owned());
            alloc_debug_assert!(page_ptr.is_abandoned());
            alloc_debug_assert!(!page_ptr.all_free());
            alloc_debug_assert!(
                page_ptr.ptr().queue_next().is_none() && page_ptr.ptr().queue_prev().is_none()
            );
        }

        let heap_ptr = page_ptr.heap();
        alloc_debug_assert!(Some(heap_ptr) == current_theap.heap());
        let is_arena = page_ptr.memid().is_arena();
        let is_full = if is_arena { page_ptr.is_full() } else { false };
        if is_arena && !is_full {
            let bin = bin_from_block_size(page_ptr.block_size());
            // SAFETY: the owned page, stable MemId/heap, and claimed state keep its
            // arena range/table membership live for the publication snapshot.
            let Some(membership) = (unsafe { PageArenaMembership::from_page(page_ptr.ptr()) })
            else {
                alloc_debug_assert!(false);
                // Release the claim rather than leak it in a non-asserting build.
                // SAFETY: nothing was published for it, but it is an arena
                // page that is not mapped, which is a valid published state.
                return unsafe { self.assume_published() }.release_claim(current_theap);
            };
            let range = membership.range();
            let slice_index = range.start_usize();
            let arena_pages = membership.arena_pages();
            #[cfg(debug_assertions)]
            {
                let arena = membership.arena();
                let slice_count = range.count_usize();
                alloc_debug_assert!(!page_ptr.is_singleton());
                alloc_debug_assert!(arena.slices_free().all_clear(slice_index, slice_count));
                alloc_debug_assert!(
                    page_ptr.slice_committed().is_some()
                        || arena.slices_committed().all_set(slice_index, slice_count)
                );
                alloc_debug_assert!(arena.slices_dirty().all_set(slice_index, slice_count));
            }

            // SAFETY: the owned page keeps its aligned atomic thread-id field live;
            // this owner publication precedes the arena abandoned bit.
            let atomic_tid = unsafe { page_ptr.ptr().thread_id_cell() };
            atomic_tid.store_owner(PageOwnerId::AbandonedMapped);
            // Recorded before the bit is set, so no `find` can be stamped first.
            model_event!(Map, page_ptr.ptr().as_ptr().addr());
            // SAFETY: validated membership supplies the live per-bin bitmap and
            // in-range start bit; this transition owns its clear-to-set publication.
            let was_clear =
                unsafe { ArenaPages::abandoned_bitmap(arena_pages, bin) }.set_bit(slice_index);
            let _ = was_clear;
            alloc_debug_assert!(was_clear);
            heap_ptr
                .abandoned_count_cell(bin)
                .fetch_add(1, Ordering::Relaxed);
        } else if !is_arena {
            // SAFETY: `heap` owns this live detached non-arena page; tracking
            // every OS-backed abandoned page guarantees `Heap::drop` and
            // `Heap::owns` never miss or leak OS pages.
            unsafe { heap_ptr.push_os_abandoned(page_ptr.ptr()) };
        }
        current_theap.stats().pages_abandoned.increase(1);
        // SAFETY: the page is now counted, and mapped or listed where that
        // applies (a full arena page is neither).
        unsafe { self.assume_published() }.release_claim(current_theap)
    }
}

impl OwnedAbandonedPage<Published> {
    /// [`Self::unpublish`] the page if every one of its blocks is free, giving
    /// the proof a release takes. The claim is returned unchanged otherwise.
    pub(crate) fn unpublish_if_all_free(
        self,
        current_theap: Option<ThreadHeapLocal<'_>>,
    ) -> Result<AllFreePage<'static, Abandoned>, Self> {
        if !self.held().all_free() {
            return Err(self);
        }
        match self.unpublish(current_theap).try_mark_all_free() {
            Ok(all_free) => Ok(all_free),
            // Only the thread that holds the claim changes the count that was
            // just checked.
            Err(_) => crate::internal::assert_fail_impl("page.all_free()", file!(), line!()),
        }
    }

    /// Take a claimed page out of its heap's abandoned set: clear its arena
    /// abandoned bit or unlink it from the heap's OS-abandoned list, and stop
    /// counting it. The claim is kept.
    ///
    /// `current_theap`, when given, is the calling thread's heap, whose
    /// statistics take the change; otherwise the page's heap's do.
    pub(crate) fn unpublish(
        self,
        current_theap: Option<ThreadHeapLocal<'_>>,
    ) -> OwnedAbandonedPage<Unpublished> {
        let page_ptr = self.held();

        #[cfg(debug_assertions)]
        // SAFETY: the owned witness and optional current-thread heap keep page geometry,
        // page-map entry, ownership, and TLD live and stable.
        unsafe {
            alloc_debug_assert!(ptr_is_aligned(page_ptr.slice_start(), PAGE_ALIGN));
            alloc_debug_assert!(
                page_map::lookup(page_ptr.start().as_ptr()) == Some(page_ptr.ptr())
            );
            alloc_debug_assert!(page_ptr.is_owned());
            alloc_debug_assert!(page_ptr.is_abandoned());
            alloc_debug_assert!(
                current_theap.is_none_or(|theap| current_thread_id() == theap.tld().thread_id())
            );
        }

        let heap_ptr = page_ptr.heap();
        let is_arena = page_ptr.memid().is_arena();
        if page_ptr.is_abandoned_mapped() {
            alloc_debug_assert!(is_arena);
            let bin = bin_from_block_size(page_ptr.block_size());
            // SAFETY: claimed page ownership and stable MemId/heap keep its arena
            // range, start bit, and owning table live for removal.
            let Some(membership) = (unsafe { PageArenaMembership::from_page(page_ptr.ptr()) })
            else {
                alloc_debug_assert!(false);
                // SAFETY: nothing could be found to take the page out of.
                return unsafe { self.assume_unpublished() };
            };
            let range = membership.range();
            let slice_index = range.start_usize();
            let arena_pages = membership.arena_pages();
            #[cfg(debug_assertions)]
            {
                let arena = membership.arena();
                let slice_count = range.count_usize();
                alloc_debug_assert!(arena.slices_free().all_clear(slice_index, slice_count));
                alloc_debug_assert!(
                    page_ptr.slice_committed().is_some()
                        || arena.slices_committed().all_set(slice_index, slice_count)
                );
            }
            // SAFETY: validated membership selects the live per-bin abandoned
            // bitmap and in-range start bit, which this owned transition clears once.
            unsafe { ArenaPages::abandoned_bitmap(arena_pages, bin) }.clear_once_set(slice_index);
            // SAFETY: the claimed live page's aligned atomic owner field remains
            // stable; clearing mapped state preserves its abandoned ownership.
            unsafe { page_ptr.clear_abandoned_mapped() };
            model_event!(Unmap, page_ptr.ptr().as_ptr().addr());
            // Decremented after the bitmap removal above.
            heap_ptr
                .abandoned_count_cell(bin)
                .fetch_sub(1, Ordering::Relaxed);
        } else if !is_arena {
            // SAFETY: `heap` owns this live claimed non-arena page; the helper
            // serializes removal from its OS-abandoned list before claim release.
            unsafe { heap_ptr.remove_os_abandoned(page_ptr.ptr()) };
        }

        if let Some(current_theap) = current_theap {
            current_theap.stats().pages_abandoned.decrease(1);
        } else {
            // Without a current local owner, the heap's shared counter.
            heap_ptr.stats().pages_abandoned.decrease(1);
        }
        // SAFETY: the page is no longer mapped, listed or counted.
        unsafe { self.assume_unpublished() }
    }
}
