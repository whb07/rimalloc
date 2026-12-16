//! Heap-owned page teardown and local page-ownership queries.

use core::mem::size_of;
use core::ptr;

use super::geometry::{arena_page_at_slice, heap_arena_pages};
use super::{ArenaRingIter, arenas_free_page, arenas_reclaim_abandoned_page};
use crate::internal::DEBUG_MODE;
use crate::internal::bitmap::Bitmap;
use crate::types::{ArenaIndex, BIN_COUNT, HeapPtr, OwnedHeap, Page, PagePtr};

/// Makes a page's blocks writable again before it is released with blocks
/// still allocated in it.
///
/// A guarded block keeps its last OS page protected until it is freed. Blocks
/// destroyed with their heap are never freed, and the arena hands the page's
/// memory to the next allocation as it is.
///
/// # Safety
/// `page` must be a live page whose metadata and block area the caller
/// exclusively owns.
unsafe fn unguard_remaining_page_blocks(page_ptr: PagePtr) {
    if !crate::internal::GUARDED_MODE {
        return;
    }
    let page = page_ptr.as_ptr();
    // SAFETY: the caller owns the live page; the range is the part of its block
    // area that was ever handed out, all of it mapped.
    unsafe {
        if (*page).used == 0 || (*page).memid.is_pinned() || !page_ptr.has_interior_pointers() {
            return;
        }
        let block_size = page_ptr.block_size().get();
        if block_size <= crate::allocator::os::os_page_size_typed().get() {
            return;
        }
        let handed_out = block_size * usize::from((*page).capacity);
        crate::allocator::os::os_unprotect(page_ptr.start().as_ptr(), handed_out);
    }
}

/// Releases one page of a heap that is being destroyed, whatever blocks are
/// still allocated in it.
///
/// # Safety
/// `page_ptr` must be a live page of a heap in a quiescent, exclusive destroy
/// epoch: all prior allocations, frees, claims, and block reads/writes on this
/// heap must happen-before the epoch begins, and no allocation, claim, queue or
/// list relink, heap reassignment, competing teardown, block read/write, or
/// local or remote free of one of the heap's blocks may overlap this call. A
/// remote free that published before the epoch began is collected here.
unsafe fn destroy_heap_page(page_ptr: PagePtr) {
    let page = page_ptr.as_ptr();
    // SAFETY: the destroy epoch keeps this page's initialized owner state stable for
    // classification before any queue/list mutation.
    let is_abandoned = unsafe { page_ptr.is_abandoned() };
    let owned = if is_abandoned {
        // Pages detached during `drain_heap_theaps` arrive pre-claimed
        // (`page_ptr.is_owned()`) so no concurrent remote `free` can
        // mutate `arena_pages` or `os_abandoned_pages` across the handoff.
        // Previously abandoned pages acquire that ownership claim here.
        let owned = if unsafe { page_ptr.is_owned() } {
            unsafe { crate::types::OwnedAbandonedPage::new_unchecked(page_ptr) }
        } else {
            let abandoned = unsafe { crate::types::AbandonedPage::new_unchecked(page_ptr) };
            let Ok(owned) = abandoned.try_claim_ownership() else {
                crate::internal::alloc_debug_assert!(false);
                return;
            };
            owned
        };
        // SAFETY: the claimed page retains stable heap/MemId/list state; null
        // current thread heap selects atomic source stats while abandoned
        // publication is removed. Clear any stale `page->theap` hint before
        // freeing.
        unsafe {
            arenas_reclaim_abandoned_page(&owned, None);
            (*page).theap = ptr::null_mut();
        }
        owned
    } else {
        // SAFETY: the live page's initialized thread-free atomic remains stable under exclusive
        // heap deletion; this RMW must acquire its owner bit before any metadata mutation.
        let atomic = unsafe { page_ptr.thread_free_cell() };
        // SAFETY: `atomic` is the matching live thread-free field. This idempotent fetch-or retains
        // an existing local owner bit or sets it; quiescent exclusive heap destruction excludes any
        // competing thread-free transition.
        let _ = atomic.claim_ownership();
        // SAFETY: the active owner bit plus exclusive heap deletion authorizes detaching the live
        // page's queue links and publishing its abandoned thread-heap state.
        unsafe {
            page_ptr.set_queue_next(None);
            page_ptr.set_queue_prev(None);
            page_ptr.set_theap(None);
            crate::types::OwnedAbandonedPage::new_unchecked(page_ptr)
        }
    };
    // SAFETY: drain remote frees published before the epoch under the claimed abandoned
    // witness, so the page's free lists are consistent when it is released.
    unsafe { crate::allocator::page::collect_page_free_lists_abandoned(&owned, false) };
    // SAFETY: the abandoned branch claimed ownership before typed unabandon, while the local branch
    // idempotently set the owner bit before detaching and marking the page abandoned.
    crate::internal::alloc_debug_assert!(unsafe { page_ptr.is_abandoned() });
    // SAFETY: exclusive deletion keeps the initialized atomic owner bit set after either transition.
    crate::internal::alloc_debug_assert!(unsafe { page_ptr.is_owned() });

    // SAFETY: claimed ownership keeps the used count stable. Whatever is still allocated is
    // released with the page, so the count is reset first; the detached, abandoned, owned page
    // then goes through the null current-thread release path.
    unsafe {
        unguard_remaining_page_blocks(page_ptr);
        page_ptr.set_used(crate::types::UsedBlockCount::new(0));
        let abandoned = crate::types::AbandonedPage::new_unchecked(owned.page());
        let all_free = crate::types::AllFreePage::from_abandoned_unchecked(abandoned);
        let destroyed = arenas_free_page(all_free, None);
        let _ = destroyed.page();
    }
}

