//! Heap-owned page teardown and local page-ownership queries.

use super::*;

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
unsafe fn mi_page_unguard_remaining_blocks(page: *mut mi_page_t) {
    if crate::internal::MI_GUARDED == 0 {
        return;
    }
    // SAFETY: the caller owns the live page; the range is the part of its block
    // area that was ever handed out, all of it mapped.
    unsafe {
        if (*page).used == 0
            || (*page).memid.is_pinned
            || !crate::internal::mi_page_has_interior_pointers(page)
        {
            return;
        }
        let block_size = crate::internal::mi_page_block_size(page);
        if block_size <= crate::internal::_mi_os_page_size_typed().get() {
            return;
        }
        let handed_out = block_size * usize::from((*page).capacity);
        crate::os::_mi_os_unprotect(crate::internal::mi_page_start(page).cast(), handed_out);
    }
}

/// Releases one page of a heap that is being destroyed, whatever blocks are
/// still allocated in it.
///
/// # Safety
/// `page_ptr` must be a live page of a heap in its exclusive destroy epoch: no
/// allocation, queue or list relink, heap reassignment, competing teardown, or
/// free of one of the heap's blocks may overlap this call. A remote free that
/// published before the epoch began is collected here.
unsafe fn mi_heap_destroy_page(page_ptr: PagePtr) {
    let page = page_ptr.as_ptr();
    let current_theap = ptr::null_mut::<mi_theap_t>();
    // SAFETY: the destroy epoch keeps this page's initialized owner state stable for
    // classification before any queue/list mutation.
    let is_abandoned = unsafe { mi_page_is_abandoned(page) };
    let owned = if is_abandoned {
        // Pages detached during `mi_heap_free_theaps` arrive pre-claimed
        // (`mi_page_is_owned(page)`) so no concurrent remote `mi_free` can
        // mutate `arena_pages` or `os_abandoned_pages` across the handoff.
        // Previously abandoned pages acquire that ownership claim here.
        let owned = if unsafe { mi_page_is_owned(page) } {
            unsafe { crate::allocator::raw_bridge::assume_owned_abandoned_page(page_ptr) }
        } else {
            let abandoned =
                unsafe { crate::allocator::raw_bridge::assume_abandoned_page(page_ptr) };
            let Ok(owned) = abandoned.try_claim_ownership() else {
                crate::internal::mi_assert_internal!(false);
                return;
            };
            owned
        };
        // SAFETY: the claimed page retains stable heap/MemId/list state; null
        // current thread heap selects atomic source stats while abandoned
        // publication is removed. Clear any stale `page->theap` hint before
        // freeing.
        unsafe {
            _mi_arenas_page_unabandon_internal(&owned, None);
            (*page).theap = ptr::null_mut();
        }
        owned
    } else {
        // SAFETY: the live page's initialized thread-free atomic remains stable under exclusive
        // heap deletion; this RMW must acquire its owner bit before any metadata mutation.
        let atomic = unsafe { page_ptr.thread_free_cell() };
        // SAFETY: `atomic` is the matching live thread-free field. This idempotent fetch-or retains
        // an existing local owner bit or sets it; exclusive heap deletion excludes a competing
        // owner transition while protocol remote-head publication remains permitted.
        let _ = unsafe { atomic.claim_acq_rel() };
        // SAFETY: the active owner bit plus exclusive heap deletion authorizes detaching the live
        // page's queue links and publishing its abandoned thread-heap state.
        unsafe {
            page_ptr.set_queue_next(None);
            page_ptr.set_queue_prev(None);
            mi_page_set_theap(page, ptr::null_mut());
            crate::allocator::raw_bridge::assume_owned_abandoned_page(page_ptr)
        }
    };
    // SAFETY: drain remote frees published before the epoch under the claimed abandoned
    // witness, so the page's free lists are consistent when it is released.
    unsafe { crate::allocator::page::collect_page_free_lists_abandoned(&owned, false) };
    // SAFETY: the abandoned branch claimed ownership before typed unabandon, while the local branch
    // idempotently set the owner bit before detaching and marking the page abandoned.
    crate::internal::mi_assert_internal!(unsafe { mi_page_is_abandoned(page) });
    // SAFETY: exclusive deletion keeps the initialized atomic owner bit set after either transition.
    crate::internal::mi_assert_internal!(unsafe { mi_page_is_owned(page) });

    // SAFETY: claimed ownership keeps the used count stable. Whatever is still allocated is
    // released with the page, so the count is reset first; the detached, abandoned, owned page
    // then goes through the null current-thread release path.
    unsafe {
        mi_page_unguard_remaining_blocks(page);
        crate::allocator::page::mi_page_set_used_count(
            page,
            crate::core_types::UsedBlockCount::new(0),
        );
        _mi_arenas_page_free(page, current_theap);
    }
}

