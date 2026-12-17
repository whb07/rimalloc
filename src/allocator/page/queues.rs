//! Page queues (`PageQueue`, `PageQueuePtr`, typed queue witnesses) and link/cache operations.

use core::cell::Cell;
use core::marker::PhantomData;
use core::ptr::NonNull;

use super::bins::{bin_from_block_size, direct_bin_from_size};
use super::model::{Page, PagePtr};
use super::{ActivePage, FullPage};
use crate::allocator::config::{BIN_FULL, LARGE_MAX_OBJ_SIZE, SMALL_SIZE_MAX};
use crate::allocator::model_trace::model_event;
use crate::allocator::page::empty_page;
use crate::allocator::ptr::define_ptr_wrapper;
use crate::allocator::scalar::{Bin, BlockSize, DirectBin};
use crate::allocator::thread_heap::{ThreadHeapLocal, ThreadHeapPtr, ThreadScope};
use crate::internal::alloc_debug_assert;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageQueueKind {
    Normal(core::num::NonZeroU32),
    Huge,
    Full,
}

impl PageQueueKind {
    #[inline(always)]
    pub(crate) const fn normal(block_size: usize) -> Option<Self> {
        if block_size > u32::MAX as usize {
            return None;
        }
        match core::num::NonZeroU32::new(block_size as u32) {
            Some(size) => Some(Self::Normal(size)),
            None => None,
        }
    }

    #[inline(always)]
    pub(crate) const fn is_normal(self) -> bool {
        matches!(self, Self::Normal(size) if size.get() as usize <= LARGE_MAX_OBJ_SIZE)
    }

    #[inline(always)]
    pub(crate) const fn block_size(self) -> Option<BlockSize> {
        match self {
            Self::Normal(size) => {
                // SAFETY: `NonZeroU32` guarantees a non-zero `usize`.
                Some(unsafe { BlockSize::new_unchecked(size.get() as usize) })
            }
            Self::Huge | Self::Full => None,
        }
    }
}

/// One of a thread heap's page queues. Only the owning thread changes the
/// links and the count (heap destroy does too, in its exclusive epoch), so
/// they are cells; `kind` is fixed.
#[derive(Debug, PartialEq, Eq)]
pub struct PageQueue {
    first: Cell<Option<NonNull<Page>>>,
    last: Cell<Option<NonNull<Page>>>,
    count: Cell<usize>,
    kind: PageQueueKind,
}

impl PageQueue {
    /// An empty queue of `kind`.
    pub(crate) const fn empty(kind: PageQueueKind) -> Self {
        Self {
            first: Cell::new(None),
            last: Cell::new(None),
            count: Cell::new(0),
            kind,
        }
    }
}

define_ptr_wrapper!(
    PageQueuePtr,
    PageQueue,
    "Non-null page queue",
    new_unchecked
);

/// A queue's own fields are read and written only by the thread that owns its
/// thread heap, so they are `Cell`s and reading them needs nothing more than a
/// reference. Writing an endpoint or the count is `unsafe`: the code that walks
/// and relinks the queue relies on them describing its links.
impl PageQueue {
    #[inline(always)]
    pub(crate) fn first(&self) -> Option<PagePtr> {
        self.first.get().map(PagePtr::from_non_null)
    }

    /// # Safety
    /// `first` must be the first page linked in this queue, or `None` for an
    /// empty queue.
    #[inline(always)]
    pub(crate) unsafe fn set_first(&self, first: Option<PagePtr>) {
        self.first.set(first.map(PagePtr::as_non_null));
    }

    #[inline(always)]
    pub(crate) fn last(&self) -> Option<PagePtr> {
        self.last.get().map(PagePtr::from_non_null)
    }

    /// # Safety
    /// `last` must be the last page linked in this queue, or `None` for an
    /// empty queue.
    #[inline(always)]
    pub(crate) unsafe fn set_last(&self, last: Option<PagePtr>) {
        self.last.set(last.map(PagePtr::as_non_null));
    }

    #[inline(always)]
    pub(crate) fn count(&self) -> usize {
        self.count.get()
    }

    /// # Safety
    /// `count` must be the number of pages linked in this queue.
    #[cfg(test)]
    #[inline(always)]
    pub(crate) unsafe fn set_count(&self, count: usize) {
        self.count.set(count);
    }

    /// # Safety
    /// No page may be linked in this queue any more.
    #[inline(always)]
    pub(crate) unsafe fn clear(&self) {
        self.first.set(None);
        self.last.set(None);
        self.count.set(0);
    }

    /// # Safety
    /// One more page must have been linked in this queue.
    #[inline(always)]
    pub(crate) unsafe fn increment_count(&self) {
        self.count.set(self.count.get() + 1);
    }

    /// # Safety
    /// One page must have been unlinked from this queue.
    #[inline(always)]
    pub(crate) unsafe fn decrement_count(&self) {
        alloc_debug_assert!(self.count.get() > 0);
        self.count.set(self.count.get() - 1);
    }

    #[inline(always)]
    pub(crate) fn kind(&self) -> PageQueueKind {
        self.kind
    }

    #[inline(always)]
    pub(crate) fn block_size(&self) -> Option<BlockSize> {
        self.kind.block_size()
    }

    #[inline(always)]
    pub(crate) fn is_huge(&self) -> bool {
        matches!(self.kind, PageQueueKind::Huge)
    }

    #[inline(always)]
    pub(crate) fn is_full(&self) -> bool {
        matches!(self.kind, PageQueueKind::Full)
    }

    #[inline(always)]
    pub(crate) fn is_special(&self) -> bool {
        !self.kind.is_normal()
    }
}

impl PageQueuePtr {
    /// The queue as its owning thread sees it.
    ///
    /// # Safety
    /// For `'a` the queue's thread heap must stay live, and this thread must
    /// be the one that owns it or holds it under an exclusive teardown.
    #[inline(always)]
    pub(crate) unsafe fn as_ref<'a>(self) -> &'a PageQueue {
        // SAFETY: the caller's contract.
        unsafe { &*self.as_ptr() }
    }

    /// # Safety
    /// As for [`Self::as_ref`], and the queue's links must stay as they are
    /// while the iterator is used.
    #[inline(always)]
    pub(crate) unsafe fn iter(self) -> PageQueueIter {
        PageQueueIter {
            next: unsafe { self.as_ref() }.first(),
        }
    }

    /// # Safety
    /// As for [`Self::iter`].
    #[inline]
    pub(crate) unsafe fn contains(self, page: PagePtr) -> bool {
        for list_ptr in unsafe { self.iter() } {
            alloc_debug_assert!(unsafe {
                list_ptr
                    .queue_next()
                    .is_none_or(|next| next.queue_prev() == Some(list_ptr))
            });
            alloc_debug_assert!(unsafe {
                list_ptr
                    .queue_prev()
                    .is_none_or(|prev| prev.queue_next() == Some(list_ptr))
            });
            if list_ptr == page {
                return true;
            }
        }
        false
    }
}

/// Removal-safe iterator over a [`PageQueue`]'s linked pages.
///
/// Snapshots `next` before yielding each [`PagePtr`] so callers can safely
/// detach, move, or destroy the yielded page mid-iteration.
pub(crate) struct PageQueueIter {
    next: Option<PagePtr>,
}

impl Iterator for PageQueueIter {
    type Item = PagePtr;

    #[inline(always)]
    fn next(&mut self) -> Option<Self::Item> {
        let current = self.next?;
        // SAFETY: caller keeps each reachable page's forward link initialized until visited.
        self.next = unsafe { current.queue_next() };
        Some(current)
    }
}

/// Proof that a queue is one of the current thread's heap's normal queues,
/// for as long as the heap proof it came from.
#[derive(Clone, Copy)]
pub(crate) struct LocalNormalQueue<'t> {
    queue: NormalPageQueue,
    _scope: PhantomData<&'t ThreadScope>,
}

impl core::ops::Deref for LocalNormalQueue<'_> {
    type Target = PageQueue;

    #[inline(always)]
    fn deref(&self) -> &PageQueue {
        // SAFETY: a queue of the current thread's heap, which stays live for
        // `'t` and which only this thread reads and writes.
        unsafe { self.queue.ptr().as_ref() }
    }
}

impl<'t> LocalNormalQueue<'t> {
    /// The pages linked in this queue, each as the capability that proves it is
    /// there: a page in one of the current heap's normal queues is an owned page
    /// of that heap with its in-full flag clear (`Inv.home`, `in_full_iff` in
    /// `formal/Rimalloc/Proofs/Lifecycle.lean`). The next page is read before each
    /// is yielded, so the loop may move or release the page it holds.
    ///
    /// # Safety
    /// The yielded capabilities must not be used past the caller's borrow of its
    /// heap token, and the loop may change no page but those already yielded.
    #[inline(always)]
    pub(crate) unsafe fn pages<'h>(self) -> impl Iterator<Item = QueuedPage<'h, NormalQueue>> {
        let queue = self.queue;
        // SAFETY: one of the current heap's queues, whose forward links stay
        // valid ahead of the walk.
        unsafe { queue.ptr().iter() }.map(move |page| {
            // SAFETY: see above; this page is in `queue`.
            unsafe {
                QueuedPage::<NormalQueue>::new_unchecked(ActivePage::new_unchecked(page), queue)
            }
        })
    }