/// Releases every page of `heap`: those in its arenas, then its OS-backed abandoned ones.
///
/// # Safety
/// `heap` must be live in a quiescent, exclusive destroy epoch (see
/// [`destroy_heap_page`]), with all prior operations and block reads/writes
/// synchronized before the epoch, all thread heaps already detached and freed,
/// no overlapping allocation, claim, local or remote free, or block access, and
/// its arena-page tables, OS-abandoned list, and page backing live for this
/// synchronous traversal.
#[inline(never)]
pub(crate) unsafe fn destroy_heap_pages(heap: &OwnedHeap) {
    let heap_ptr = heap.ptr();
    for arena in unsafe { ArenaRingIter::for_heap(heap_ptr, 0) } {
        // SAFETY: the destroy epoch keeps this registered arena and the heap's published table
        // for it live; the page bitmap is traversed synchronously.
        if let Some(arena_pages) = unsafe { heap_arena_pages(heap_ptr, arena) } {
            let pages = unsafe { Bitmap::from_raw((*arena_pages.as_ptr()).pages) };
            let _ = pages.for_each_set(|slice_index| {
                // SAFETY: bitmap traversal keeps the registered arena and page metadata live, and
                // the index identifies an initialized page start of the heap in its exclusive
                // destroy epoch.
                unsafe { destroy_heap_page(arena_page_at_slice(arena, slice_index)) };
                core::ops::ControlFlow::Continue(())
            });
        }
    }

    // SAFETY: the destroy epoch excludes every other user of the list, so the snapshot taken
    // under its lock stays the list; `iter_snapshot` reads each page's next link before yielding.
    for current in unsafe { super::os_abandoned::iter_snapshot(heap_ptr) } {
        unsafe { destroy_heap_page(current) };
    }

    if DEBUG_MODE {
        for arena_idx in ArenaIndex::iter_up_to(crate::types::MAX_ARENAS) {
            let arena_pages = unsafe {
                heap_ptr
                    .arena_pages_slot(arena_idx)
                    .load(core::sync::atomic::Ordering::Acquire)
            };
            if !arena_pages.is_null() {
                crate::internal::alloc_debug_assert!(unsafe {
                    Bitmap::from_raw((*arena_pages).pages).is_all_clear()
                });
            }
        }
        crate::internal::alloc_debug_assert!(unsafe { super::os_abandoned::is_empty(heap_ptr) });
        for i in 0..BIN_COUNT {
            let Some(bin) = crate::types::Bin::new(i as u16) else {
                crate::internal::alloc_debug_assert!(false);
                continue;
            };
            crate::internal::alloc_debug_assert!(unsafe {
                heap_ptr
                    .abandoned_count_cell(bin)
                    .load(core::sync::atomic::Ordering::Relaxed)
                    == 0
            });
        }
    }
}