/// # Safety
/// Bitmap traversal callback of [`mi_heap_destroy_pages`]: `slice_index` must be the start of a
/// live page of the heap being destroyed, in `arena`.
unsafe extern "C" fn mi_heap_destroy_page_at(
    slice_index: usize,
    _slice_count: usize,
    arena: *mut mi_arena_t,
    _arg: *mut c_void,
) -> bool {
    let Some(arena) = ArenaPtr::new(arena) else {
        crate::internal::mi_assert_internal!(false);
        return false;
    };
    // SAFETY: bitmap traversal keeps the registered arena and page metadata live, and the index
    // identifies an initialized page start of the heap in its exclusive destroy epoch.
    unsafe { mi_heap_destroy_page(mi_arena_page_at_slice(arena, SliceIndex::new(slice_index))) };
    true
}

/// Releases every page of `heap`: those in its arenas, then its OS-backed abandoned ones.
///
/// # Safety
/// `heap` must be live in its exclusive destroy epoch (see [`mi_heap_destroy_page`]), with all of
/// its thread heaps already freed and its arena-page tables, OS-abandoned list, and page backing
/// live for this synchronous traversal.
unsafe fn mi_heap_destroy_pages(heap: OwnedHeap) {
    let heap_ptr = heap.ptr();
    let borrowed_heap = unsafe { BorrowedHeap::new_unchecked(heap_ptr) };
    let heap = heap_ptr.as_ptr();
    let mut visit_arena = |arena| {
        // SAFETY: the destroy epoch keeps this registered arena and the heap's published table
        // for it live; the page bitmap is traversed synchronously.
        let arena_pages = unsafe { mi_heap_arena_pages(borrowed_heap, arena) };
        if !arena_pages.is_null() {
            unsafe {
                mi_bitmap_forall_set_typed(
                    (*arena_pages).pages,
                    mi_heap_destroy_page_at,
                    Some(arena),
                    ptr::null_mut(),
                )
            };
        }
        true
    };
    // SAFETY: the heap's live stable subprocess registry bounds arena enumeration.
    unsafe {
        mi_forall_arenas(
            borrowed_heap,
            crate::core_types::ThreadSeq::new(0),
            &mut visit_arena,
        );
    }

    // SAFETY: the destroy epoch excludes every other user of the list, so the snapshot taken
    // under its lock stays the list; each page's link is read before the page is released.
    let mut page = unsafe { super::os_abandoned::first_snapshot(heap_ptr) };
    while let Some(current) = page {
        page = unsafe { super::os_abandoned::page_next(current) };
        unsafe { mi_heap_destroy_page(current) };
    }

    if MI_DEBUG > 1 {
        for i in 0..MI_ARENA_BIN_COUNT {
            let Some(arena_idx) = ArenaIndex::from_usize(i) else {
                crate::internal::mi_assert_internal!(false);
                continue;
            };
            let arena_pages =
                unsafe { mi_heap_arena_page_cell(borrowed_heap, arena_idx).load_acquire() };
            if !arena_pages.is_null() {
                crate::internal::mi_assert_internal!(unsafe {
                    mi_bitmap_is_all_clear((*arena_pages).pages)
                });
            }
        }
        crate::internal::mi_assert_internal!(unsafe { super::os_abandoned::is_empty(heap_ptr) });
        for i in 0..MI_BIN_COUNT {
            let Some(bin) = crate::core_types::Bin::new(i as u16) else {
                crate::internal::mi_assert_internal!(false);
                continue;
            };
            crate::internal::mi_assert_internal!(unsafe {
                mi_heap_abandoned_count(heap, bin).load_relaxed() == 0
            });
        }
    }
}