    /// # Safety
    /// `queue` must be a normal queue of `theap`.
    #[inline(always)]
    pub(crate) unsafe fn new_unchecked(
        _theap: ThreadHeapLocal<'t>,
        queue: NormalPageQueue,
    ) -> Self {
        Self {
            queue,
            _scope: PhantomData,
        }
    }

    #[inline(always)]
    pub(crate) fn queue(self) -> NormalPageQueue {
        self.queue
    }

    /// The block size of every page in this queue.
    #[inline(always)]
    pub(crate) fn block_size(self) -> BlockSize {
        // SAFETY: a heap's queues are initialized, and a normal queue's kind
        // carries its block size.
        unsafe {
            let size = self.queue.ptr().as_ref().block_size();
            alloc_debug_assert!(size.is_some());
            size.unwrap_unchecked()
        }
    }
}

impl<'t> ThreadHeapLocal<'t> {
    /// This heap's normal queue for `bin`, or `None` for the huge and full bins.
    #[inline(always)]
    pub(crate) fn normal_queue(
        self,
        bin: crate::allocator::scalar::Bin,
    ) -> Option<LocalNormalQueue<'t>> {
        // SAFETY: the proof keeps this heap's queue table initialized; `Bin`
        // is in range.
        let queue = unsafe { NormalPageQueue::new(self.page_queue(bin)) }?;
        Some(LocalNormalQueue {
            queue,
            _scope: PhantomData,
        })
    }
}

#[derive(Debug)]
pub(crate) enum NormalQueue {}
#[derive(Debug)]
pub(crate) enum FullQueue {}

#[repr(transparent)]
#[derive(Clone, Copy)]
pub(crate) struct NormalPageQueue(PageQueuePtr);

impl NormalPageQueue {
    /// Construct a witness for a strictly normal (non-huge, non-full) queue.
    ///
    /// # Safety
    /// `ptr` must point to initialized page queue metadata.
    #[inline(always)]
    pub(crate) unsafe fn new(ptr: PageQueuePtr) -> Option<Self> {
        unsafe { ptr.as_ref().kind() }
            .is_normal()
            .then_some(Self(ptr))
    }

    /// Construct a witness for any non-full queue (normal or huge sentinel).
    ///
    /// # Safety
    /// `ptr` must point to initialized page queue metadata.
    #[inline(always)]
    pub(crate) unsafe fn new_non_full(ptr: PageQueuePtr) -> Option<Self> {
        matches!(
            unsafe { ptr.as_ref().kind() },
            PageQueueKind::Normal(_) | PageQueueKind::Huge
        )
        .then_some(Self(ptr))
    }

    /// # Safety
    /// `ptr` must point to an initialized non-full queue (normal or huge
    /// sentinel, never the full queue).
    #[inline(always)]
    pub(crate) unsafe fn new_unchecked(ptr: PageQueuePtr) -> Self {
        alloc_debug_assert!(unsafe { !ptr.as_ref().is_full() });
        Self(ptr)
    }

    #[inline(always)]
    pub(crate) fn ptr(self) -> PageQueuePtr {
        self.0
    }
}

#[repr(transparent)]
#[derive(Clone, Copy)]
pub(crate) struct HugePageQueue(PageQueuePtr);

impl HugePageQueue {
    /// # Safety
    /// `ptr` must point to initialized page queue metadata.
    #[inline(always)]
    pub(crate) unsafe fn new(ptr: PageQueuePtr) -> Option<Self> {
        matches!(unsafe { ptr.as_ref().kind() }, PageQueueKind::Huge).then_some(Self(ptr))
    }

    #[inline(always)]
    pub(crate) fn ptr(self) -> PageQueuePtr {
        self.0
    }
}

#[repr(transparent)]
#[derive(Clone, Copy)]
pub(crate) struct FullPageQueue(PageQueuePtr);

impl FullPageQueue {
    /// # Safety
    /// `ptr` must point to initialized page queue metadata.
    #[cfg(test)]
    #[inline(always)]
    pub(crate) unsafe fn new(ptr: PageQueuePtr) -> Option<Self> {
        matches!(unsafe { ptr.as_ref().kind() }, PageQueueKind::Full).then_some(Self(ptr))
    }

    /// # Safety
    /// `ptr` must point to the heap full page queue, proven by queue lookup or
    /// queue initialization code.
    #[inline(always)]
    pub(crate) unsafe fn new_unchecked(ptr: PageQueuePtr) -> Self {
        Self(ptr)
    }

    #[inline(always)]
    pub(crate) fn ptr(self) -> PageQueuePtr {
        self.0
    }
}

/// Witness that a page is currently inside a specific queue.
#[derive(Debug)]
#[must_use = "allocator state capabilities must be consumed or explicitly returned"]
pub(crate) struct QueuedPage<'h, K> {
    page: PagePtr,
    queue: PageQueuePtr,
    _kind: PhantomData<(&'h (), K)>,
}

impl<'h, K> QueuedPage<'h, K> {
    #[inline(always)]
    pub(crate) fn page(&self) -> PagePtr {
        self.page
    }

    /// The page, held by this capability while it is borrowed.
    #[inline(always)]
    pub(crate) fn held(&self) -> super::HeldPage<'_> {
        // SAFETY: a queued page is held by its heap's thread for as long as
        // this capability lives.
        unsafe { super::HeldPage::new_unchecked(self.page) }
    }

    /// Collect this page's free lists.
    #[inline]
    pub(crate) fn collect_free_lists(&self, force: bool) {
        // SAFETY: a queued page is held by the current thread's heap.
        unsafe { super::LocalPage::new_unchecked(self.page) }.collect_free_lists(force);
    }
}

impl<'h> QueuedPage<'h, NormalQueue> {
    #[inline(always)]
    pub(crate) fn normal_queue(&self) -> NormalPageQueue {
        NormalPageQueue(self.queue)
    }

    #[inline(always)]
    pub(crate) fn into_active(self) -> ActivePage<'h> {
        unsafe { ActivePage::new_unchecked(self.page) }
    }

    /// # Safety
    /// `page` and `queue` must belong to the same initialized heap metadata.
    #[cfg(test)]
    #[inline(always)]
    pub(crate) unsafe fn try_queue(
        page: ActivePage<'h>,
        queue: NormalPageQueue,
    ) -> Result<Self, ActivePage<'h>> {
        let queue_ptr = queue.ptr();
        let page_ptr = page.held();
        let kind_matches = unsafe {
            match queue_ptr.as_ref().kind() {
                PageQueueKind::Normal(size) => page_ptr.block_size().get() == size.get() as usize,
                PageQueueKind::Huge => page_ptr.is_huge(),
                PageQueueKind::Full => false,
            }
        };
        if unsafe { queue_ptr.contains(page_ptr.ptr()) && !page_ptr.is_in_full() } && kind_matches {
            Ok(Self {
                page: page_ptr.ptr(),
                queue: queue_ptr,
                _kind: PhantomData,
            })
        } else {
            Err(page)
        }
    }

    /// # Safety
    /// `page` must be known to be currently linked in `queue`, not marked full,
    /// and have a block size compatible with `queue`.
    #[inline(always)]
    unsafe fn new_unchecked(page: ActivePage<'h>, queue: NormalPageQueue) -> Self {
        Self {
            page: page.page(),
            queue: queue.ptr(),
            _kind: PhantomData,
        }
    }

    /// Move the page to its heap's full queue.
    ///
    /// # Safety
    /// `self` must remain linked in its live normal queue. The caller must exclusively own the
    /// move, adjacent links, queue metadata, and in-full flag transition.
    #[inline(always)]
    pub(crate) unsafe fn into_full(self) -> FullPage<'h> {
        unsafe {
            let to = self.page.as_held().theap().as_ref().page_queue(Bin::FULL);
            to.enqueue_from(self.queue, self.page);
            self.page.as_held().set_in_full(true);
            model_event!(@lpage LToFull, self.page);
            model_event!(@record_queue self.page.as_held().theap(), self.queue);
            model_event!(@record_queue self.page.as_held().theap(), to);
            FullPage::new_unchecked(self.page)
        }
    }
}

impl<'h> QueuedPage<'h, FullQueue> {
    /// Construct the exact full-queue membership capability without rechecking metadata.
    ///
    /// # Safety
    /// `page` must be a live initialized page currently linked in `queue`, marked full, and owned
    /// by the same live initialized heap as that queue. The page, adjacent links, queue metadata,
    /// and owning heap association must remain stable, and the caller must exclude local relink or
    /// teardown while the returned capability is used. Protocol atomic remote-free publication is
    /// permitted.
    #[inline(always)]
    unsafe fn new_unchecked(page: FullPage<'h>, queue: FullPageQueue) -> Self {
        Self {
            page: page.page(),
            queue: queue.ptr(),
            _kind: PhantomData,
        }
    }

