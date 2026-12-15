//! Page free-list extension (sequential and secure randomized) and on-demand
//! slice commitment.

use core::ffi::c_void;
use core::mem::size_of;
use core::ptr;

use crate::allocator::os::{_mi_os_commit, _mi_os_page_size_typed};
use crate::allocator::thread_heap::_mi_theap_random_next;
use crate::allocator::tracking::{
    MI_TRACK_ENABLED, mi_track_mem_noaccess, mi_track_mem_undefined,
};
use crate::internal::{_mi_align_up, MI_SECURE};
use crate::types::{
    Block, MI_PAGE_MIN_COMMIT_SIZE, MI_STAT, Page, PageBlockLayout, PageBlockRange, PagePtr,
    ThreadHeap,
};

use super::{
    MI_MAX_SLICE_SHIFT, MI_MIN_SLICES, mi_page_set_slice_committed, mi_page_slice_committed,
    mi_page_slice_offset_of, mi_page_slice_start,
};

#[inline]
/// # Safety
/// `theap` must remain the live current-thread owner of `page`, with exclusive mutation of its
/// random state, local page free lists, capacity, and statistics; protocol atomic remote-free
/// publication is permitted. `page` must be live and initialized with stable encoded-list keys and
/// backing geometry. `block_range` must be a nonempty range for that same page, containing distinct
/// aligned block headers in writable committed backing, and extending current capacity without
/// exceeding reserved blocks. Existing local/free heads and link words must remain stable except
/// for this publication epoch, and tracking state must permit the balanced link accesses.
unsafe fn mi_page_free_list_extend_secure_typed(
    theap: crate::types::ThreadHeapLocal,
    page: crate::types::PagePtr,
    block_range: PageBlockRange,
) {
    let theap = theap.ptr().as_ptr();
    let bsize = block_range.block_size().get();
    let extend = block_range.block_count();
    #[cfg(feature = "bench-diagnostics")]
    crate::allocator::bench_diagnostics::free_list_extend(block_range.block_count());
    if !MI_SECURE {
        // SAFETY: the caller exclusively stabilizes the initialized available-list head. Keeping
        // this read in the assertion operand preserves assertion-only evaluation and read order.
        crate::internal::mi_assert_internal!(unsafe { page.free().is_empty() });
        // SAFETY: the same live page's local-list head remains stable and is read only after the
        // available-list assertion, exactly as required by the secure builder preflight.
        crate::internal::mi_assert_internal!(unsafe { page.local_free().is_empty() });
    }
    // SAFETY: the caller keeps the live initialized page counts stable through partition setup.
    let capacity = unsafe { page.capacity() };
    // SAFETY: the same stable count snapshot permits the assertion-only reserved read after
    // capacity; the caller guarantees the extension stays within the page's reserved range.
    crate::internal::mi_assert_internal!(
        capacity.as_usize() + extend <= unsafe { page.reserved().as_usize() }
    );
    let mut shift = MI_MAX_SLICE_SHIFT;
    while (extend >> shift) == 0 {
        shift -= 1;
    }
    let slice_count = 1usize << shift;
    let slice_extend = extend / slice_count;
    crate::internal::mi_assert_internal!(slice_extend >= 1);

    let mut blocks = [ptr::null_mut::<Block>(); 1 << MI_MAX_SLICE_SHIFT];
    let mut counts = [0usize; 1 << MI_MAX_SLICE_SHIFT];
    let head_step = slice_extend * bsize;
    let mut head = block_range.first().as_ptr();
    for i in 0..slice_count {
        blocks[i] = head;
        counts[i] = slice_extend;
        // SAFETY: the prevalidated range contains `extend` blocks, and
        // `slice_count * slice_extend <= extend`, so each recurrence stays
        // within or one-past the live backing block interval.
        head = unsafe { head.cast::<u8>().add(head_step).cast::<Block>() };
    }
    counts[slice_count - 1] += extend % slice_count;

    // SAFETY: the caller exclusively owns the live current-thread heap's random state; this is the
    // algorithm's single random-state read/mutation after partition construction.
    let r = unsafe { _mi_theap_random_next(theap) };
    let mut current = r % slice_count;
    counts[current] -= 1;
    let free_start = blocks[current];

    let mut rnd = crate::internal::random::shuffle(r | 1);
    for i in 1..extend {
        let round = i % size_of::<usize>();
        if round == 0 {
            rnd = crate::internal::random::shuffle(rnd);
        }
        let mut next = (rnd >> (8 * round)) & (slice_count - 1);
        while counts[next] == 0 {
            next += 1;
            if next == slice_count {
                next = 0;
            }
        }
        counts[next] -= 1;
        let block = blocks[current];
        // SAFETY: `block` is this partition's current in-range block and its remaining count proves
        // advancing by one stable block size stays within or one-past `block_range`.
        blocks[current] = unsafe { block.cast::<u8>().add(bsize).cast::<Block>() };
        // SAFETY: `block` is nonnull, aligned, and writable in the caller-provided committed range;
        // `blocks[next]` is the next same-page partition head. Exclusive list mutation, stable page
        // keys, and tracking access permit this one encoded-link publication.
        unsafe {
            crate::types::BlockPtr::new_unchecked(block)
                .set_next(page, crate::types::BlockPtr::new(blocks[next]));
        }
        current = next;
    }
    // SAFETY: the selected terminal partition retains a nonnull in-range block after the loop.
    // Materialize it before the intentionally late read of the prior page head.
    let tail = unsafe { crate::types::BlockPtr::new_unchecked(blocks[current]) };
    // SAFETY: the caller keeps the initialized prior available-list head stable until the new
    // terminal link is installed; this remains the algorithm's late `page.free` read.
    let prior_head = unsafe { page.free().head() };
    // SAFETY: `tail` is writable committed same-page backing, `prior_head` is null or in the same
    // encoded-list domain, and exclusive mutation plus stable keys permit terminal link publication.
    unsafe { tail.set_next(page, prior_head) };
    // SAFETY: `free_start` was selected from the first nonempty partition and is nonnull, aligned,
    // and linked through `tail`; publish the new page head only after every link is initialized.
    unsafe {
        page.set_free(crate::types::AvailableFreeList::from_head(
            crate::types::BlockPtr::new_unchecked(free_start),
        ));
    }
}