#[inline(never)]
pub(crate) unsafe extern "C" fn _mi_heap_destroy_pages(heap_from: *mut mi_heap_t) {
    if unsafe { _mi_is_heap_main(heap_from) } {
        return;
    }
    let Some(heap_from) = HeapPtr::new(heap_from) else {
        crate::internal::mi_assert_internal!(false);
        return;
    };
    let Some(heap_from) = (unsafe { OwnedHeap::new(heap_from) }) else {
        return;
    };
    unsafe { mi_heap_destroy_pages(heap_from) };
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
pub(crate) unsafe fn _mi_heap_contains_page_local(
    heap: BorrowedHeap,
    target_page: PagePtr,
) -> bool {
    let target_addr = target_page.as_ptr() as usize;
    let heap_ptr = heap.ptr();
    let heap_raw = heap_ptr.as_ptr();

    // 1. Check all arena-backed pages registered to this heap via its per-arena
    // bitmaps (atomic reads; never touches `target_page`).
    let mut found = false;
    let mut check_arena = |arena: ArenaPtr| {
        // SAFETY: `heap` and every registered arena remain live for this lookup.
        let arena_pages = unsafe { mi_heap_arena_pages(heap, arena) };
        if arena_pages.is_null() {
            return true;
        }
        let arena_raw = arena.as_ptr().cast::<MiArenaPrefix>();
        // SAFETY: registered arena geometry (`slice_count`, `pages_meta`, start)
        // is immutable after registration.
        let (slice_count, base, stride) = unsafe {
            let slice_count = (*arena_raw).slice_count;
            let pages_meta = (*arena_raw).pages_meta;
            if !pages_meta.is_null() {
                (slice_count, pages_meta as usize, size_of::<mi_page_t>())
            } else {
                (
                    slice_count,
                    mi_arena_start(arena).as_ptr() as usize,
                    MI_ARENA_SLICE_SIZE,
                )
            }
        };
        if let Some(offset) = target_addr.checked_sub(base)
            && offset.is_multiple_of(stride)
        {
            let slice_index = offset / stride;
            if slice_index < slice_count
                // SAFETY: `arena_pages.pages` covers `0..slice_count` and uses atomic loads.
                && unsafe { mi_bitmap_is_set((*arena_pages).pages, slice_index) }
            {
                found = true;
                return false;
            }
        }
        true
    };
    // SAFETY: `heap` is live and its subprocess arena registry stays live for the scan.
    unsafe {
        mi_forall_arenas(
            heap,
            crate::core_types::ThreadSeq::new(0),
            &mut check_arena,
        );
    }
    if found {
        return true;
    }

    // 2. Check active (potentially OS-backed) pages on the calling thread's
    // local thread heap for `heap` without initializing a new thread heap.
    // SAFETY: reading thread-initialization state and peeking the current
    // thread's own `theap` for `heap` is exclusively thread-local.
    if unsafe { crate::allocator::init::_mi_thread_is_initialized() } {
        let theap = unsafe { crate::allocator::init::_mi_heap_theap_peek(heap_raw) };
        if unsafe { crate::internal::mi_theap_is_initialized(theap) && (*theap).page_count > 0 } {
            let target_raw = target_page.as_ptr();
            for bin in 0..MI_BIN_COUNT {
                // SAFETY: `theap` is exclusively owned by the calling thread,
                // so every page on its queues is live and cannot be unmapped
                // concurrently.
                let mut cur = unsafe { (*theap).pages[bin].first };
                while !cur.is_null() {
                    if ptr::eq(cur, target_raw) {
                        return true;
                    }
                    cur = unsafe { (*cur).next };
                }
            }
        }
    }

    // 3. Check abandoned OS-backed pages under `heap`'s OS-abandoned lock.
    // SAFETY: `heap_ptr` is live and `os_abandoned::contains` holds the list lock
    // while comparing pointer identities without dereferencing `target_page`.
    unsafe { super::os_abandoned::contains(heap_ptr, target_page) }
}