    /// # Safety
    /// `page` and `queue` must belong to the same initialized heap metadata.
    #[cfg(test)]
    #[inline(always)]
    pub(crate) unsafe fn try_queue_full(
        page: FullPage<'h>,
        queue: FullPageQueue,
    ) -> Result<Self, FullPage<'h>> {
        if unsafe { queue.ptr().contains(page.page()) && page.page().as_live().is_in_full() } {
            Ok(Self {
                page: page.page(),
                queue: queue.ptr(),
                _kind: PhantomData,
            })
        } else {
            Err(page)
        }
    }

    /// Move the page back to the (normal or huge) queue its block size selects.
    ///
    /// # Safety
    /// `self` must remain linked in its live full queue. The caller must exclusively own the
    /// move, adjacent links, queue metadata, and in-full flag transition.
    #[inline(always)]
    pub(crate) unsafe fn unfull(self) -> ActivePage<'h> {
        unsafe {
            let page = self.page;
            let bin = if page.as_live().is_huge() {
                Bin::HUGE
            } else {
                bin_from_block_size(page.as_live().block_size())
            };
            let to = page.as_held().theap().as_ref().page_queue(bin);
            to.enqueue_from(self.queue, page);
            page.as_held().set_in_full(false);
            model_event!(@lpage LUnfull, page);
            model_event!(@record_queue page.as_held().theap(), self.queue);
            model_event!(@record_queue page.as_held().theap(), to);
            ActivePage::new_unchecked(page)
        }
    }
}

impl<'h> ActivePage<'h> {
    /// The page with its queue: an active page is in its own (normal or huge)
    /// queue (`Inv.home` in `formal/Rimalloc/Proofs/Lifecycle.lean`).
    #[inline(always)]
    pub(crate) fn into_queued(self) -> QueuedPage<'h, NormalQueue> {
        // SAFETY: the proof keeps the page and its owning heap live, and its
        // in-full flag clear, so the queue its block size selects is not full.
        let queue = unsafe { NormalPageQueue::new_unchecked(self.page().queue()) };
        // SAFETY: an owned page whose flag is clear is in that queue.
        unsafe { QueuedPage::<NormalQueue>::new_unchecked(self, queue) }
    }
}

impl<'h> FullPage<'h> {
    /// The page with the full queue it is in (`in_full_iff`).
    #[inline(always)]
    pub(crate) fn into_queued(self) -> QueuedPage<'h, FullQueue> {
        // SAFETY: the proof keeps the page and its owning heap live, and its
        // in-full flag set, so `queue` is the heap's full queue.
        let queue = unsafe { FullPageQueue::new_unchecked(self.page().queue()) };
        // SAFETY: an owned page whose flag is set is in the full queue.
        unsafe { QueuedPage::<FullQueue>::new_unchecked(self, queue) }
    }
}

impl PageQueuePtr {
    /// Unlink `page` from `self` and clear `page`'s queue links.
    /// Returns `true` if `self.first` changed.
    #[inline(always)]
    #[must_use = "a changed first page must be published to the direct cache"]
    unsafe fn unlink_node(self, page: PagePtr) -> bool {
        unsafe {
            let prev = page.queue_prev();
            let next = page.queue_next();
            if let Some(prev) = prev {
                prev.set_queue_next(next);
            }
            if let Some(next) = next {
                next.set_queue_prev(prev);
            }
            if self.as_ref().last() == Some(page) {
                self.as_ref().set_last(prev);
            }
            let first_changed = self.as_ref().first() == Some(page);
            if first_changed {
                self.as_ref().set_first(next);
            }
            page.set_queue_next(None);
            page.set_queue_prev(None);
            first_changed
        }
    }

    /// Link detached `page` at the front of `self`.
    #[inline(always)]
    unsafe fn push_front_node(self, page: PagePtr) {
        unsafe {
            let first = self.as_ref().first();
            page.set_queue_next(first);
            page.set_queue_prev(None);
            if let Some(first) = first {
                alloc_debug_assert!(first.queue_prev().is_none());
                first.set_queue_prev(Some(page));
                self.as_ref().set_first(Some(page));
            } else {
                self.as_ref().set_first(Some(page));
                self.as_ref().set_last(Some(page));
            }
        }
    }

    /// Link detached `page` at the back of `self`.
    /// Returns `true` if `self` was previously empty (so `self.first` changed).
    #[inline(always)]
    #[must_use = "a changed first page must be published to the direct cache"]
    unsafe fn push_back_node(self, page: PagePtr) -> bool {
        unsafe {
            let last = self.as_ref().last();
            page.set_queue_prev(last);
            page.set_queue_next(None);
            if let Some(last) = last {
                alloc_debug_assert!(last.queue_next().is_none());
                last.set_queue_next(Some(page));
                self.as_ref().set_last(Some(page));
                false
            } else {
                self.as_ref().set_first(Some(page));
                self.as_ref().set_last(Some(page));
                // The broken build skips one sync that matters: a small size
                // class's queue, which the direct cache publishes.
                #[cfg(rimalloc_model_trace_mutant = "skip-direct-sync")]
                if self
                    .as_ref()
                    .block_size()
                    .is_some_and(|size| size.get() <= SMALL_SIZE_MAX)
                    && crate::allocator::model_trace::mutate_once()
                {
                    return false;
                }
                true
            }
        }
    }

    /// Detach one page from its owning heap queue.
    ///
    /// # Safety
    /// `self` must be a live initialized normal, huge, or full queue in the live locally owned heap
    /// that owns `page_ptr`. `page_ptr` must be live, initialized, linked exactly once in `self`,
    /// and block-size/classification compatible with it. The queue's first/last links and nonzero
    /// count, every linked page and adjacent link, the heap's direct cache and nonzero page count,
    /// and the page's owner, class, flag, and link metadata must remain live, initialized, and
    /// internally consistent. Local relinking, cache/count/flag mutation, and heap teardown are
    /// excluded; protocol atomic remote-free publication is permitted. Allocator diagnostics must
    /// remain valid, non-unwinding, and free of incompatible reentry. On return the page is
    /// detached, its links and full flag are cleared, the queue and heap counts are decremented,
    /// and any changed normal-queue front has been published to the direct cache.
    #[inline]
    pub(crate) unsafe fn remove(self, page_ptr: PagePtr) {
        // SAFETY: the contract keeps the live page, owning heap, source queue, classification,
        // count, and existing topology stable while this read-only preflight verifies the removal
        // domain and snapshots the heap association used by the subsequent publication epoch.
        let theap_ptr = unsafe {
            alloc_debug_assert!(self.as_ref().count() >= 1);
            alloc_debug_assert!(
                self.as_ref()
                    .block_size()
                    .is_some_and(|sz| page_ptr.as_live().block_size() == sz)
                    || (page_ptr.as_live().is_huge() && self.as_ref().is_huge())
                    || (page_ptr.as_live().is_in_full() && self.as_ref().is_full())
            );
            page_ptr.as_held().theap()
        };

        // SAFETY: the successful preflight and function contract give exclusive local ownership of
        // every affected adjacent link, queue endpoint/count, direct-cache entry, heap count, and
        // page flag/link field. This single mutation epoch preserves the original adjacent-link,
        // tail, head/cache, heap count, queue count, link-clear, then full-flag-clear publication
        // order and retains the repeated endpoint reads used by the branch structure.
        unsafe {
            if self.unlink_node(page_ptr) {
                alloc_debug_assert!(theap_ptr.contains_queue(self));
                theap_ptr.sync_direct_cache(self);
            }
            theap_ptr.as_ref().dec_page_count();
            self.as_ref().decrement_count();
            page_ptr.as_held().set_in_full(false);
            model_event!(@lpage LRemove, page_ptr);
            model_event!(@record_queue theap_ptr, self);
        }
    }

    /// Move `page_ptr` from `from` to `self` without changing its owning heap or full-queue flag.
    ///
    /// # Safety
    /// `page_ptr` must be a live initialized page linked exactly once in `from` and absent from
    /// `self`. `from` and `self` must be distinct, live, initialized, block-size-compatible queues
    /// belonging to the same live locally owned heap as `page_ptr`. The source count must be
    /// nonzero, and both queues' first/last links, counts, and every adjacent page link must be
    /// internally consistent. The page, queues, owning heap, and their backing storage must remain
    /// live and stable throughout the move.
    ///
    /// The caller must exclusively own local queue-link, queue-count, direct-cache, and page-link
    /// mutation for the operation; protocol atomic remote-free publication is permitted. The caller
    /// must retain that exclusivity while applying the corresponding full-queue flag transition
    /// after this helper returns. Allocator diagnostics must not unwind or incompatibly reenter
    /// page, queue, or heap mutation. This helper leaves the heap page count and the page's
    /// full-queue flag unchanged.
    pub(crate) unsafe fn enqueue_from(self, from: PageQueuePtr, page_ptr: PagePtr) {
        // SAFETY: the caller supplies two live compatible queues and their exactly
        // linked live page under exclusive local ownership. The initialized page
        // geometry, owning-heap association, and adjacent links remain stable
        // while this preflight snapshots the source position.
        let theap_ptr = unsafe {
            alloc_debug_assert!(from.as_ref().count() >= 1);
            #[cfg(debug_assertions)]
            {
                let bsize = page_ptr.as_live().block_size();
                let to_bsize = self.as_ref().block_size();
                let from_bsize = from.as_ref().block_size();
                alloc_debug_assert!(
                    (to_bsize == Some(bsize)
                        && (from_bsize == Some(bsize) || from.as_ref().is_full()))
                        || (from_bsize == Some(bsize) && self.as_ref().is_full())
                        || (page_ptr.as_live().is_huge()
                            && (self.as_ref().is_huge() || self.as_ref().is_full()))
                );
            }

            page_ptr.as_held().theap()
        };

        // SAFETY: the preflight snapshot describes the page's unique source
        // position, and the caller exclusively owns every affected source link,
        // source queue field, target count, and direct-cache publication. This
        // coherent epoch preserves the original unlink-then-count-transfer and
        // target-publication order.
        unsafe {
            if from.unlink_node(page_ptr) {
                alloc_debug_assert!(theap_ptr.contains_queue(from));
                theap_ptr.sync_direct_cache(from);
            }
            from.as_ref().decrement_count();

            self.as_ref().increment_count();
            if let Some(last) = self.as_ref().last() {
                alloc_debug_assert!(theap_ptr == last.as_held().theap());
            }
            if self.push_back_node(page_ptr) {
                theap_ptr.sync_direct_cache(self);
            }
        }
    }
}