#[inline(never)]
/// # Safety
/// `page` must be live and initialized, locally owned for exclusive free-list mutation, and have
/// stable encoded-list keys and backing geometry; protocol atomic remote-free publication is
/// permitted. `block_range` must be a nonempty range for that same page, containing distinct
/// aligned block headers in writable committed backing and extending current capacity without
/// exceeding reserved blocks. Existing local/free heads and link words must remain stable except
/// for this publication epoch, and tracking state must permit the balanced link accesses.
unsafe fn mi_page_free_list_extend_typed(
    page: crate::types::PagePtr,
    block_range: PageBlockRange,
) {
    #[cfg(feature = "bench-diagnostics")]
    crate::allocator::bench_diagnostics::free_list_extend(block_range.block_count());
    if !MI_SECURE {
        // SAFETY: the caller exclusively stabilizes the initialized available-list head. Keeping
        // this read in the assertion operand preserves assertion-only evaluation and read order.
        crate::internal::mi_assert_internal!(unsafe { page.free().is_empty() });
        // SAFETY: the same live page's local-list head remains stable and is read only after the
        // available-list assertion, exactly as required by the sequential builder preflight.
        crate::internal::mi_assert_internal!(unsafe { page.local_free().is_empty() });
    }
    let start = block_range.first();
    let last = block_range.last();
    let mut blocks = block_range.iter_blocks();
    if let Some(mut prev) = blocks.next() {
        for next in blocks {
            // SAFETY: `prev` and `next` are distinct aligned blocks in the
            // caller-provided committed same-page range.
            unsafe { prev.set_next(page, Some(next)) };
            prev = next;
        }
    }
    // SAFETY: the caller keeps the initialized prior available-list head stable until the new
    // terminal link is installed; this remains the algorithm's intentionally late head read.
    let prior_head = unsafe { page.free().head() };
    // SAFETY: `last` is the writable final block in the committed same-page range, and `prior_head`
    // is null or in the same encoded-list domain. Publish the terminal link before the page head.
    unsafe { last.set_next(page, prior_head) };
    // SAFETY: `start` is nonnull and now heads the completely initialized sequential chain; the
    // caller exclusively owns the live page's available-head publication.
    unsafe {
        page.set_free(crate::types::AvailableFreeList::from_head(start));
    }
}