/// Checks whether `target_page` belongs to `heap` without ever dereferencing
/// `target_page`.
///
/// This makes ownership queries immune to concurrent unmapping or reuse of
/// foreign pages returned by a lockless page-map lookup.
///
/// # Safety
/// `heap` must be a live initialized heap whose active thread heap (if any) is
/// exclusively owned by the calling thread (as guaranteed by Rust's `!Send`/
/// `!Sync` `Heap`), and process teardown must not race this call. `target_page`
/// is used solely as an address identity and is never dereferenced.
pub(crate) unsafe fn heap_contains_page_local(heap_ptr: HeapPtr, target_page: PagePtr) -> bool {
    let target_addr = target_page.as_ptr() as usize;

    // 1. Check all arena-backed pages registered to this heap via its per-arena
    // bitmaps (atomic reads; never touches `target_page`).
    for arena in unsafe { ArenaRingIter::for_heap(heap_ptr, 0) } {
        // SAFETY: `heap` and every registered arena remain live for this lookup.
        let Some(arena_pages) = (unsafe { heap_arena_pages(heap_ptr, arena) }) else {
            continue;
        };
        let arena_raw = arena.as_ptr();
        // SAFETY: registered arena geometry (`slice_count`, `pages_meta`)
        // is immutable after registration and `pages_meta` is non-null.
        let (slice_count, base) =
            unsafe { ((*arena_raw).slice_count, (*arena_raw).pages_meta as usize) };
        if let Some(offset) = target_addr.checked_sub(base)
            && offset.is_multiple_of(size_of::<Page>())
        {
            let slice_index = offset / size_of::<Page>();
            if slice_index < slice_count
                // SAFETY: `arena_pages.pages` covers `0..slice_count` and uses atomic loads.
                && unsafe { Bitmap::from_raw((*arena_pages.as_ptr()).pages) }.is_set(slice_index)
            {
                return true;
            }
        }
    }

    // 2. Check active (potentially OS-backed) pages on the calling thread's
    // local thread heap for `heap` without initializing a new thread heap.
    // SAFETY: reading thread-initialization state and peeking the current
    // thread's own `theap` for `heap` is exclusively thread-local.
    if unsafe { crate::allocator::init::thread_is_initialized() }
        && let Some(theap) = unsafe { crate::allocator::init::heap_theap_peek(heap_ptr) }
        && unsafe { theap.is_initialized() && (*theap.as_ptr()).page_count > 0 }
    {
        for bin in 0..BIN_COUNT {
            // SAFETY: `theap` is exclusively owned by the calling thread,
            // so every page on its queues is live and cannot be unmapped
            // concurrently.
            let queue = unsafe { theap.page_queue(crate::types::Bin::new_unchecked(bin as u16)) };
            if unsafe { queue.iter() }.any(|page| page == target_page) {
                return true;
            }
        }
    }

    // 3. Check abandoned OS-backed pages under `heap`'s OS-abandoned lock.
    // SAFETY: `heap_ptr` is live and `os_abandoned::contains` holds the list lock
    // while comparing pointer identities without dereferencing `target_page`.
    unsafe { super::os_abandoned::contains(heap_ptr, target_page) }
}