impl PagePtr {
    /// Resolve the exact queue containing a non-abandoned page.
    ///
    /// # Safety
    /// `self` must be nonnull and point to live initialized non-abandoned page
    /// metadata linked exactly once in its owning live initialized thread heap's
    /// compatible normal, huge, or full queue. The page's owner association,
    /// classification, block size, geometry, backing, and forward/backward links,
    /// and the heap's complete queue table, selected queue endpoints/count, and
    /// finite linked chain must remain initialized, readable, live, and stable.
    /// The caller must hold current-thread local ownership or exclusive
    /// initialization/collection/teardown access and exclude concurrent local
    /// relink, owner/classification/geometry mutation, page/heap teardown, and
    /// incompatible diagnostic callback reentry. Protocol atomic remote-free
    /// publication is permitted. Any diagnostic callback and opaque argument
    /// reached by membership assertions must remain valid and must not unwind.
    #[inline]
    pub(crate) unsafe fn queue(self) -> PageQueuePtr {
        // SAFETY: the caller keeps the non-abandoned page, its owner heap, selected queue, and
        // complete finite link topology live and stable. Resolve the owner, derive the queue, then
        // validate exact membership in that order as one coherent non-owning lookup epoch.
        unsafe {
            let theap = self.as_held().theap();
            theap.page_queue_of(self)
        }
    }
}

impl ThreadHeapLocal<'_> {
    /// Link one detached page at the front or back of an owning heap queue.
    ///
    /// # Safety
    /// `self` must be the live locally exclusive owner of `queue` and `page`. `queue` must be a live
    /// initialized queue in that heap with consistent first/last links and count. `page` must be live,
    /// initialized, detached from every queue, absent from `queue`, owned by `self`, and block-size/
    /// classification compatible with `queue`. Every linked page and adjacent link, the heap direct
    /// cache and page count, and the page owner, class, flag, and link metadata must remain live and
    /// stable; the queue and heap counts must permit one increment. Local relinking, cache/count/flag
    /// mutation, and heap teardown are excluded; protocol atomic remote-free publication is permitted.
    /// Allocator diagnostics must remain valid, non-unwinding, and free of incompatible reentry.
    #[inline]
    unsafe fn push_page_internal(self, queue: PageQueuePtr, page: PagePtr, at_end: bool) {
        // SAFETY: the contract keeps the live page, owning heap, destination queue, classification,
        // and existing topology stable while this read-only preflight verifies the insertion domain.
        unsafe {
            alloc_debug_assert!(page.as_held().theap() == self.ptr());
            alloc_debug_assert!(!queue.contains(page));
            alloc_debug_assert!(
                queue
                    .as_ref()
                    .block_size()
                    .is_some_and(|sz| page.as_live().block_size() == sz)
                    || (page.as_live().is_huge() && queue.as_ref().is_huge())
                    || (page.as_live().is_in_full() && queue.as_ref().is_full())
            );
        }

        // SAFETY: the successful preflight and function contract give exclusive local ownership of
        // every affected link, flag, queue/count, cache, and heap-count field.
        unsafe {
            page.as_held().set_in_full(queue.as_ref().is_full());
            let front_changed = if at_end {
                queue.push_back_node(page)
            } else {
                queue.push_front_node(page);
                true
            };
            queue.as_ref().increment_count();
            if front_changed {
                self.ptr().sync_direct_cache(queue);
            }
            self.inc_page_count();
            model_event!(@lpage LPush, page, self.ptr().queue_index(queue), at_end);
            model_event!(@record_queue self.ptr(), queue);
        }
    }

    /// Link one detached page at the front of an owning heap queue.
    #[inline]
    pub(super) unsafe fn push_page_front(self, queue: PageQueuePtr, page: PagePtr) {
        unsafe { self.push_page_internal(queue, page, false) };
    }

    /// Link `page` at the end of its live normal queue and return the exact membership capability.
    ///
    /// # Safety
    /// `self` must be the live current-thread owner of `queue` and `page`, with exclusive local queue,
    /// direct-cache, page-count, and page-flag mutation. `queue` must be the live initialized normal
    /// queue in `self` compatible with the live active `page`; the page must be detached from every
    /// queue and absent from `queue`. Existing links/counts and all participating metadata and backing
    /// must remain live, initialized, and stable, and both counts must permit one increment. Protocol
    /// atomic remote-free publication is permitted. Diagnostics must not unwind or incompatibly
    /// reenter mutation of the participating page, queue, or heap.
    #[inline]
    pub(super) unsafe fn push_page_back(
        self,
        queue: NormalPageQueue,
        page: ActivePage<'_>,
    ) -> QueuedPage<'_, NormalQueue> {
        // SAFETY: the typed inputs and caller contract establish the unique detached active page and
        // its exact owning normal queue. The insertion completes before that capability is consumed
        // into the resulting queued-page witness.
        unsafe {
            self.push_page_internal(queue.ptr(), page.page(), true);
            QueuedPage::<NormalQueue>::new_unchecked(page, queue)
        }
    }

    /// Link `page` at the front of its live normal queue and return the exact membership capability.
    ///
    /// # Safety
    /// `self` must be the live current-thread owner of `queue` and `page`, with exclusive local queue,
    /// direct-cache, page-count, and page-flag mutation. `queue` must be the live initialized normal
    /// queue in `self` compatible with the live active `page`; the page must be detached from every
    /// queue and absent from `queue`. Existing links/counts and all participating metadata and backing
    /// must remain live, initialized, and stable, and both counts must permit one increment. Protocol
    /// atomic remote-free publication is permitted. Diagnostics must not unwind or incompatibly
    /// reenter mutation of the participating page, queue, or heap.
    #[cfg(test)]
    #[inline]
    unsafe fn push_page(
        self,
        queue: NormalPageQueue,
        page: ActivePage<'_>,
    ) -> QueuedPage<'_, NormalQueue> {
        // SAFETY: the typed inputs and caller contract establish the unique detached active page and
        // its exact owning normal queue. The insertion completes before that capability is consumed
        // into the resulting queued-page witness.
        unsafe {
            self.push_page_front(queue.ptr(), page.page());
            QueuedPage::<NormalQueue>::new_unchecked(page, queue)
        }
    }

    /// Refresh the direct-page cache entries represented by a normal queue's current front; an
    /// empty queue is represented by the empty page.
    #[inline]
    fn sync_direct_cache_typed(self, local_queue: LocalNormalQueue<'_>) {
        let queue = local_queue.queue();
        // SAFETY: the contract keeps this live normal queue's initialized block-size metadata readable
        // while excluding concurrent local queue mutation and heap teardown.
        let Some(block_size) = (unsafe { queue.ptr().as_ref().block_size() }) else {
            alloc_debug_assert!(false);
            return;
        };
        let size = block_size.get();
        if size > SMALL_SIZE_MAX {
            return;
        }

        // SAFETY: the caller keeps this live queue's initialized head link stable under exclusive
        // local queue mutation. Absence is preserved for the sentinel selection immediately below.
        let first = unsafe { queue.ptr().as_ref().first() };
        let page = first.unwrap_or_else(empty_page);

        let direct_idx = direct_bin_from_size(size);
        let idx = direct_idx.as_usize();
        let theap_ptr = self.ptr();
        // SAFETY: the caller keeps the full direct cache initialized and stable under exclusive local
        // mutation; this is the single cache-slot read before the equality fast return.
        let cached = unsafe { self.direct_page(direct_idx) };
        if cached == page {
            return;
        }

        let start =
            super::bins::direct_cache_start(bin_from_block_size(block_size).as_usize(), idx);

        alloc_debug_assert!(start <= idx);
        // SAFETY: `start <= idx`, and `direct_idx` witnesses `idx` is in the direct-cache domain.
        let direct_start = unsafe { DirectBin::new_unchecked(start as u16) };
        // SAFETY: the caller exclusively owns the live initialized direct cache; `direct_start` through
        // `direct_idx` is the bounded inclusive range for which the queue head or static sentinel is
        // suitable. This publication remains the final operation.
        unsafe {
            theap_ptr
                .as_ref()
                .fill_direct_pages(direct_start, direct_idx, page)
        };
    }
}

impl ThreadHeapPtr {
    /// # Safety
    /// `self` must point to a valid thread heap, and `pq` must be a queue pointer to compare against
    /// that heap's page queues.
    #[inline]
    unsafe fn contains_queue(self, pq: PageQueuePtr) -> bool {
        unsafe {
            let start = self.as_ref().page_queues_base();
            let end = start.add(BIN_FULL).addr();
            let queue = pq.as_ptr().addr();
            queue >= start.addr() && queue <= end
        }
    }

    /// # Safety
    /// `queue` must point into `self`'s page queue table.
    #[inline]
    pub(crate) unsafe fn queue_index(self, queue: PageQueuePtr) -> usize {
        unsafe { queue.as_ptr().offset_from(self.as_ref().page_queues_base()) as usize }
    }