/// # Safety
/// `theap` and `page` must be nonnull and live, with `theap` the current-thread owner of the
/// initialized page. The caller must exclusively own local free-list, capacity, commitment,
/// statistics, and, when selected, secure-builder heap random-state mutation while keeping page
/// geometry, encoded keys, backing, and the heap/page association stable; protocol atomic
/// remote-free publication is permitted. OS configuration and current-subprocess commit accounting
/// must be initialized and remain stable and live through extension. Any primitive commit callback
/// and opaque argument reached by extension must remain valid for synchronous invocation, must not
/// incompatibly reenter this heap's local extension state, and must not unwind. Tracking must permit
/// balanced access to newly linked blocks followed by final undefined/no-access restoration over
/// the complete reserved [`PageBlockLayout::area`].
#[inline(never)]
pub(super) unsafe fn mi_page_extend_free(theap: *mut ThreadHeap, page: *mut Page) -> bool {
    // SAFETY: the caller supplies the matching live current-thread heap/page pair, exclusive local
    // extension ownership, stable backing/keys, valid commit callbacks, and balanced tracking.
    unsafe {
        let theap = crate::types::ThreadHeapLocal::new_unchecked(
            crate::types::ThreadHeapPtr::new_unchecked(theap),
        );
        mi_page_extend_free_typed(theap, PagePtr::new_unchecked(page))
    }
}

