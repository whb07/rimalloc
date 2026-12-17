//! Page free-list extension (sequential and secure randomized) and on-demand
//! slice commitment.

use core::mem::size_of;
use core::ptr;

#[cfg(feature = "bench-diagnostics")]
use crate::allocator::bench_diagnostics;
use crate::allocator::block::Block;
use crate::allocator::block::{AvailableFreeList, BlockPtr};
use crate::allocator::config::{PAGE_MIN_COMMIT_SIZE, STATS_ENABLED};
use crate::allocator::model_trace::model_event;
use crate::allocator::os;
use crate::allocator::page::{PageBlockLayout, PageBlockRange, PagePtr};
use crate::allocator::policy::CompatPolicy;
use crate::allocator::thread_heap::ThreadHeapLocal;
use crate::internal::{SECURE_MODE, align_up, alloc_debug_assert};

const MAX_SLICE_SHIFT: usize = 6;
const MIN_SLICES: usize = 2;

impl ThreadHeapLocal<'_> {
    #[inline]
    /// # Safety
    /// `self` must remain the live current-thread owner of `page`, with exclusive mutation of its
    /// random state, local page free lists, capacity, and statistics; protocol atomic remote-free
    /// publication is permitted. `page` must be live and initialized with stable encoded-list keys and
    /// backing geometry. `block_range` must be a nonempty range for that same page, containing distinct
    /// aligned block headers in writable committed backing, and extending current capacity without
    /// exceeding reserved blocks. Existing local/free heads and link words must remain stable except
    /// for this publication epoch, and tracking state must permit the balanced link accesses.
    unsafe fn extend_free_list_secure(self, page: PagePtr, block_range: PageBlockRange) {
        let bsize = block_range.block_size().get();
        let extend = block_range.block_count();
        #[cfg(feature = "bench-diagnostics")]
        bench_diagnostics::free_list_extend(block_range.block_count());
        if !SECURE_MODE {
            // SAFETY: the caller exclusively stabilizes the initialized available-list head. Keeping
            // this read in the assertion operand preserves assertion-only evaluation and read order.
            alloc_debug_assert!(unsafe { page.free().is_empty() });
            // SAFETY: the same live page's local-list head remains stable and is read only after the
            // available-list assertion, exactly as required by the secure builder preflight.
            alloc_debug_assert!(unsafe { page.local_free().is_empty() });
        }
        // SAFETY: the caller keeps the live initialized page counts stable through partition setup.
        let capacity = unsafe { page.capacity() };
        // SAFETY: the same stable count snapshot permits the assertion-only reserved read after
        // capacity; the caller guarantees the extension stays within the page's reserved range.
        alloc_debug_assert!(capacity.as_usize() + extend <= unsafe { page.reserved().as_usize() });
        let shift = (extend.ilog2() as usize).min(MAX_SLICE_SHIFT);
        let slice_count = 1usize << shift;
        let slice_extend = extend / slice_count;
        alloc_debug_assert!(slice_extend >= 1);

        let mut blocks = [ptr::null_mut::<Block>(); 1 << MAX_SLICE_SHIFT];
        let mut counts = [0usize; 1 << MAX_SLICE_SHIFT];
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

        let r = self.random_next();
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
                BlockPtr::new_unchecked(block).set_next(page, BlockPtr::new(blocks[next]));
            }
            current = next;
        }
        // SAFETY: the selected terminal partition retains a nonnull in-range block after the loop.
        // Materialize it before the intentionally late read of the prior page head.
        let tail = unsafe { BlockPtr::new_unchecked(blocks[current]) };
        // SAFETY: the caller keeps the initialized prior available-list head stable until the new
        // terminal link is installed; this remains the algorithm's late `page.free` read.
        let prior_head = unsafe { page.free().head() };
        // SAFETY: `tail` is writable committed same-page backing, `prior_head` is null or in the same
        // encoded-list domain, and exclusive mutation plus stable keys permit terminal link publication.
        unsafe { tail.set_next(page, prior_head) };
        // SAFETY: `free_start` was selected from the first nonempty partition and is nonnull, aligned,
        // and linked through `tail`; publish the new page head only after every link is initialized.
        unsafe {
            page.set_free(AvailableFreeList::from_head(BlockPtr::new_unchecked(
                free_start,
            )));
        }
    }

    /// Extend the page's free list by the next run of fresh blocks. `Ok` also
    /// covers "nothing to do" (the page already has free blocks or is fully
    /// extended); `Err` means the layout was invalid or committing memory failed.
    ///
    /// # Safety
    /// `self` and `page_ptr` must be nonnull and live, with `self` the current-thread owner of the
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
    pub(super) unsafe fn extend_page_free(
        self,
        page_ptr: PagePtr,
    ) -> Result<(), crate::AllocError> {
        if !SECURE_MODE {
            // SAFETY: the caller exclusively owns the live page's initialized available-list head. This
            // remains the first list read before the assertion and local-list check.
            let free_empty = unsafe { page_ptr.free().is_empty() };
            alloc_debug_assert!(free_empty);
            // SAFETY: the same page's initialized local-list head remains stable. Keeping this read in
            // the assertion operand preserves its original assertion-only evaluation.
            alloc_debug_assert!(unsafe { page_ptr.local_free().is_empty() });
            if !free_empty {
                return Ok(());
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
            return Ok(());
        }

        let bsize = block_size.get();
        let Some(extend) = CompatPolicy::page_extend_count(block_size, capacity, reserved) else {
            return Ok(());
        };
        let extend = usize::from(extend.get());

        alloc_debug_assert!(extend > 0);
        alloc_debug_assert!(extend + capacity.as_usize() <= reserved.as_usize());
        alloc_debug_assert!(u16::try_from(extend).is_ok());

        // SAFETY: the caller keeps the initialized page start/block-size/reserved geometry and backing
        // stable; `block_size` is the value snapshotted from this same page.
        let Some(block_layout) = (unsafe { PageBlockLayout::from_page(page_ptr, block_size) })
        else {
            alloc_debug_assert!(false);
            return Err(crate::AllocError);
        };
        let Some(block_range) = block_layout.nonempty_range(capacity.as_usize(), extend) else {
            alloc_debug_assert!(false);
            return Err(crate::AllocError);
        };
        // SAFETY: the caller keeps this live page's initialized committed boundary stable for this
        // first read, before any possible commit or boundary publication.
        if let Some(committed) = unsafe { page_ptr.slice_committed() } {
            let needed_size = (capacity.as_usize() + extend) * bsize;
            // SAFETY: the page-slice start and stable geometry place `needed_size` within this page's
            // allocation; this computes the same page-relative extent used by the commit policy.
            let needed_commit = align_up(
                unsafe { page_ptr.slice_offset_of(needed_size) },
                PAGE_MIN_COMMIT_SIZE,
            );
            if needed_commit > committed.get() {
                // SAFETY: initialized OS configuration remains stable through this assertion-only page
                // size read.
                alloc_debug_assert!(
                    (needed_commit - committed.get()).is_multiple_of(os::page_size())
                );
                // SAFETY: this coherent commit-and-publication epoch covers a page-backed range derived
                // from the stable slice geometry. OS configuration, current-subprocess accounting, and
                // the primitive callback state remain valid and stable; incompatible reentry and unwind
                // are excluded. The committed boundary is published only after a successful callback.
                if unsafe {
                    os::commit(
                        page_ptr.slice_start().add(committed.get()),
                        needed_commit - committed.get(),
                    )
                }
                .is_err()
                {
                    return Err(crate::AllocError);
                }
                model_event!(@record_extend page_ptr, needed_commit - committed.get());
                unsafe {
                    page_ptr.set_slice_committed(core::num::NonZeroUsize::new(needed_commit));
                }
            }
        }

        if STATS_ENABLED {
            // SAFETY: the caller exclusively owns this live current-thread heap's statistics. Preserve
            // the pages-extended counter update before any free-list or capacity publication.
            unsafe { (*self.ptr().stats()).pages_extended.increase(1) };
        }

        if extend < MIN_SLICES || !SECURE_MODE {
            // SAFETY: this coherent builder-and-capacity publication epoch exclusively owns the live
            // page's local free list and capacity. `block_range` is the same-page nonempty range now
            // backed by writable committed memory; keys and existing heads remain stable, and remote
            // publication is confined to its atomic protocol.
            unsafe {
                page_ptr.extend_free_linear(block_range);
            }
        } else {
            // SAFETY: this coherent secure-builder-and-capacity publication epoch has the same page and
            // backing guarantees as the plain branch. It additionally has exclusive access to this
            // heap's live random state through randomized link construction and capacity publication.
            unsafe {
                self.extend_free_list_secure(page_ptr, block_range);
            }
        }
        unsafe { page_ptr.add_capacity(extend as u16) };
        model_event!(
            Extend,
            page_ptr.as_ptr().addr(),
            extend,
            crate::allocator::model_trace::capacity(page_ptr)
        );
        if STATS_ENABLED {
            // SAFETY: capacity publication is complete and the caller still exclusively owns the live
            // heap statistics. Preserve the page-committed byte update after capacity.
            unsafe {
                (*self.ptr().stats())
                    .page_committed
                    .increase(extend * bsize);
            }
        }

        // No area-wide tracking here: page initialization already marked the whole
        // block area no-access, and each link write above restores its own word.
        // Re-marking the area would poison the blocks below `capacity` that the
        // program still holds.
        Ok(())
    }
}