    /// # Safety
    /// `self` must be valid, and `queue` must point to one of its page queues.
    unsafe fn sync_direct_cache(self, queue: PageQueuePtr) {
        let scope = ThreadScope::new();
        unsafe {
            alloc_debug_assert!(self.contains_queue(queue));
            if let Some(queue) = NormalPageQueue::new(queue) {
                let theap = ThreadHeapLocal::new_unchecked(&scope, self);
                theap.sync_direct_cache_typed(LocalNormalQueue::new_unchecked(theap, queue));
            }
        }
    }
}

impl<'h> QueuedPage<'h, NormalQueue> {
    /// # Safety
    /// `theap` must identify the live initialized locally owned heap that owns `self.page()`, under
    /// current-thread ownership or exclusive collection access. The page must be live, initialized,
    /// linked exactly once in its normal queue, not marked full, and block-size compatible with it.
    /// The queue's initialized block size and first/last links, every adjacent page link, the
    /// owning heap's complete page-queue array and direct cache, and the page's owner, class, flag,
    /// and link metadata must remain live, initialized, and internally consistent. Any preceding
    /// queue entries inspected to derive the direct-cache range must retain their initialized block
    /// sizes and array positions.
    ///
    /// The caller must exclusively own local queue-link and direct-cache mutation throughout the
    /// operation, and concurrent local relinking, cache mutation, and heap teardown are excluded;
    /// protocol atomic remote-free publication is permitted. Allocator diagnostics must remain
    /// valid, must not unwind, and must not incompatibly reenter page, queue, or heap mutation. If
    /// the page is already first, it is returned unchanged. Otherwise it is relinked at the front
    /// and the direct cache is updated; queue and heap page counts and the page's full flag are
    /// unchanged.
    #[inline]
    pub(super) unsafe fn move_to_front(self, theap: ThreadHeapLocal<'_>) -> Self {
        let page_ptr = self.held();
        let queue = self.normal_queue();
        let queue_ptr = queue.ptr();

        // SAFETY: the contract keeps the live page, its exact owning normal queue, heap
        // association, queue endpoints, and link metadata stable while this read-only preflight
        // verifies identity and snapshots the current queue front.
        let first = unsafe {
            alloc_debug_assert!(page_ptr.theap() == theap.ptr());
            queue_ptr.as_ref().first()
        };
        let Some(first) = first else {
            alloc_debug_assert!(false);
            return self;
        };
        if first == page_ptr.ptr() {
            return self;
        }

        // SAFETY: the successful preflight and function contract give exclusive local ownership of
        // the page, both affected adjacent links, the queue endpoints, and the owning heap's direct
        // cache. This single mutation epoch preserves the original unlink, tail repair, front-link,
        // front publication, then cache-publication order without changing either count or the full
        // flag. The typed witness remains the sole membership capability for the same page and queue.
        unsafe {
            alloc_debug_assert!(first.queue_prev().is_none());
            if page_ptr.ptr().queue_prev().is_none() {
                alloc_debug_assert!(false);
                return self;
            }
            // The page moves to the front, so the cache is synced unconditionally below.
            let _ = queue_ptr.unlink_node(page_ptr.ptr());
            queue_ptr.push_front_node(page_ptr.ptr());
            theap.sync_direct_cache_typed(LocalNormalQueue::new_unchecked(theap, queue));

            alloc_debug_assert!(queue_ptr.as_ref().first() == Some(page_ptr.ptr()));
            self
        }
    }
}

#[cfg(test)]
mod tests {
    use core::mem::MaybeUninit;
    use core::ptr::{self, NonNull};

    use super::*;
    use crate::allocator::page::empty_page;
    use crate::allocator::page::{Page, PageFlags, PageOwnerId, PageThreadId, ThreadId};
    use crate::allocator::scalar::Bin;
    use crate::allocator::thread_heap::ThreadHeap;

    #[test]
    fn remove_detaches_middle_head_tail_sole_and_full_pages() {
        let scope = ThreadScope::new();
        let mut theap = MaybeUninit::<ThreadHeap>::zeroed();
        let mut pages = [const { MaybeUninit::<Page>::zeroed() }; 5];

        // SAFETY: the stack-local heap initializes its queue table, direct cache, and page count.
        // The five stack-local pages initialize the owner, class, flags, and exact queue links used
        // by the normal middle/head/tail/sole sequence and sole full-queue case. The heap, queues,
        // pages, and every exclusively mutated field remain live throughout each removal.
        unsafe {
            let theap = theap.as_mut_ptr();
            ThreadHeapPtr::new_unchecked(theap).init_queues_for_test();
            ThreadHeapPtr::new_unchecked(theap)
                .as_ref()
                .set_page_count(5);

            let block_size = BlockSize::new_unchecked(64);
            let thread_id = ThreadId::new(8)
                .expect("fixture thread id must not overlap page flag bits")
                .get();
            let normal =
                ThreadHeapPtr::new_unchecked(theap)
                    .as_ref()
                    .page_queue(Bin::new_unchecked(
                        (bin_from_block_size(block_size).as_usize()) as u16,
                    ));
            let full = ThreadHeapPtr::new_unchecked(theap)
                .as_ref()
                .page_queue(Bin::new_unchecked((BIN_FULL) as u16));
            let page_ptrs = pages.each_mut().map(|page| {
                let page = page.as_mut_ptr();
                (*page).theap.set(NonNull::new(theap));
                (*page).block_size = block_size.get();
                let page_ptr = PagePtr::new_unchecked(page);
                page_ptr.thread_id_cell().store_raw(thread_id);
                page_ptr
            });
            let [first, middle, remaining, tail, full_page] = page_ptrs;

            first.set_queue_prev(None);
            first.set_queue_next(Some(middle));
            middle.set_queue_prev(Some(first));
            middle.set_queue_next(Some(remaining));
            remaining.set_queue_prev(Some(middle));
            remaining.set_queue_next(Some(tail));
            tail.set_queue_prev(Some(remaining));
            tail.set_queue_next(None);
            normal.as_ref().set_first(Some(first));
            normal.as_ref().set_last(Some(tail));
            normal.as_ref().set_count(4);

            let owner = ThreadHeapLocal::new_unchecked(&scope, ThreadHeapPtr::new_unchecked(theap));
            let normal_queue = NormalPageQueue::new_unchecked(normal);
            owner.sync_direct_cache_typed(LocalNormalQueue::new_unchecked(owner, normal_queue));
            let direct_idx = direct_bin_from_size(block_size.get());

            normal.remove(middle);
            assert_eq!(normal.as_ref().first(), Some(first));
            assert_eq!(normal.as_ref().last(), Some(tail));
            assert_eq!(normal.as_ref().count(), 3);
            assert_eq!(first.queue_prev(), None);
            assert_eq!(first.queue_next(), Some(remaining));
            assert_eq!(remaining.queue_prev(), Some(first));
            assert_eq!(remaining.queue_next(), Some(tail));
            assert_eq!(tail.queue_prev(), Some(remaining));
            assert_eq!(tail.queue_next(), None);
            assert_eq!(middle.queue_prev(), None);
            assert_eq!(middle.queue_next(), None);
            assert!(!middle.as_live().is_in_full());
            assert_eq!(owner.direct_page(direct_idx), first);
            assert_eq!(ThreadHeapPtr::new_unchecked(theap).as_ref().page_count(), 4);

            normal.remove(first);
            assert_eq!(normal.as_ref().first(), Some(remaining));
            assert_eq!(normal.as_ref().last(), Some(tail));
            assert_eq!(normal.as_ref().count(), 2);
            assert_eq!(first.queue_prev(), None);
            assert_eq!(first.queue_next(), None);
            assert_eq!(remaining.queue_prev(), None);
            assert_eq!(remaining.queue_next(), Some(tail));
            assert_eq!(tail.queue_prev(), Some(remaining));
            assert_eq!(tail.queue_next(), None);
            assert_eq!(owner.direct_page(direct_idx), remaining);
            assert_eq!(ThreadHeapPtr::new_unchecked(theap).as_ref().page_count(), 3);

            normal.remove(tail);
            assert_eq!(normal.as_ref().first(), Some(remaining));
            assert_eq!(normal.as_ref().last(), Some(remaining));
            assert_eq!(normal.as_ref().count(), 1);
            assert_eq!(remaining.queue_prev(), None);
            assert_eq!(remaining.queue_next(), None);
            assert_eq!(tail.queue_prev(), None);
            assert_eq!(tail.queue_next(), None);
            assert_eq!(owner.direct_page(direct_idx), remaining);
            assert_eq!(ThreadHeapPtr::new_unchecked(theap).as_ref().page_count(), 2);

            normal.remove(remaining);
            assert_eq!(normal.as_ref().first(), None);
            assert_eq!(normal.as_ref().last(), None);
            assert_eq!(normal.as_ref().count(), 0);
            assert_eq!(remaining.queue_prev(), None);
            assert_eq!(remaining.queue_next(), None);
            assert_eq!(owner.direct_page(direct_idx), empty_page());
            assert_eq!(ThreadHeapPtr::new_unchecked(theap).as_ref().page_count(), 1);

            full_page.as_held().set_in_full(true);
            full_page.set_queue_prev(None);
            full_page.set_queue_next(None);
            full.as_ref().set_first(Some(full_page));
            full.as_ref().set_last(Some(full_page));
            full.as_ref().set_count(1);

            full.remove(full_page);
            assert_eq!(full.as_ref().first(), None);
            assert_eq!(full.as_ref().last(), None);
            assert_eq!(full.as_ref().count(), 0);
            assert_eq!(full_page.queue_prev(), None);
            assert_eq!(full_page.queue_next(), None);
            assert!(!full_page.as_live().is_in_full());
            assert_eq!(ThreadHeapPtr::new_unchecked(theap).as_ref().page_count(), 0);
        }
    }