#[inline]
/// # Safety
/// `theap` must remain the live current-thread owner of `page_ptr`. The page must be initialized
/// with stable block geometry, encoded-list keys, backing, and
/// `used <= capacity <= reserved`. The caller must exclusively own its local free-list, capacity,
/// commitment, heap statistics, and, when selected, secure-builder heap random-state mutation;
/// protocol atomic remote-free publication is permitted. The not-yet-capacity block interval must
/// be writable if already committed or suitable for the page-covering OS commit operation. OS
/// configuration and current-subprocess commit accounting must be initialized and remain stable
/// and live through extension. Any primitive commit callback and opaque argument must remain valid
/// for synchronous invocation, must not incompatibly reenter this heap's local extension state,
/// and must not unwind. Tracking must permit link initialization in the new range followed by
/// undefined/no-access restoration over the complete reserved [`PageBlockLayout::area`].
unsafe fn mi_page_extend_free_typed(
    theap: crate::types::ThreadHeapLocal,
    page_ptr: PagePtr,
) -> bool {
    let theap_local = theap;
    let theap = theap.ptr().as_ptr();
    let page = page_ptr.as_ptr();
    if !MI_SECURE {
        // SAFETY: the caller exclusively owns the live page's initialized available-list head. This
        // remains the first list read before the assertion and local-list check.
        let free_empty = unsafe { page_ptr.free().is_empty() };
        crate::internal::mi_assert!(free_empty);
        // SAFETY: the same page's initialized local-list head remains stable. Keeping this read in
        // the assertion operand preserves its original assertion-only evaluation.
        crate::internal::mi_assert!(unsafe { page_ptr.local_free().is_empty() });
        if !free_empty {
            return true;
        }
    }
    // SAFETY: the caller keeps the page's initialized capacity stable for this first count read.
    let capacity = unsafe { page_ptr.capacity() };
    // SAFETY: the initialized reserved count remains stable and is read after capacity exactly as
    // required by the extension policy.
    let reserved = unsafe { page_ptr.reserved() };
    // SAFETY: the initialized nonzero block size remains stable and is read after both counts.
    let block_size = unsafe { page_ptr.block_size() };
    if capacity.get() >= reserved.get() {
        return true;
    }

    let bsize = block_size.get();
    let Some(extend) =
        crate::allocator::policy::CompatPolicy::page_extend_count(block_size, capacity, reserved)
    else {
        return true;
    };
    let extend = usize::from(extend.get());

    crate::internal::mi_assert_internal!(extend > 0);
    crate::internal::mi_assert_internal!(extend + capacity.as_usize() <= reserved.as_usize());
    crate::internal::mi_assert_internal!(u16::try_from(extend).is_ok());

    // SAFETY: the caller keeps the initialized page start/block-size/reserved geometry and backing
    // stable; `block_size` is the value snapshotted from this same page.
    let Some(block_layout) = (unsafe { PageBlockLayout::from_page(page_ptr, block_size) }) else {
        crate::internal::mi_assert_internal!(false);
        return false;
    };
    let Some(block_range) = block_layout.nonempty_range(capacity.as_usize(), extend) else {
        crate::internal::mi_assert_internal!(false);
        return false;
    };
    let track_area = if MI_TRACK_ENABLED {
        Some(block_layout.area())
    } else {
        None
    };

    // SAFETY: the caller keeps this live page's initialized committed boundary stable for this
    // first read, before any possible commit or boundary publication.
    if let Some(committed) = unsafe { mi_page_slice_committed(page) } {
        let needed_size = (capacity.as_usize() + extend) * bsize;
        // SAFETY: the page-slice start and stable geometry place `needed_size` within this page's
        // allocation; this computes the same page-relative extent used by the commit policy.
        let needed_commit = _mi_align_up(
            unsafe { mi_page_slice_offset_of(page, needed_size) },
            MI_PAGE_MIN_COMMIT_SIZE,
        );
        if needed_commit > committed.get() {
            // SAFETY: initialized OS configuration remains stable through this assertion-only page
            // size read.
            crate::internal::mi_assert_internal!(
                (needed_commit - committed.get()).is_multiple_of(_mi_os_page_size_typed().get())
            );
            // SAFETY: this coherent commit-and-publication epoch covers a page-backed range derived
            // from the stable slice geometry. OS configuration, current-subprocess accounting, and
            // the primitive callback state remain valid and stable; incompatible reentry and unwind
            // are excluded. The committed boundary is published only after a successful callback.
            let committed_update_succeeded = unsafe {
                if _mi_os_commit(
                    mi_page_slice_start(page)
                        .cast::<u8>()
                        .add(committed.get())
                        .cast::<c_void>(),
                    needed_commit - committed.get(),
                )
                .is_err()
                {
                    false
                } else {
                    mi_page_set_slice_committed(
                        page,
                        core::num::NonZeroUsize::new(needed_commit),
                    );
                    true
                }
            };
            if !committed_update_succeeded {
                return false;
            }
        }
    }

    if MI_STAT {
        // SAFETY: the caller exclusively owns this live current-thread heap's statistics. Preserve
        // the pages-extended counter update before any free-list or capacity publication.
        unsafe { (*theap).stats.pages_extended.increase(1) };
    }

    if extend < MI_MIN_SLICES || !MI_SECURE {
        // SAFETY: this coherent builder-and-capacity publication epoch exclusively owns the live
        // page's local free list and capacity. `block_range` is the same-page nonempty range now
        // backed by writable committed memory; keys and existing heads remain stable, and remote
        // publication is confined to its atomic protocol.
        unsafe {
            mi_page_free_list_extend_typed(page_ptr, block_range);
            Page::add_capacity(page, extend as u16);
        }
    } else {
        // SAFETY: this coherent secure-builder-and-capacity publication epoch has the same page and
        // backing guarantees as the plain branch. It additionally has exclusive access to this
        // heap's live random state through randomized link construction and capacity publication.
        unsafe {
            mi_page_free_list_extend_secure_typed(theap_local, page_ptr, block_range);
            Page::add_capacity(page, extend as u16);
        }
    }
    if MI_STAT {
        // SAFETY: capacity publication is complete and the caller still exclusively owns the live
        // heap statistics. Preserve the page-committed byte update after capacity.
        unsafe {
            (*theap)
                .stats
                .page_committed
                .increase(crate::types::CommittedBytes::new(extend * bsize).get());
        }
    }

    if let Some(area) = track_area {
        // SAFETY: link construction and capacity publication are complete; tracking permits the
        // complete reserved page area to become undefined and then no-access in this exact order.
        unsafe {
            mi_track_mem_undefined(area.start().as_ptr().cast(), area.byte_len());
            mi_track_mem_noaccess(area.start().as_ptr().cast(), area.byte_len());
        }
    }
    true
}