impl PagePtr {
    #[inline(never)]
    /// # Safety
    /// `self` must be live and initialized, locally owned for exclusive free-list mutation, and
    /// have stable encoded-list keys and backing geometry; protocol atomic remote-free publication
    /// is permitted. `block_range` must be a nonempty range for that same page, containing
    /// distinct aligned block headers in writable committed backing and extending current capacity
    /// without exceeding reserved blocks. Existing local/free heads and link words must remain
    /// stable except for this publication epoch, and tracking state must permit the balanced link
    /// accesses.
    unsafe fn extend_free_linear(self, block_range: PageBlockRange) {
        #[cfg(feature = "bench-diagnostics")]
        bench_diagnostics::free_list_extend(block_range.block_count());
        if !SECURE_MODE {
            // SAFETY: the caller exclusively stabilizes the initialized available-list head. Keeping
            // this read in the assertion operand preserves assertion-only evaluation and read order.
            alloc_debug_assert!(unsafe { self.free().is_empty() });
            // SAFETY: the same live page's local-list head remains stable and is read only after the
            // available-list assertion, exactly as required by the sequential builder preflight.
            alloc_debug_assert!(unsafe { self.local_free().is_empty() });
        }
        let start = block_range.first();
        let last = block_range.last();
        let mut blocks = block_range.iter_blocks();
        if let Some(mut prev) = blocks.next() {
            for next in blocks {
                // SAFETY: `prev` and `next` are distinct aligned blocks in the
                // caller-provided committed same-page range.
                unsafe { prev.set_next(self, Some(next)) };
                prev = next;
            }
        }
        // SAFETY: the caller keeps the initialized prior available-list head stable until the new
        // terminal link is installed; this remains the algorithm's intentionally late head read.
        let prior_head = unsafe { self.free().head() };
        // SAFETY: `last` is the writable final block in the committed same-page range, and `prior_head`
        // is null or in the same encoded-list domain. Publish the terminal link before the page head.
        unsafe { last.set_next(self, prior_head) };
        // SAFETY: `start` is nonnull and now heads the completely initialized sequential chain; the
        // caller exclusively owns the live page's available-head publication.
        unsafe {
            self.set_free(AvailableFreeList::from_head(start));
        }
    }
}