    #[test]
    fn push_front_and_tail_publish_empty_and_nonempty_queues() {
        let scope = ThreadScope::new();
        let mut theap = MaybeUninit::<ThreadHeap>::zeroed();
        let mut pages = [const { MaybeUninit::<Page>::zeroed() }; 4];

        // SAFETY: the stack-local heap initializes its queue table, direct cache, and page count.
        // Each stack-local page initializes the owner, normal block-size class, flags, and detached
        // links required by the insertion contract. The heap, both queues, all four pages, and their
        // exclusively owned metadata remain live through the empty and nonempty front/tail cases.
        unsafe {
            let theap = theap.as_mut_ptr();
            ThreadHeapPtr::new_unchecked(theap).init_queues_for_test();

            let front_size = BlockSize::new_unchecked(64);
            let tail_size = BlockSize::new_unchecked(128);
            let thread_id = ThreadId::new(8)
                .expect("fixture thread id must not overlap page flag bits")
                .get();
            let front =
                ThreadHeapPtr::new_unchecked(theap)
                    .as_ref()
                    .page_queue(Bin::new_unchecked(
                        (bin_from_block_size(front_size).as_usize()) as u16,
                    ));
            let tail = ThreadHeapPtr::new_unchecked(theap)
                .as_ref()
                .page_queue(Bin::new_unchecked(
                    (bin_from_block_size(tail_size).as_usize()) as u16,
                ));
            let page_ptrs = pages.each_mut().map(|page| {
                let page = page.as_mut_ptr();
                (*page).theap.set(NonNull::new(theap));
                let page_ptr = PagePtr::new_unchecked(page);
                page_ptr.thread_id_cell().store_raw(thread_id);
                page_ptr
            });
            page_ptrs[..2]
                .iter()
                .for_each(|page| (*page.as_ptr()).block_size = front_size.get());
            page_ptrs[2..]
                .iter()
                .for_each(|page| (*page.as_ptr()).block_size = tail_size.get());
            let [front_first, front_second, tail_first, tail_second] = page_ptrs;

            let owner = ThreadHeapLocal::new_unchecked(&scope, ThreadHeapPtr::new_unchecked(theap));
            let front_queue = NormalPageQueue::new_unchecked(front);
            let tail_queue = NormalPageQueue::new_unchecked(tail);

            let _ = owner.push_page(front_queue, ActivePage::new_unchecked(front_first));
            assert_eq!(front.as_ref().first(), Some(front_first));
            assert_eq!(front.as_ref().last(), Some(front_first));
            assert_eq!(front.as_ref().count(), 1);
            assert_eq!(front_first.queue_prev(), None);
            assert_eq!(front_first.queue_next(), None);
            assert!(!front_first.as_live().is_in_full());
            assert_eq!(
                owner.direct_page(direct_bin_from_size(front_size.get())),
                front_first
            );
            assert_eq!(ThreadHeapPtr::new_unchecked(theap).as_ref().page_count(), 1);

            let _ = owner.push_page(front_queue, ActivePage::new_unchecked(front_second));
            assert_eq!(front.as_ref().first(), Some(front_second));
            assert_eq!(front.as_ref().last(), Some(front_first));
            assert_eq!(front.as_ref().count(), 2);
            assert_eq!(front_second.queue_prev(), None);
            assert_eq!(front_second.queue_next(), Some(front_first));
            assert_eq!(front_first.queue_prev(), Some(front_second));
            assert_eq!(front_first.queue_next(), None);
            assert!(!front_second.as_live().is_in_full());
            assert_eq!(
                owner.direct_page(direct_bin_from_size(front_size.get())),
                front_second
            );
            assert_eq!(ThreadHeapPtr::new_unchecked(theap).as_ref().page_count(), 2);

            let _ = owner.push_page_back(tail_queue, ActivePage::new_unchecked(tail_first));
            assert_eq!(tail.as_ref().first(), Some(tail_first));
            assert_eq!(tail.as_ref().last(), Some(tail_first));
            assert_eq!(tail.as_ref().count(), 1);
            assert_eq!(tail_first.queue_prev(), None);
            assert_eq!(tail_first.queue_next(), None);
            assert!(!tail_first.as_live().is_in_full());
            assert_eq!(
                owner.direct_page(direct_bin_from_size(tail_size.get())),
                tail_first
            );
            assert_eq!(ThreadHeapPtr::new_unchecked(theap).as_ref().page_count(), 3);

            let _ = owner.push_page_back(tail_queue, ActivePage::new_unchecked(tail_second));
            assert_eq!(tail.as_ref().first(), Some(tail_first));
            assert_eq!(tail.as_ref().last(), Some(tail_second));
            assert_eq!(tail.as_ref().count(), 2);
            assert_eq!(tail_first.queue_prev(), None);
            assert_eq!(tail_first.queue_next(), Some(tail_second));
            assert_eq!(tail_second.queue_prev(), Some(tail_first));
            assert_eq!(tail_second.queue_next(), None);
            assert!(!tail_second.as_live().is_in_full());
            assert_eq!(
                owner.direct_page(direct_bin_from_size(tail_size.get())),
                tail_first
            );
            assert_eq!(ThreadHeapPtr::new_unchecked(theap).as_ref().page_count(), 4);
        }
    }

    #[test]
    fn enqueue_from_transfers_links_counts_and_preserves_full_flag() {
        let scope = ThreadScope::new();
        let mut theap = MaybeUninit::<ThreadHeap>::zeroed();
        let mut pages = [const { MaybeUninit::<Page>::zeroed() }; 3];

        // SAFETY: the stack-local heap embeds both queues, and the three
        // stack-local pages initialize every owner, class, flag, and link field
        // read or written by the queue-transfer operation. The fixture remains
        // exclusively owned and live through both transfers.
        unsafe {
            let theap = theap.as_mut_ptr();
            ThreadHeapPtr::new_unchecked(theap).init_queues_for_test();
            ThreadHeapPtr::new_unchecked(theap)
                .as_ref()
                .set_page_count(3);

            let block_size = BlockSize::new_unchecked(64);
            let thread_id = ThreadId::new(8)
                .expect("fixture thread id must not overlap page flag bits")
                .get();
            let normal =
                ThreadHeapPtr::new_unchecked(theap)
                    .as_ref()
                    .page_queue(Bin::new_unchecked(
                        (bin_from_block_size(block_size).as_usize()) as u16,
                    ));
            let full = ThreadHeapPtr::new_unchecked(theap)
                .as_ref()
                .page_queue(Bin::new_unchecked((BIN_FULL) as u16));
            let page_ptrs = pages.each_mut().map(|page| {
                let page = page.as_mut_ptr();
                (*page).theap.set(NonNull::new(theap));
                (*page).block_size = block_size.get();
                let page_ptr = PagePtr::new_unchecked(page);
                page_ptr.thread_id_cell().store_raw(thread_id);
                page_ptr
            });
            let [first, middle, last] = page_ptrs;

            first.set_queue_prev(None);
            first.set_queue_next(Some(middle));
            middle.set_queue_prev(Some(first));
            middle.set_queue_next(Some(last));
            last.set_queue_prev(Some(middle));
            last.set_queue_next(None);
            normal.as_ref().set_first(Some(first));
            normal.as_ref().set_last(Some(last));
            normal.as_ref().set_count(3);
            let normal_queue = NormalPageQueue::new_unchecked(normal);
            let owner = ThreadHeapLocal::new_unchecked(&scope, ThreadHeapPtr::new_unchecked(theap));
            owner.sync_direct_cache_typed(LocalNormalQueue::new_unchecked(owner, normal_queue));
            let direct_idx = direct_bin_from_size(block_size.get());

            full.enqueue_from(normal, middle);

            assert_eq!(normal.as_ref().first(), Some(first));
            assert_eq!(normal.as_ref().last(), Some(last));
            assert_eq!(normal.as_ref().count(), 2);
            assert_eq!(first.queue_prev(), None);
            assert_eq!(first.queue_next(), Some(last));
            assert_eq!(last.queue_prev(), Some(first));
            assert_eq!(last.queue_next(), None);
            assert_eq!(full.as_ref().first(), Some(middle));
            assert_eq!(full.as_ref().last(), Some(middle));
            assert_eq!(full.as_ref().count(), 1);
            assert_eq!(middle.queue_prev(), None);
            assert_eq!(middle.queue_next(), None);
            assert!(!middle.as_live().is_in_full());
            assert_eq!(owner.direct_page(direct_idx), first);
            assert_eq!(ThreadHeapPtr::new_unchecked(theap).as_ref().page_count(), 3);

            middle.as_held().set_in_full(true);
            normal.enqueue_from(full, middle);

            assert_eq!(full.as_ref().first(), None);
            assert_eq!(full.as_ref().last(), None);
            assert_eq!(full.as_ref().count(), 0);
            assert_eq!(normal.as_ref().first(), Some(first));
            assert_eq!(normal.as_ref().last(), Some(middle));
            assert_eq!(normal.as_ref().count(), 3);
            assert_eq!(first.queue_prev(), None);
            assert_eq!(first.queue_next(), Some(last));
            assert_eq!(last.queue_prev(), Some(first));
            assert_eq!(last.queue_next(), Some(middle));
            assert_eq!(middle.queue_prev(), Some(last));
            assert_eq!(middle.queue_next(), None);
            assert!(middle.as_live().is_in_full());
            assert_eq!(owner.direct_page(direct_idx), first);
            assert_eq!(ThreadHeapPtr::new_unchecked(theap).as_ref().page_count(), 3);
            middle.as_held().set_in_full(false);
        }
    }

    #[test]
    fn move_to_front_relinks_without_changing_counts_or_flags() {
        let scope = ThreadScope::new();
        let mut theap = MaybeUninit::<ThreadHeap>::zeroed();
        let mut pages = [const { MaybeUninit::<Page>::zeroed() }; 3];

        unsafe {
            let theap = theap.as_mut_ptr();
            ThreadHeapPtr::new_unchecked(theap).init_queues_for_test();
            ThreadHeapPtr::new_unchecked(theap)
                .as_ref()
                .set_page_count(3);

            let block_size = BlockSize::new_unchecked(64);
            let thread_id = ThreadId::new(8)
                .expect("fixture thread id must not overlap page flag bits")
                .get();
            let bin = bin_from_block_size(block_size);
            let queue = ThreadHeapPtr::new_unchecked(theap)
                .as_ref()
                .page_queue(Bin::new_unchecked((bin.as_usize()) as u16));
            let page_ptrs = pages.each_mut().map(|page| {
                let page = page.as_mut_ptr();
                (*page).theap.set(NonNull::new(theap));
                (*page).block_size = block_size.get();
                let page_ptr = PagePtr::new_unchecked(page);
                page_ptr.thread_id_cell().store_raw(thread_id);
                page_ptr
            });
            let [first, middle, last] = page_ptrs;

            first.set_queue_prev(None);
            first.set_queue_next(Some(middle));
            middle.set_queue_prev(Some(first));
            middle.set_queue_next(Some(last));
            last.set_queue_prev(Some(middle));
            last.set_queue_next(None);
            queue.as_ref().set_first(Some(first));
            queue.as_ref().set_last(Some(last));
            queue.as_ref().set_count(3);

            let normal = NormalPageQueue::new_unchecked(queue);
            let direct_idx = direct_bin_from_size(block_size.get());
            let active = ActivePage::new_unchecked(middle);
            let queued = QueuedPage::try_queue(active, normal)
                .expect("middle page is linked in the normal queue");
            let owner = ThreadHeapLocal::new_unchecked(&scope, ThreadHeapPtr::new_unchecked(theap));
            let _ = queued.move_to_front(owner);

            assert_eq!(queue.as_ref().first(), Some(middle));
            assert_eq!(queue.as_ref().last(), Some(last));
            assert_eq!(middle.queue_prev(), None);
            assert_eq!(middle.queue_next(), Some(first));
            assert_eq!(first.queue_prev(), Some(middle));
            assert_eq!(first.queue_next(), Some(last));
            assert_eq!(last.queue_prev(), Some(first));
            assert_eq!(last.queue_next(), None);
            assert_eq!(queue.as_ref().count(), 3);
            assert_eq!(ThreadHeapPtr::new_unchecked(theap).as_ref().page_count(), 3);
            assert_eq!(first.thread_id_cell().load().raw(), thread_id);
            assert_eq!(middle.thread_id_cell().load().raw(), thread_id);
            assert_eq!(last.thread_id_cell().load().raw(), thread_id);
            assert_eq!(owner.direct_page(direct_idx), middle);

            let active = ActivePage::new_unchecked(last);
            let queued = QueuedPage::try_queue(active, normal)
                .expect("last page remains linked in the normal queue");
            let _ = queued.move_to_front(owner);

            assert_eq!(queue.as_ref().first(), Some(last));
            assert_eq!(queue.as_ref().last(), Some(first));
            assert_eq!(last.queue_prev(), None);
            assert_eq!(last.queue_next(), Some(middle));
            assert_eq!(middle.queue_prev(), Some(last));
            assert_eq!(middle.queue_next(), Some(first));
            assert_eq!(first.queue_prev(), Some(middle));
            assert_eq!(first.queue_next(), None);
            assert_eq!(queue.as_ref().count(), 3);
            assert_eq!(ThreadHeapPtr::new_unchecked(theap).as_ref().page_count(), 3);
            assert_eq!(first.thread_id_cell().load().raw(), thread_id);
            assert_eq!(middle.thread_id_cell().load().raw(), thread_id);
            assert_eq!(last.thread_id_cell().load().raw(), thread_id);
            assert_eq!(owner.direct_page(direct_idx), last);

            let active = ActivePage::new_unchecked(last);
            let queued = QueuedPage::try_queue(active, normal)
                .expect("front page remains linked in the normal queue");
            let _ = queued.move_to_front(owner);

            assert_eq!(queue.as_ref().first(), Some(last));
            assert_eq!(queue.as_ref().last(), Some(first));
            assert_eq!(last.queue_prev(), None);
            assert_eq!(last.queue_next(), Some(middle));
            assert_eq!(middle.queue_prev(), Some(last));
            assert_eq!(middle.queue_next(), Some(first));
            assert_eq!(first.queue_prev(), Some(middle));
            assert_eq!(first.queue_next(), None);
            assert_eq!(queue.as_ref().count(), 3);
            assert_eq!(ThreadHeapPtr::new_unchecked(theap).as_ref().page_count(), 3);
            assert_eq!(first.thread_id_cell().load().raw(), thread_id);
            assert_eq!(middle.thread_id_cell().load().raw(), thread_id);
            assert_eq!(last.thread_id_cell().load().raw(), thread_id);
            assert_eq!(owner.direct_page(direct_idx), last);
        }
    }

    fn fixture_page_thread_id(flags: PageFlags) -> usize {
        let owner = ThreadId::new(0x1000).expect("valid fixture thread id");
        PageThreadId::from_parts(PageOwnerId::Thread(owner), flags).raw()
    }

    fn with_queue(kind: PageQueueKind, f: impl FnOnce(PageQueuePtr)) {
        let mut queue = PageQueue::empty(kind);
        unsafe {
            f(PageQueuePtr::new_unchecked(ptr::addr_of_mut!(queue)));
        }
    }

    fn with_page_in_queue(
        queue_kind: PageQueueKind,
        page_block_size: usize,
        linked: bool,
        f: impl FnOnce(PagePtr, PageQueuePtr),
    ) {
        let mut page = MaybeUninit::<Page>::zeroed();
        let page_raw = page.as_mut_ptr();
        let mut queue = PageQueue {
            first: Cell::new(if linked { NonNull::new(page_raw) } else { None }),
            last: Cell::new(if linked { NonNull::new(page_raw) } else { None }),
            count: Cell::new(usize::from(linked)),
            kind: queue_kind,
        };
        let queue_raw = ptr::addr_of_mut!(queue);
        unsafe {
            let page_ptr = PagePtr::new_unchecked(page_raw);
            (*page_raw).block_size = page_block_size;
            page_ptr
                .thread_id_cell()
                .store_raw(fixture_page_thread_id(PageFlags::new(0).unwrap()));
            f(page_ptr, PageQueuePtr::new_unchecked(queue_raw));
        }
    }

    #[test]
    fn normal_queue_constructor_accepts_initialized_non_special_queues() {
        with_queue(PageQueueKind::normal(64).unwrap(), |queue| {
            let normal = unsafe { NormalPageQueue::new(queue) }
                .expect("ordinary block-size queue should be normal");
            assert_eq!(normal.ptr().as_ptr(), queue.as_ptr());
            assert!(unsafe { HugePageQueue::new(queue) }.is_none());
            assert!(unsafe { FullPageQueue::new(queue) }.is_none());
        });
    }

    #[test]
    fn special_queue_constructors_accept_only_matching_queue_kinds() {
        with_queue(PageQueueKind::Huge, |queue| {
            assert!(unsafe { NormalPageQueue::new(queue) }.is_none());
            assert!(unsafe { NormalPageQueue::new_non_full(queue) }.is_some());
            let huge = unsafe { HugePageQueue::new(queue) }.expect("huge queue should be huge");
            assert_eq!(huge.ptr().as_ptr(), queue.as_ptr());
            assert!(unsafe { FullPageQueue::new(queue) }.is_none());
        });

        with_queue(PageQueueKind::Full, |queue| {
            assert!(unsafe { NormalPageQueue::new(queue) }.is_none());
            assert!(unsafe { NormalPageQueue::new_non_full(queue) }.is_none());
            assert!(unsafe { HugePageQueue::new(queue) }.is_none());
            let full = unsafe { FullPageQueue::new(queue) }.expect("full queue should be full");
            assert_eq!(full.ptr().as_ptr(), queue.as_ptr());
        });
    }

    #[test]
    fn page_queue_kind_normal_rejects_zero_and_oversized_block_sizes() {
        assert!(PageQueueKind::normal(0).is_none());
        assert!(PageQueueKind::normal(u32::MAX as usize + 1).is_none());
        assert!(PageQueueKind::normal(LARGE_MAX_OBJ_SIZE).is_some());
        with_queue(
            PageQueueKind::normal(LARGE_MAX_OBJ_SIZE + 8).unwrap(),
            |queue| {
                assert!(unsafe { NormalPageQueue::new(queue) }.is_none());
            },
        );
    }

    #[test]
    fn queued_normal_page_requires_page_linked_in_normal_queue() {
        let normal64 = PageQueueKind::normal(64).unwrap();
        with_page_in_queue(normal64, 64, true, |page, queue| {
            let active = unsafe { ActivePage::new_unchecked(page) };
            let normal = unsafe { NormalPageQueue::new(queue) }.expect("normal queue");
            let queued = unsafe { QueuedPage::<NormalQueue>::try_queue(active, normal) }
                .expect("linked page");
            assert_eq!(queued.page().as_ptr(), page.as_ptr());
            assert_eq!(queued.queue.as_ptr(), queue.as_ptr());
        });

        with_page_in_queue(normal64, 64, false, |page, queue| {
            let active = unsafe { ActivePage::new_unchecked(page) };
            let normal = unsafe { NormalPageQueue::new(queue) }.expect("normal queue");
            let active = unsafe { QueuedPage::<NormalQueue>::try_queue(active, normal) }
                .expect_err("unlinked page is returned");
            assert_eq!(active.page().as_ptr(), page.as_ptr());
        });

        with_page_in_queue(normal64, 128, true, |page, queue| {
            let active = unsafe { ActivePage::new_unchecked(page) };
            let normal = unsafe { NormalPageQueue::new(queue) }.expect("normal queue");
            assert!(unsafe { QueuedPage::<NormalQueue>::try_queue(active, normal) }.is_err());
        });

        let page_huge_size = LARGE_MAX_OBJ_SIZE + 1;
        with_page_in_queue(PageQueueKind::Huge, page_huge_size, true, |page, queue| {
            unsafe {
                (*page.as_ptr()).capacity.set(1);
                (*page.as_ptr()).reserved = 1;
            }
            let active = unsafe { ActivePage::new_unchecked(page) };
            let normal = unsafe { NormalPageQueue::new_unchecked(queue) };
            let queued =
                unsafe { QueuedPage::<NormalQueue>::try_queue(active, normal) }.expect("huge page");
            assert_eq!(queued.page().as_ptr(), page.as_ptr());
            assert_eq!(queued.queue.as_ptr(), queue.as_ptr());
        });
    }

    #[test]
    fn queued_full_page_requires_page_linked_in_full_queue() {
        let mut page = MaybeUninit::<Page>::zeroed();
        let mut theap = MaybeUninit::<ThreadHeap>::zeroed();
        unsafe {
            let page_raw = page.as_mut_ptr();
            let theap_raw = theap.as_mut_ptr();
            // Gives the full bin's queue its kind, which is fixed from then on.
            ThreadHeapPtr::new_unchecked(theap_raw).init_queues_for_test();
            let queue_raw = ThreadHeapPtr::new_unchecked(theap_raw)
                .as_ref()
                .page_queue(Bin::new_unchecked(BIN_FULL as u16))
                .as_ptr();
            let page_ptr = PagePtr::new_unchecked(page_raw);
            (*page_raw).theap.set(NonNull::new(theap_raw));
            page_ptr
                .thread_id_cell()
                .store_raw(fixture_page_thread_id(PageFlags::IN_FULL_QUEUE));
            (*queue_raw).first.set(NonNull::new(page_raw));
            (*queue_raw).last.set(NonNull::new(page_raw));
            (*queue_raw).count.set(1);
            let queue_ptr = PageQueuePtr::new_unchecked(queue_raw);
            let full_page = FullPage::new_unchecked(page_ptr);
            let full_queue = FullPageQueue::new(queue_ptr).expect("full queue");
            let queued = QueuedPage::<FullQueue>::new_unchecked(full_page, full_queue);
            assert_eq!(queued.page().as_ptr(), page_raw);
            assert_eq!(queued.queue.as_ptr(), queue_raw);
        }

        with_page_in_queue(PageQueueKind::Full, 64, true, |page, queue| {
            unsafe {
                page.thread_id_cell()
                    .store_raw(fixture_page_thread_id(PageFlags::IN_FULL_QUEUE));
            }
            let full_page = unsafe { FullPage::new_unchecked(page) };
            let full_queue = unsafe { FullPageQueue::new(queue) }.expect("full queue");
            let queued = unsafe { QueuedPage::<FullQueue>::try_queue_full(full_page, full_queue) }
                .expect("linked page");
            assert_eq!(queued.page().as_ptr(), page.as_ptr());
            assert_eq!(queued.queue.as_ptr(), queue.as_ptr());
        });

        with_page_in_queue(PageQueueKind::Full, 64, true, |page, linked_queue| {
            unsafe {
                page.thread_id_cell()
                    .store_raw(fixture_page_thread_id(PageFlags::IN_FULL_QUEUE));
            }
            with_queue(PageQueueKind::Full, |other_queue| {
                let full_page = unsafe { FullPage::new_unchecked(page) };
                let other_full = unsafe { FullPageQueue::new(other_queue) }.expect("full queue");
                let full_page =
                    unsafe { QueuedPage::<FullQueue>::try_queue_full(full_page, other_full) }
                        .expect_err("page linked in a different full queue is returned");
                assert_eq!(full_page.page().as_ptr(), page.as_ptr());
                assert_ne!(linked_queue.as_ptr(), other_queue.as_ptr());
            });
        });
    }

    /// Every link operation from every queue state four pages can be in,
    /// against a `Vec` model of the queue. A state is fully described by the
    /// order of its pages (the check below compares every link and both
    /// endpoints), so covering each state covers every sequence of operations.
    #[test]
    fn link_operations_match_a_vec_model_in_every_state_of_four_pages() {
        const PAGES: usize = 4;
        let mut storage = [const { MaybeUninit::<Page>::zeroed() }; PAGES];
        // SAFETY: the address of an array element is not null.
        let pages = storage
            .each_mut()
            .map(|page| unsafe { PagePtr::new_unchecked(page.as_mut_ptr()) });
        let storage = PageQueue::empty(PageQueueKind::Full);
        // SAFETY: as above; the queue's fields are cells.
        let queue = unsafe { PageQueuePtr::new_unchecked(ptr::from_ref(&storage).cast_mut()) };

        // Lays the queue out as `model` says, without the operations under test.
        // SAFETY (all three closures): the pages and the queue are this test's own.
        let rebuild = |model: &[usize]| unsafe {
            for page in pages {
                page.set_queue_prev(None);
                page.set_queue_next(None);
            }
            for pair in model.windows(2) {
                pages[pair[0]].set_queue_next(Some(pages[pair[1]]));
                pages[pair[1]].set_queue_prev(Some(pages[pair[0]]));
            }
            queue.as_ref().set_first(model.first().map(|&i| pages[i]));
            queue.as_ref().set_last(model.last().map(|&i| pages[i]));
        };
        let check = |model: &[usize]| unsafe {
            assert_eq!(queue.as_ref().first(), model.first().map(|&i| pages[i]));
            assert_eq!(queue.as_ref().last(), model.last().map(|&i| pages[i]));
            let forward: Vec<PagePtr> = queue.iter().collect();
            let expected: Vec<PagePtr> = model.iter().map(|&i| pages[i]).collect();
            assert_eq!(forward, expected);
            for (at, &i) in model.iter().enumerate() {
                let before = at.checked_sub(1).map(|at| pages[model[at]]);
                let after = model.get(at + 1).map(|&i| pages[i]);
                assert_eq!(
                    (pages[i].queue_prev(), pages[i].queue_next()),
                    (before, after)
                );
            }
            for (i, page) in pages.iter().enumerate() {
                if !model.contains(&i) {
                    assert_eq!((page.queue_prev(), page.queue_next()), (None, None));
                }
            }
        };

        let mut seen = vec![Vec::<usize>::new()];
        let mut next = 0;
        let mut transitions = 0;
        while next < seen.len() {
            let model = seen[next].clone();
            next += 1;
            for (i, &page) in pages.iter().enumerate() {
                let mut results = Vec::new();
                if let Some(at) = model.iter().position(|&queued| queued == i) {
                    rebuild(&model);
                    // SAFETY: the page is linked in the queue.
                    let first_changed = unsafe { queue.unlink_node(page) };
                    assert_eq!(first_changed, at == 0);
                    let mut after = model.clone();
                    after.remove(at);
                    check(&after);
                    results.push(after);
                } else {
                    rebuild(&model);
                    // SAFETY: the page is linked nowhere.
                    unsafe { queue.push_front_node(page) };
                    let mut after = model.clone();
                    after.insert(0, i);
                    check(&after);
                    results.push(after);

                    rebuild(&model);
                    // SAFETY: as above.
                    let first_changed = unsafe { queue.push_back_node(page) };
                    assert_eq!(first_changed, model.is_empty());
                    let mut after = model.clone();
                    after.push(i);
                    check(&after);
                    results.push(after);
                }
                for after in results {
                    transitions += 1;
                    if !seen.contains(&after) {
                        seen.push(after);
                    }
                }
            }
        }
        // Ordered selections of 0 to 4 pages out of 4: 1 + 4 + 12 + 24 + 24.
        assert_eq!(seen.len(), 65);
        assert_eq!(transitions, 324);
    }
}
