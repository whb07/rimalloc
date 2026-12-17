//! Per-thread local data (`Tld`, `TldPtr`) and thread-local heap (`ThreadHeap`, `ThreadHeapPtr`, `ThreadHeapLocal`).

use core::marker::PhantomData;
use core::mem::size_of;
use core::ops::ControlFlow;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

#[cfg(feature = "guarded")]
use crate::allocator::alloc::GuardedSampler;
use crate::allocator::arena::{PurgeMode, VisitScope, meta};
use crate::allocator::config::{BIN_COUNT, BIN_FULL, PAGES_DIRECT};
use crate::allocator::heap::{HeapMeta, HeapPtr, Subproc};
use crate::allocator::init::{default_theap, empty_page, empty_theap, subproc_stats};
use crate::allocator::memid::MemId;
use crate::allocator::model_trace::model_event;
use crate::allocator::options::{error_message, warning_message};
use crate::allocator::page::{
    AvailablePage, FullPageQueue, LocalClass, LocalPage, NormalPageQueue, Page, PagePtr, PageQueue,
    PageQueuePtr, ThreadId, direct_bin_from_padded,
};
use crate::allocator::ptr::define_ptr_wrapper;
use crate::allocator::scalar::{
    Bin, DiagnosticError, DirectBin, EffectiveSize, NumaNode, PaddedSize, PageFullRetain,
};
use crate::allocator::stats::{AtomicStatCounter, LocalStats};
use crate::internal::alloc_debug_assert;
use crate::internal::atomic::AllocMutex;
use crate::internal::intrusive::{IntrusiveLinks, IntrusiveList, Link};
use crate::internal::random::RandomCtx;
use crate::pal::memcpy_fast;

/// Per-thread local data.
#[repr(C)]
pub struct Tld {
    thread_id: usize,
    thread_seq: usize,
    numa_node: NumaNode,
    subproc: Option<NonNull<Subproc>>,
    theaps: AllocMutex<IntrusiveList<TldThreadLinks>>,
    is_in_threadpool: bool,
    memid: MemId,
}

#[repr(C)]
pub struct ThreadHeap {
    tld: AtomicPtr<Tld>,
    heap: AtomicPtr<HeapMeta>,
    refcount: AtomicUsize,
    random: RandomCtx,
    page_count: usize,
    page_retired_min: usize,
    page_retired_max: usize,
    generic_count: u64,
    generic_collect_count: u64,
    tnext: Option<NonNull<ThreadHeap>>,
    tprev: Option<NonNull<ThreadHeap>>,
    hnext: Option<NonNull<ThreadHeap>>,
    hprev: Option<NonNull<ThreadHeap>>,
    page_full_retain: PageFullRetain,
    allow_page_reclaim: bool,
    allow_page_abandon: bool,
    #[cfg(feature = "guarded")]
    guarded: GuardedSampler,
    /// Never null once initialized: an unused slot points at the empty page.
    /// `Option` only because thread heaps are carved out of zeroed memory.
    pages_free_direct: [Option<NonNull<Page>>; PAGES_DIRECT],
    pages: [PageQueue; BIN_COUNT],
    memid: MemId,
    stats: LocalStats,
}

impl Tld {
    /// A statically allocated TLD (the empty sentinel's or the main thread's),
    /// owned by `subproc`, whose thread-heap list starts at `theaps`.
    pub(crate) const fn new_static(
        subproc: NonNull<Subproc>,
        theaps: Option<NonNull<ThreadHeap>>,
    ) -> Self {
        Self {
            thread_id: 0,
            thread_seq: 0,
            numa_node: NumaNode::Node(0),
            subproc: Some(subproc),
            theaps: AllocMutex::new(match theaps {
                Some(theap) => IntrusiveList::with_head(theap),
                None => IntrusiveList::new(),
            }),
            is_in_threadpool: false,
            memid: MemId::static_mem(),
        }
    }

    /// A freshly allocated TLD for the calling thread.
    pub(crate) fn new_for_thread(
        thread_seq: usize,
        subproc: &'static Subproc,
        memid: MemId,
    ) -> Self {
        Self {
            thread_id: crate::pal::thread_id().get(),
            thread_seq,
            numa_node: crate::allocator::os::current_numa_node(),
            subproc: Some(NonNull::from(subproc)),
            theaps: AllocMutex::new(IntrusiveList::new()),
            is_in_threadpool: crate::pal::thread_is_in_threadpool(),
            memid,
        }
    }
}

impl ThreadHeap {
    /// Byte offset of the direct page cache; the release assembly indexes it.
    #[cfg(any(all(test, not(feature = "guarded")), rimalloc_c_malloc_fast))]
    pub(crate) const PAGES_FREE_DIRECT_OFFSET: usize =
        core::mem::offset_of!(ThreadHeap, pages_free_direct);
}

/// Settings that tell the two statically allocated thread heaps apart.
pub(crate) struct StaticThreadHeap {
    pub(crate) tld: NonNull<Tld>,
    /// `None` for the uninitialized sentinel.
    pub(crate) heap: Option<NonNull<HeapMeta>>,
    pub(crate) random: RandomCtx,
    pub(crate) page_full_retain: PageFullRetain,
    pub(crate) allow_page_reclaim: bool,
}

impl ThreadHeap {
    /// A statically allocated thread heap whose direct cache points every
    /// slot at `empty_page` and whose queues are all empty.
    pub(crate) const fn new_static(config: StaticThreadHeap, empty_page: NonNull<Page>) -> Self {
        Self {
            tld: AtomicPtr::new(config.tld.as_ptr()),
            heap: AtomicPtr::new(match config.heap {
                Some(heap) => heap.as_ptr(),
                None => ptr::null_mut(),
            }),
            refcount: AtomicUsize::new(1),
            random: config.random,
            page_count: 0,
            page_retired_min: BIN_FULL,
            page_retired_max: 0,
            generic_count: 0,
            generic_collect_count: 0,
            tnext: None,
            tprev: None,
            hnext: None,
            hprev: None,
            page_full_retain: config.page_full_retain,
            allow_page_reclaim: config.allow_page_reclaim,
            allow_page_abandon: true,
            #[cfg(feature = "guarded")]
            guarded: GuardedSampler::DISABLED,
            pages_free_direct: [Some(empty_page); PAGES_DIRECT],
            pages: crate::allocator::init::page_queues_empty(),
            memid: MemId::static_mem(),
            stats: LocalStats::new(),
        }
    }
}

define_ptr_wrapper!(
    TldPtr,
    Tld,
    "Non-null thread-local data",
    new,
    new_unchecked
);

impl TldPtr {
    /// # Safety
    /// The TLD pointer must refer to initialized thread-local metadata.
    #[inline(always)]
    pub(crate) unsafe fn subproc(self) -> Option<&'static Subproc> {
        let raw = self.as_ptr();
        // SAFETY: the caller keeps the initialized TLD live and its subprocess
        // association stable; that subprocess is the never-freed `SUBPROC_MAIN`.
        unsafe { ptr::read(ptr::addr_of!((*raw).subproc)).map(|s| s.as_ref()) }
    }

    /// # Safety
    /// The TLD pointer must refer to writable thread-local metadata that no
    /// other thread reads yet.
    #[inline(always)]
    pub(crate) unsafe fn set_thread_id(self, thread_id: usize) {
        unsafe { ptr::write(ptr::addr_of_mut!((*self.as_ptr()).thread_id), thread_id) };
    }

    /// The TLD's thread-heap list, under its lock.
    ///
    /// # Safety
    /// The TLD pointer must refer to live thread-local metadata for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn thread_heaps_list<'a>(
        self,
    ) -> &'a AllocMutex<IntrusiveList<TldThreadLinks>> {
        unsafe { &(*self.as_ptr()).theaps }
    }

    /// # Safety
    /// The TLD pointer must refer to initialized thread-local metadata.
    #[inline(always)]
    pub(crate) unsafe fn thread_id(self) -> usize {
        unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).thread_id)) }
    }

    /// # Safety
    /// The TLD pointer must refer to initialized thread-local metadata.
    #[inline(always)]
    pub(crate) unsafe fn thread_seq(self) -> usize {
        unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).thread_seq)) }
    }

    /// # Safety
    /// The TLD pointer must refer to initialized thread-local metadata.
    #[inline(always)]
    pub(crate) unsafe fn numa_node(self) -> NumaNode {
        unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).numa_node)) }
    }

    /// # Safety
    /// The TLD pointer must refer to initialized thread-local metadata.
    #[inline(always)]
    pub(crate) unsafe fn is_in_threadpool(self) -> bool {
        unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).is_in_threadpool)) }
    }

    /// # Safety
    /// The TLD pointer must refer to initialized thread-local metadata.
    #[inline(always)]
    pub(crate) unsafe fn memid(self) -> MemId {
        unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).memid)) }
    }
}

define_ptr_wrapper!(
    ThreadHeapPtr,
    ThreadHeap,
    "Non-null raw thread heap metadata",
    new,
    new_unchecked,
    from_non_null,
    as_non_null
);

impl ThreadHeapPtr {
    /// The owning heap of this thread-heap, loaded with acquire ordering.
    ///
    /// # Safety
    /// `self` must point to a valid `ThreadHeap`.
    #[inline(always)]
    pub(crate) unsafe fn heap(self) -> Option<HeapPtr> {
        HeapPtr::new(unsafe { (*self.as_ptr()).heap.load(Ordering::Acquire) })
    }

    /// Whether this thread-heap is currently bound to a live owning heap
    /// (as opposed to the empty sentinel or a detached thread-heap).
    ///
    /// # Safety
    /// `self` must point to a valid `ThreadHeap`.
    #[inline(always)]
    pub(crate) unsafe fn is_initialized(self) -> bool {
        unsafe { self.heap().is_some() }
    }

    /// The thread-local data (`tld`) of this thread-heap, loaded with acquire
    /// ordering so concurrent teardown (`set_tld(None)`) is race-free.
    ///
    /// # Safety
    /// `self` must point to a valid `ThreadHeap`.
    #[inline(always)]
    pub(crate) unsafe fn tld(self) -> Option<TldPtr> {
        TldPtr::new(unsafe { (*self.as_ptr()).tld.load(Ordering::Acquire) })
    }

    /// The thread-local data (`tld`) of a live current-thread or sentinel
    /// thread-heap, loaded with relaxed ordering.
    ///
    /// # Safety
    /// `self` must point to a live `ThreadHeap` whose `tld` pointer is non-null
    /// and stable on this thread.
    #[inline(always)]
    pub(crate) unsafe fn tld_local(self) -> TldPtr {
        let raw = unsafe { (*self.as_ptr()).tld.load(Ordering::Relaxed) };
        alloc_debug_assert!(!raw.is_null());
        unsafe { TldPtr::new_unchecked(raw) }
    }

    /// # Safety
    /// The thread-heap pointer must refer to writable thread-heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn set_tld(self, tld: Option<TldPtr>) {
        let raw = self.as_ptr();
        let tld = tld.map(TldPtr::as_ptr).unwrap_or(ptr::null_mut());
        // SAFETY: `(*raw).tld` is read concurrently by `ThreadHeapPtr::state()`
        // after `heap` is cleared; atomic release publication avoids a data race.
        unsafe { (*raw).tld.store(tld, Ordering::Release) };
    }

    /// # Safety
    /// The thread-heap pointer must refer to live thread-heap metadata for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn refcount_cell<'a>(self) -> &'a AtomicUsize {
        let raw = self.as_ptr();
        // SAFETY: the caller keeps the thread heap live for `'a`.
        unsafe { &(*raw).refcount }
    }

    /// # Safety
    /// The thread-heap pointer must refer to writable thread-heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn set_heap(self, heap: Option<HeapPtr>) {
        let raw = self.as_ptr();
        let heap = heap.map(HeapPtr::as_ptr).unwrap_or(ptr::null_mut());
        // SAFETY: atomic release publication pairs with concurrent acquire loads.
        unsafe { (*raw).heap.store(heap, Ordering::Release) };
    }

    /// # Safety
    /// The thread-heap pointer must refer to thread-heap metadata whose page
    /// queue at `bin` is initialized.
    #[inline(always)]
    pub(crate) unsafe fn page_queue(self, bin: Bin) -> PageQueuePtr {
        let raw = self.as_ptr();
        // SAFETY: the caller keeps the thread heap and complete queue array live;
        // `Bin` bounds the in-array field projection, whose address is non-null.
        unsafe { PageQueuePtr::new_unchecked(ptr::addr_of_mut!((*raw).pages[bin.as_usize()])) }
    }

    /// Gives a hand-built thread heap empty page queues and a direct cache
    /// pointing at the empty page, as a fresh thread heap has.
    ///
    /// # Safety
    /// The thread-heap pointer must refer to writable thread-heap storage.
    #[cfg(test)]
    pub(crate) unsafe fn init_queues_for_test(self) {
        let raw = self.as_ptr();
        unsafe {
            ptr::write(
                ptr::addr_of_mut!((*raw).pages),
                crate::allocator::init::page_queues_empty(),
            );
            ptr::write(
                ptr::addr_of_mut!((*raw).pages_free_direct),
                [Some(empty_page().as_non_null()); PAGES_DIRECT],
            );
        }
    }

    /// The first entry of the page-queue table, for computing a queue's index.
    ///
    /// # Safety
    /// The thread-heap pointer must refer to live thread-heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn page_queues_base(self) -> *mut PageQueue {
        unsafe { ptr::addr_of_mut!((*self.as_ptr()).pages).cast::<PageQueue>() }
    }

    /// # Safety
    /// The thread-heap pointer must refer to initialized thread-heap metadata.
    /// Every direct-cache slot must contain either the non-null empty-page
    /// sentinel or a live page pointer.
    #[inline(always)]
    pub(crate) unsafe fn direct_page(self, bin: DirectBin) -> PagePtr {
        let raw = self.as_ptr();
        // SAFETY: the initialized direct cache never contains null slots.
        unsafe {
            let slot = ptr::read(ptr::addr_of!((*raw).pages_free_direct[bin.get() as usize]));
            PagePtr::from_non_null(slot.unwrap_unchecked())
        }
    }

    /// # Safety
    /// The thread-heap pointer and its full direct-cache array must remain live,
    /// initialized, and exclusively writable. `start <= end`; both `DirectBin`
    /// values bound an inclusive cache range. `page` must be the initialized
    /// empty-page sentinel or a live page suitable for every slot in that range.
    #[inline(always)]
    pub(crate) unsafe fn fill_direct_pages(self, start: DirectBin, end: DirectBin, page: PagePtr) {
        let raw = self.as_ptr();
        let start = start.as_usize();
        let end = end.as_usize();
        alloc_debug_assert!(start <= end);
        let page = Some(page.as_non_null());
        // SAFETY: typed bins bound the inclusive initialized cache range; the
        // caller exclusively owns every projected slot and supplies a non-null value.
        unsafe {
            let pages = ptr::addr_of_mut!((*raw).pages_free_direct).cast::<Option<NonNull<Page>>>();
            core::slice::from_raw_parts_mut(pages.add(start), end - start + 1).fill(page);
        }
    }

    /// # Safety
    /// The thread-heap pointer must refer to thread-heap metadata whose stats
    /// field is valid.
    #[inline(always)]
    pub(crate) unsafe fn stats(self) -> *mut LocalStats {
        let raw = self.as_ptr();
        // SAFETY: the caller keeps the thread heap allocation live and in bounds;
        // projecting its initialized stats field creates only a raw pointer.
        unsafe { ptr::addr_of_mut!((*raw).stats) }
    }

    /// # Safety
    /// The thread-heap pointer must refer to initialized thread-heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn page_count(self) -> usize {
        unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).page_count)) }
    }

    /// # Safety
    /// The thread-heap pointer must refer to exclusively writable thread-heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn set_page_count(self, count: usize) {
        unsafe { ptr::write(ptr::addr_of_mut!((*self.as_ptr()).page_count), count) };
    }

    /// # Safety
    /// The thread-heap pointer must refer to exclusively writable thread-heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn inc_page_count(self) {
        unsafe { (*self.as_ptr()).page_count += 1 };
    }

    /// # Safety
    /// The thread-heap pointer must refer to exclusively writable thread-heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn dec_page_count(self) {
        unsafe { (*self.as_ptr()).page_count -= 1 };
    }

    /// # Safety
    /// The thread-heap pointer must refer to initialized thread-heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn allow_page_reclaim(self) -> bool {
        unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).allow_page_reclaim)) }
    }

    /// # Safety
    /// The thread-heap pointer must refer to writable thread-heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn set_allow_page_reclaim(self, value: bool) {
        unsafe {
            ptr::write(
                ptr::addr_of_mut!((*self.as_ptr()).allow_page_reclaim),
                value,
            )
        };
    }

    /// # Safety
    /// The thread-heap pointer must refer to initialized thread-heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn allow_page_abandon(self) -> bool {
        unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).allow_page_abandon)) }
    }

    /// # Safety
    /// The thread-heap pointer must refer to writable thread-heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn set_allow_page_abandon(self, value: bool) {
        unsafe {
            ptr::write(
                ptr::addr_of_mut!((*self.as_ptr()).allow_page_abandon),
                value,
            )
        };
    }

    /// # Safety
    /// The thread-heap pointer must refer to initialized thread-heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn page_full_retain(self) -> PageFullRetain {
        unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).page_full_retain)) }
    }

    /// # Safety
    /// The thread-heap pointer must refer to writable thread-heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn set_page_full_retain(self, retain: PageFullRetain) {
        unsafe { ptr::write(ptr::addr_of_mut!((*self.as_ptr()).page_full_retain), retain) };
    }

    /// # Safety
    /// The thread-heap pointer must refer to initialized thread-heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn retired_bounds(self) -> (usize, usize) {
        let raw = self.as_ptr();
        unsafe {
            (
                ptr::read(ptr::addr_of!((*raw).page_retired_min)),
                ptr::read(ptr::addr_of!((*raw).page_retired_max)),
            )
        }
    }

    /// # Safety
    /// The thread-heap pointer must refer to exclusively writable thread-heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn set_retired_bounds(self, min: usize, max: usize) {
        let raw = self.as_ptr();
        unsafe {
            ptr::write(ptr::addr_of_mut!((*raw).page_retired_min), min);
            ptr::write(ptr::addr_of_mut!((*raw).page_retired_max), max);
        }
    }

    /// # Safety
    /// The thread-heap pointer must refer to initialized thread-heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn generic_count(self) -> u64 {
        unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).generic_count)) }
    }

    /// # Safety
    /// The thread-heap pointer must refer to exclusively writable thread-heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn set_generic_count(self, count: u64) {
        unsafe { ptr::write(ptr::addr_of_mut!((*self.as_ptr()).generic_count), count) };
    }

    /// # Safety
    /// The thread-heap pointer must refer to initialized thread-heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn generic_collect_count(self) -> u64 {
        unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).generic_collect_count)) }
    }

    /// # Safety
    /// The thread-heap pointer must refer to exclusively writable thread-heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn set_generic_collect_count(self, count: u64) {
        unsafe {
            ptr::write(
                ptr::addr_of_mut!((*self.as_ptr()).generic_collect_count),
                count,
            )
        };
    }

    /// # Safety
    /// The thread-heap pointer must refer to initialized thread-heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn memid(self) -> MemId {
        unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).memid)) }
    }

    /// # Safety
    /// The thread-heap pointer must refer to writable thread-heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn set_memid(self, memid: MemId) {
        unsafe { ptr::write(ptr::addr_of_mut!((*self.as_ptr()).memid), memid) };
    }

    /// # Safety
    /// The thread-heap pointer must refer to live thread-heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn swap_heap(self, heap: Option<HeapPtr>) -> Option<HeapPtr> {
        let heap = heap.map(HeapPtr::as_ptr).unwrap_or(ptr::null_mut());
        HeapPtr::new(unsafe { (*self.as_ptr()).heap.swap(heap, Ordering::AcqRel) })
    }

    /// # Safety
    /// The thread-heap pointer must refer to live thread-heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn random_ptr(self) -> *mut RandomCtx {
        unsafe { ptr::addr_of_mut!((*self.as_ptr()).random) }
    }

    /// # Safety
    /// The thread-heap pointer must refer to live thread-heap metadata.
    #[cfg(feature = "guarded")]
    #[inline(always)]
    pub(crate) unsafe fn guarded_ptr(self) -> *mut GuardedSampler {
        unsafe { ptr::addr_of_mut!((*self.as_ptr()).guarded) }
    }
}

/// A span of code during which the current thread's heaps stay in place: no
/// thread teardown and no destruction of a heap this thread uses. Proofs about
/// the current thread's heap borrow it, so they cannot outlive the span.
///
/// Zero-sized and `!Send`: a scope means nothing on another thread.
pub(crate) struct ThreadScope {
    _not_send: PhantomData<*mut ()>,
}

impl ThreadScope {
    #[inline(always)]
    pub(crate) const fn new() -> Self {
        Self {
            _not_send: PhantomData,
        }
    }
}

/// Proof that a thread heap is the current thread's, with local mutation rights,
/// for the lifetime of the borrowed [`ThreadScope`]. It is a context proof, not
/// an ownership capability, so it is `Copy`.
#[repr(transparent)]
#[derive(Clone, Copy)]
pub(crate) struct ThreadHeapLocal<'t> {
    theap: ThreadHeapPtr,
    _scope: PhantomData<&'t ThreadScope>,
}

impl<'t> ThreadHeapLocal<'t> {
    /// # Safety
    /// `theap` must be initialized and belong to the current thread, or be at
    /// an initialization/reclaim boundary that establishes local ownership, and
    /// stay so for as long as `scope` is borrowed.
    #[inline(always)]
    pub(crate) unsafe fn new_unchecked(_scope: &'t ThreadScope, theap: ThreadHeapPtr) -> Self {
        Self {
            theap,
            _scope: PhantomData,
        }
    }

    #[inline(always)]
    pub(crate) fn ptr(self) -> ThreadHeapPtr {
        self.theap
    }

    /// This heap as a probe; an initialized heap is a valid one.
    #[inline(always)]
    pub(crate) fn probe(self) -> ThreadHeapProbe<'t> {
        ThreadHeapProbe {
            theap: self.theap,
            _scope: PhantomData,
        }
    }
}

// Reads of the heap's own fields. The proof makes this the current thread's
// heap for `'t`, so only this thread writes them (`theap_moves_by_owner` in
// `formal/Rimalloc/Proofs/HeapAccess.lean`); heap destroy is the one other
// writer and cannot run while a thread uses the heap (`ThreadScope`).
impl<'t> ThreadHeapLocal<'t> {
    /// The owning heap; `None` only before initialization completes.
    #[inline(always)]
    pub(crate) fn heap(self) -> Option<HeapPtr> {
        // SAFETY: the proof keeps the thread heap live for `'t`.
        unsafe { self.theap.heap() }
    }

    /// This thread's local data, live for `'t`.
    #[inline(always)]
    pub(crate) fn tld(self) -> TldRef<'t> {
        TldRef {
            // SAFETY: a local thread heap's TLD is set before the heap is
            // published to its thread and cleared only at teardown.
            tld: unsafe { self.theap.tld_local() },
            _scope: PhantomData,
        }
    }

    #[inline(always)]
    pub(crate) fn retired_bounds(self) -> (usize, usize) {
        // SAFETY: as for `heap`.
        unsafe { self.theap.retired_bounds() }
    }

    #[inline(always)]
    pub(crate) fn generic_count(self) -> u64 {
        // SAFETY: as for `heap`.
        unsafe { self.theap.generic_count() }
    }

    #[inline(always)]
    pub(crate) fn generic_collect_count(self) -> u64 {
        // SAFETY: as for `heap`.
        unsafe { self.theap.generic_collect_count() }
    }

    #[inline(always)]
    pub(crate) fn allow_page_reclaim(self) -> bool {
        // SAFETY: as for `heap`.
        unsafe { self.theap.allow_page_reclaim() }
    }

    #[inline(always)]
    pub(crate) fn allow_page_abandon(self) -> bool {
        // SAFETY: as for `heap`.
        unsafe { self.theap.allow_page_abandon() }
    }

    #[inline(always)]
    pub(crate) fn page_full_retain(self) -> PageFullRetain {
        // SAFETY: as for `heap`.
        unsafe { self.theap.page_full_retain() }
    }

    /// The queue for `bin` (its address; reading it needs the queue's own proof).
    #[inline(always)]
    pub(crate) fn page_queue(self, bin: Bin) -> PageQueuePtr {
        // SAFETY: as for `heap`; `Bin` bounds the queue table index.
        unsafe { self.theap.page_queue(bin) }
    }
}

// Counters that only steer when the slow path collects: any value is
// memory-safe, so the heap's exclusive user may set them.
impl HeapToken<'_> {
    #[inline(always)]
    pub(crate) fn set_generic_count(&mut self, count: u64) {
        // SAFETY: the token is this thread's exclusive use of its live heap.
        unsafe { self.ptr().set_generic_count(count) }
    }

    #[inline(always)]
    pub(crate) fn set_generic_collect_count(&mut self, count: u64) {
        // SAFETY: as for `set_generic_count`.
        unsafe { self.ptr().set_generic_collect_count(count) }
    }
}

/// The current thread's local data, live while the borrowed [`ThreadScope`]
/// is: a TLD is freed only when its thread exits. Its fields are set before
/// the TLD is published (the main thread's id is set during process
/// initialization, before any other thread can see it).
#[repr(transparent)]
#[derive(Clone, Copy)]
pub(crate) struct TldRef<'t> {
    tld: TldPtr,
    _scope: PhantomData<&'t ThreadScope>,
}

impl<'t> TldRef<'t> {
    #[inline(always)]
    pub(crate) fn ptr(self) -> TldPtr {
        self.tld
    }

    #[inline(always)]
    pub(crate) fn thread_id(self) -> usize {
        // SAFETY: the TLD is live for `'t` and this field is fixed once published.
        unsafe { self.tld.thread_id() }
    }

    #[inline(always)]
    pub(crate) fn thread_seq(self) -> usize {
        // SAFETY: as for `thread_id`.
        unsafe { self.tld.thread_seq() }
    }

    #[inline(always)]
    pub(crate) fn numa_node(self) -> NumaNode {
        // SAFETY: as for `thread_id`.
        unsafe { self.tld.numa_node() }
    }

    #[inline(always)]
    pub(crate) fn is_in_threadpool(self) -> bool {
        // SAFETY: as for `thread_id`.
        unsafe { self.tld.is_in_threadpool() }
    }

    /// The subprocess, which every initialized TLD names.
    #[inline(always)]
    pub(crate) fn subproc(self) -> &'static Subproc {
        // SAFETY: as for `thread_id`; both static TLDs and every thread's TLD
        // are created with their subprocess set.
        unsafe { self.tld.subproc().unwrap_unchecked() }
    }
}

/// Exclusive use of the current thread's heap. Operations that may act on any
/// of the heap's pages (searching its queues, collecting, abandoning full
/// pages, allocating on the slow paths) take it mutably, and the page proofs
/// they return borrow it, so none of those operations can run while a page
/// proof is live: the rule `proofs_survive` in
/// `formal/Rimalloc/Proofs/Lifecycle.lean` shows is enough, since an operation
/// on one page keeps every other page's proofs.
///
/// It is not `Copy`. Read-only use goes through [`ThreadHeapLocal`], which it
/// dereferences to.
#[repr(transparent)]
pub(crate) struct HeapToken<'t> {
    local: ThreadHeapLocal<'t>,
}

impl<'t> HeapToken<'t> {
    /// # Safety
    /// For as long as the token lives: `local`'s contract holds; no page proof
    /// of this heap is live except those borrowing this token, and no other
    /// token for it creates one (an outer token is fine while a method holding
    /// it mutably calls down to the code that minted this one); the callbacks
    /// registered with the allocator neither unwind nor re-enter it; and no
    /// teardown of the heap races its use.
    #[inline(always)]
    pub(crate) unsafe fn new(local: ThreadHeapLocal<'t>) -> Self {
        Self { local }
    }

    #[inline(always)]
    pub(crate) fn local(&self) -> ThreadHeapLocal<'t> {
        self.local
    }

    /// This token, lent out by value for as long as `self` is borrowed, for
    /// code that consumes one; `self` is usable again once it is dropped.
    // `&mut` is what makes the lent token exclusive.
    #[allow(clippy::needless_pass_by_ref_mut)]
    #[inline(always)]
    pub(crate) fn reborrow(&mut self) -> HeapToken<'_> {
        HeapToken {
            local: ThreadHeapLocal {
                theap: self.local.theap,
                _scope: PhantomData,
            },
        }
    }

    /// [`ThreadHeapPtr::collect`] through this token.
    pub(crate) fn collect(&mut self, force: bool) {
        self.collect_local(CollectMode::from_force(force));
    }
}

impl<'t> core::ops::Deref for HeapToken<'t> {
    type Target = ThreadHeapLocal<'t>;

    #[inline(always)]
    fn deref(&self) -> &ThreadHeapLocal<'t> {
        &self.local
    }
}

/// The current thread's heap as the allocation fast path finds it: either an
/// initialized heap with local mutation rights, or the uninitialized
/// `THEAP_EMPTY` sentinel, a static that may only be read. The sentinel's direct
/// cache points every slot at the empty page and its guarded sampling is off,
/// so every read through a probe misses, and a miss resolves an initialized
/// heap before anything is written.
#[repr(transparent)]
#[derive(Clone, Copy)]
pub(crate) struct ThreadHeapProbe<'t> {
    theap: ThreadHeapPtr,
    _scope: PhantomData<&'t ThreadScope>,
}

impl<'t> ThreadHeapProbe<'t> {
    /// # Safety
    /// `theap` must be the uninitialized sentinel, or satisfy
    /// [`ThreadHeapLocal::new_unchecked`]'s contract, for as long as `scope` is
    /// borrowed.
    #[inline(always)]
    pub(crate) unsafe fn new_unchecked(_scope: &'t ThreadScope, theap: ThreadHeapPtr) -> Self {
        Self {
            theap,
            _scope: PhantomData,
        }
    }

    #[inline(always)]
    pub(crate) fn ptr(self) -> ThreadHeapPtr {
        self.theap
    }

    /// The heap as a local proof, unless it is the uninitialized sentinel.
    #[inline]
    pub(crate) fn local(self) -> Option<ThreadHeapLocal<'t>> {
        // SAFETY: a probe's heap, sentinel included, has a readable `heap` field.
        unsafe { self.theap.is_initialized() }.then_some(ThreadHeapLocal {
            theap: self.theap,
            _scope: PhantomData,
        })
    }

    /// Load an immediately available page from the direct cache, together with
    /// the local proof that finding one establishes: the sentinel's cache only
    /// holds the empty page, which never has a free block. The empty page and
    /// ordinary pages with an empty `free` head are both fast misses.
    ///
    /// # Safety
    /// No other page proof for this heap may be live, and the returned `AvailablePage`
    /// must be consumed before any call that can allocate from, retire, free or abandon
    /// one of the heap's pages.
    #[inline(always)]
    pub(crate) unsafe fn direct_available_page(
        self,
        bin: DirectBin,
    ) -> Option<(ThreadHeapLocal<'t>, AvailablePage<'t>)> {
        // SAFETY: a probe's direct cache is initialized, with every slot pointing
        // at the empty page or a live page of this heap.
        let page = unsafe { self.theap.direct_page(bin) };
        // SAFETY: that page's `free` head is readable; null is the miss encoding.
        if unsafe { page.free_raw().is_null() } {
            None
        } else {
            let local = ThreadHeapLocal {
                theap: self.theap,
                _scope: PhantomData,
            };
            // SAFETY: a non-null free head on a page of this heap's direct cache
            // proves an immediately available, locally owned page.
            Some((local, unsafe { AvailablePage::new_unchecked(page) }))
        }
    }
}

impl ThreadHeapPtr {
    /// If this thread-heap belongs to `current` (i.e. its `tld.thread_id` matches,
    /// or the tld is the main-thread tld with `thread_id == 0`), return it as a
    /// `ThreadHeapLocal` witness; otherwise return `Err(self)`.
    ///
    /// # Safety
    /// `self` must point to a valid `ThreadHeap`, and its TLD must not be
    /// torn down while `scope` is borrowed.
    #[inline]
    pub(crate) unsafe fn try_local<'t>(
        self,
        scope: &'t ThreadScope,
        current: ThreadId,
    ) -> Result<ThreadHeapLocal<'t>, ThreadHeapPtr> {
        if unsafe { self.heap() }.is_none() {
            return Err(self);
        }
        let Some(tld) = (unsafe { self.tld() }) else {
            return Err(self);
        };
        let tld_thread_id = unsafe { tld.thread_id() };
        if tld_thread_id == 0 || tld_thread_id == current.get() {
            Ok(unsafe { ThreadHeapLocal::new_unchecked(scope, self) })
        } else {
            Err(self)
        }
    }
}

/// Links of a heap's thread-heap list (`hprev`/`hnext`).
pub(crate) struct HeapThreadLinks;

impl IntrusiveLinks for HeapThreadLinks {
    type Node = ThreadHeap;

    #[inline(always)]
    unsafe fn prev_slot(node: NonNull<ThreadHeap>) -> *mut Link<ThreadHeap> {
        unsafe { ptr::addr_of_mut!((*node.as_ptr()).hprev) }
    }

    #[inline(always)]
    unsafe fn next_slot(node: NonNull<ThreadHeap>) -> *mut Link<ThreadHeap> {
        unsafe { ptr::addr_of_mut!((*node.as_ptr()).hnext) }
    }
}

/// Links of a TLD's thread-heap list (`tprev`/`tnext`).
pub(crate) struct TldThreadLinks;

impl IntrusiveLinks for TldThreadLinks {
    type Node = ThreadHeap;

    #[inline(always)]
    unsafe fn prev_slot(node: NonNull<ThreadHeap>) -> *mut Link<ThreadHeap> {
        unsafe { ptr::addr_of_mut!((*node.as_ptr()).tprev) }
    }

    #[inline(always)]
    unsafe fn next_slot(node: NonNull<ThreadHeap>) -> *mut Link<ThreadHeap> {
        unsafe { ptr::addr_of_mut!((*node.as_ptr()).tnext) }
    }
}

impl TldPtr {
    /// Links `theap` at the front of the TLD's thread-heap list and, if another
    /// thread heap was already there, splits its RNG state while still holding
    /// the lock, so a concurrent `heap::destroy` cannot free that thread heap
    /// before the split reads it.
    ///
    /// # Safety
    /// `self` must own initialized TLD metadata, and `theap` must be initialized
    /// with clear TLD-list links.
    unsafe fn push_theap_front_and_split_random(
        self,
        theap: ThreadHeapPtr,
        nonce: u64,
    ) -> Option<RandomCtx> {
        unsafe {
            let mut theaps = self.thread_heaps_list().lock();
            let prev = theaps.push_front(theap.as_non_null())?;
            // SAFETY: the held lock keeps `prev`, an initialized thread heap of
            // this TLD, from being unlinked or freed.
            Some((*prev.as_ptr()).random.split(nonce))
        }
    }
}

impl HeapPtr {
    /// # Safety
    /// `self` must own initialized heap metadata, and `theap` must be initialized
    /// with clear heap-list links.
    unsafe fn push_theap_front(self, theap: ThreadHeapPtr) {
        unsafe {
            let _ = self
                .thread_heaps_list()
                .lock()
                .push_front(theap.as_non_null());
        }
    }
}

impl<'t> ThreadHeapProbe<'t> {
    /// # Safety
    /// `padded` must derive from a normalized request no larger than
    /// `SMALL_SIZE_MAX`, so its direct bin is in range.
    /// [`Self::direct_available_page`]'s rule applies: no other page proof for this heap
    /// may be live, and the returned one must be consumed first.
    #[inline]
    pub(crate) unsafe fn available_small_page(
        self,
        padded: PaddedSize,
    ) -> Option<(ThreadHeapLocal<'t>, AvailablePage<'t>)> {
        // SAFETY: forwarded from this function's contract: no other page proof of the heap is live
        // and the caller consumes the returned one first.
        unsafe { self.direct_available_page(direct_bin_from_padded(padded)) }
    }

    /// Whether to serve an allocation of `size` from a guarded page, counting
    /// down the sampling interval.
    #[inline]
    pub(crate) fn should_guard(self, size: EffectiveSize) -> bool {
        #[cfg(feature = "guarded")]
        {
            unsafe {
                let theap_ptr = self.ptr();
                let guarded_ptr = theap_ptr.guarded_ptr();
                // SAFETY: the sentinel is an immutable static, so read through `&`
                // and write only when `decide` asks for a new count, which its
                // disabled sampler never does.
                let decision = (&*guarded_ptr).decide(size.get());
                if let Some(next_sample_count) = decision.next_sample_count() {
                    alloc_debug_assert!(theap_ptr.is_initialized());
                    (*guarded_ptr).set_sample_count(next_sample_count);
                }
                decision.is_guarded()
            }
        }
        #[cfg(not(feature = "guarded"))]
        {
            let _ = (self, size);
            false
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum CollectMode {
    Normal = 0,
    Force = 1,
    Abandon = 2,
}

impl CollectMode {
    #[inline(always)]
    const fn from_force(force: bool) -> Self {
        if force { Self::Force } else { Self::Normal }
    }
}

impl ThreadHeapPtr {
    /// Traverse the selected page queues of one thread heap.
    ///
    /// # Safety
    /// `self` must identify a live initialized locally owned thread heap under
    /// current-thread ownership or exclusive initialization/teardown access. Its
    /// page count and complete fixed-bin queue array must be initialized and
    /// readable for the initial snapshots, and every queue storage location must
    /// remain live throughout traversal. Every page, link, metadata object,
    /// geometry value, and backing allocation must be live and initialized when it
    /// is read, and each visited chain must be finite.
    /// Protocol remote-free publication may continue only through allocator
    /// atomics. If present, `state.visitor` must have the declared ABI, and it and
    /// both opaque arguments must remain valid for every synchronous invocation and
    /// must not unwind or incompatibly reenter traversal. After `next` is captured,
    /// the callback may detach and terminally consume the current page, including
    /// updating the owning queue's links/endpoints/count, the captured successor's
    /// predecessor link, and the heap page count. It must not relink the current
    /// page into the unvisited traversal, invalidate the captured successor, alter
    /// that successor's forward link or the remaining forward chain, or invalidate
    /// metadata/backing needed by later callbacks before traversal resumes. A
    /// `Break` callback result stops traversal immediately without advancing to the
    /// captured successor and is returned.
    unsafe fn visit_pages(
        self,
        include_full: bool,
        mut visitor: impl FnMut(ThreadHeapPtr, PageQueuePtr, PagePtr) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        // SAFETY: the contract keeps this initialized heap's page-count field live
        // and readable for the initial empty check. Callbacks have not run yet.
        if unsafe { self.page_count() == 0 } {
            return ControlFlow::Continue(());
        }
        let mut count = 0usize;
        // SAFETY: preserve the original second page-count read before traversal;
        // the field is still live and callbacks have not yet run.
        let total = unsafe { self.page_count() };
        let max_bin = if include_full { BIN_FULL } else { BIN_FULL - 1 };

        for i in 0..=max_bin {
            // SAFETY: the safe loop bounds keep `i` within the selected fixed-bin range.
            let queue = unsafe { self.page_queue(Bin::new_unchecked(i as u16)) };
            for current in unsafe { queue.iter() } {
                alloc_debug_assert!(unsafe { current.theap() } == self);
                if crate::internal::DEBUG_MODE {
                    count += 1;
                }
                visitor(self, queue, current)?;
            }
        }

        alloc_debug_assert!(!include_full || !crate::internal::DEBUG_MODE || count == total);
        ControlFlow::Continue(())
    }
}

impl HeapToken<'_> {
    unsafe fn collect_page(&mut self, queue: PageQueuePtr, page: PagePtr, collect: CollectMode) {
        // SAFETY: the live local heap/page/queue relation and exclusive mutation
        // epoch permit validation, construction of the sole local capability, and
        // collection of the remote list into local page state in this exact order.
        let local_page = unsafe {
            alloc_debug_assert!(page.theap() == self.ptr());
            let local_page = LocalPage::new_unchecked(page);
            local_page.collect_free_lists(collect >= CollectMode::Force);
            local_page
        };
        let page_ptr = local_page.held();

        if page_ptr.all_free() {
            let force = collect >= CollectMode::Force;
            // Preserve the original short circuit: forced collection does not read
            // the retirement countdown.
            let release = force || { page_ptr.retire_expire().is_none() };
            if release {
                match local_page.classify() {
                    LocalClass::Full(full) => {
                        let Ok(all_free) = full.try_mark_all_free() else {
                            alloc_debug_assert!(false);
                            return;
                        };
                        // SAFETY: the zero-used refinement and the full classification prove the
                        // exact all-free/full queue capability consumed by terminal release. No
                        // page access follows this call.
                        unsafe {
                            let full_queue = FullPageQueue::new_unchecked(queue);
                            let _ = all_free.free_from_full(full_queue);
                        }
                    }
                    LocalClass::Active(active) => {
                        let Ok(all_free) = active.try_mark_all_free() else {
                            alloc_debug_assert!(false);
                            return;
                        };
                        // SAFETY: the zero-used refinement and the active classification prove the
                        // exact all-free/source queue capability consumed by terminal release. No
                        // page access follows this call.
                        unsafe {
                            let normal_queue = NormalPageQueue::new_unchecked(queue);
                            let _ = all_free.free_from_normal(normal_queue);
                        }
                    }
                }
            }
        } else if collect == CollectMode::Abandon {
            // SAFETY: the consumed active/full capability and exact owning queue remain live under the
            // exclusive local epoch. Abandon may retain or terminally release the page; neither this
            // function nor its caller accesses the consumed page afterward.
            unsafe {
                let _ = local_page.classify().abandon(queue, false);
            }
        }
    }

    fn collect_local(&mut self, collect: CollectMode) {
        let theap_ptr = self.ptr();

        let force = collect >= CollectMode::Force;
        self.collect_retired_pages(force);

        // SAFETY: retired collection has completed and the caller exclusively owns
        // the live queues and pages during synchronous page collection.
        unsafe {
            let _ =
                theap_ptr.visit_pages(collect != CollectMode::Normal, |_theap_ptr, queue, page| {
                    self.collect_page(queue, page, collect);
                    ControlFlow::Continue(())
                });
        }

        // SAFETY: page traversal has returned and its callbacks preserve the live
        // heap/TLD, arena registry, and stats. Preserve the original post-traversal
        // TLD read, then arena collection followed by destructive stats merge.
        let purge_mode = if collect == CollectMode::Force {
            PurgeMode::Force
        } else {
            PurgeMode::Scheduled
        };
        let visit_scope = if force {
            VisitScope::All
        } else {
            VisitScope::Partial
        };
        unsafe {
            theap_ptr
                .tld_local()
                .collect_arenas(purge_mode, visit_scope);
            theap_ptr.merge_stats();
        }
    }
}

impl ThreadHeapLocal<'_> {
    /// Needs only the thread-heap proof plus the allocator-wide invariants:
    /// registered callbacks do not unwind or reenter, and no teardown races it.
    #[inline(never)]
    pub(crate) fn random_next(self) -> usize {
        unsafe { (*self.ptr().random_ptr()).next_nonzero().get() }
    }
}

impl ThreadHeapPtr {
    /// # Safety
    ///
    /// `self` must identify a live initialized thread heap whose associated heap
    /// remains live and stable for the call. The caller must have exclusive access
    /// to the thread heap's source stats because the merge resets them. The backing
    /// heap's destination stats must be live, correctly aligned, atomic-compatible
    /// storage, with all concurrent access to its fields performed atomically.
    unsafe fn merge_stats(self) {
        // SAFETY: the caller keeps the initialized thread heap and its associated
        // backing heap live and stable, exclusively owns the source stats reset,
        // and guarantees atomic-compatible access to the destination heap stats.
        unsafe {
            let Some(heap) = self.heap() else {
                alloc_debug_assert!(false);
                return;
            };
            heap.stats().merge_local(&mut *self.stats());
        }
    }

    #[inline]
    unsafe fn collect_with_mode(self, collect: CollectMode) {
        let scope = ThreadScope::new();
        // SAFETY: the caller keeps this thread heap live and stable while its
        // initialized state is read under local or exclusive teardown ownership.
        if !unsafe { self.is_initialized() } {
            return;
        }
        // SAFETY: the caller's ownership proves the initialized thread heap is
        // local for this operation, and the collection core's lifecycle and
        // callback requirements hold for the selected mode.
        let mut token = unsafe { HeapToken::new(ThreadHeapLocal::new_unchecked(&scope, self)) };
        token.collect_local(collect);
    }

    /// # Safety
    ///
    /// `self` must identify a live thread heap (or the empty sentinel) under
    /// current-thread local ownership or exclusive teardown ownership. If
    /// initialized, its TLD, backing heap, queues, pages, and registered
    /// deferred-free callback state must satisfy `ThreadHeapLocal::collect_local` for the
    /// call. No concurrent destroy or queue relinking is permitted; protocol remote
    /// frees remain allowed.
    pub(crate) unsafe fn collect(self, force: bool) {
        unsafe { self.collect_with_mode(CollectMode::from_force(force)) };
    }

    /// Seed this thread heap's PRNG directly from the platform entropy source
    /// (or weak fallback when platform randomness is unavailable during init).
    ///
    /// # Safety
    /// `self` must identify a live thread heap whose `random` field is
    /// exclusively mutable.
    pub(crate) unsafe fn init_random_fresh(self) {
        let random = unsafe { &mut *self.random_ptr() };
        if crate::pal::RANDOM_BUF_DURING_HEAP_INIT {
            if !random.init() {
                warning_message(format_args!("unable to use secure randomness\n"));
            }
        } else {
            random.init_weak();
        }
    }

    /// Initialize and publish newly allocated thread-heap metadata.
    ///
    /// # Safety
    /// `self` must identify live, aligned, writable storage for one `ThreadHeap`
    /// whose `memid` describes that exact backing. `heap` and `tld` must identify
    /// live initialized owners for the new thread heap. The caller must exclusively
    /// own initialization of `self` and the relevant heap/TLD list publication;
    /// concurrent lookup, relink, teardown, or use before publication is excluded.
    /// The template, subprocess stats, allocator options, random state, guarded
    /// configuration, and list locks must remain initialized and live. Registered
    /// diagnostic or guarded callbacks and opaque arguments must be valid for any
    /// synchronous invocation, exclude incompatible reentry, and must not unwind.
    #[inline]
    unsafe fn init(self, heap: HeapPtr, tld: TldPtr, memid: MemId) {
        // SAFETY: the caller exclusively owns this exact writable allocation. Copy
        // the initialized empty template, then record its backing MemId and initial
        // owner/refcount fields in the original order.
        unsafe {
            memcpy_fast(
                self.as_ptr().cast::<u8>(),
                empty_theap().as_ptr().cast_const().cast::<u8>(),
                size_of::<ThreadHeap>(),
            );
            self.set_memid(memid);
            self.refcount_cell().store(1, Ordering::SeqCst);
            self.set_tld(Some(tld));
            self.set_heap(Some(heap));
        }

        // SAFETY: the newly initialized metadata and live TLD are still exclusively
        // owned. Options are initialized before applying the thread-pool override.
        unsafe {
            // SAFETY: `self` is live, initialized, current-thread local, and still
            // unpublished; its policy fields are exclusively writable, and option
            // storage plus any diagnostic callback/argument remain valid and
            // non-unwinding for this synchronous snapshot.
            self.init_options();
            if tld.is_in_threadpool() {
                self.set_page_full_retain(self.page_full_retain().for_thread_pool());
            }
        }

        // SAFETY: the caller owns TLD-list publication, and `self` has initialized
        // clear template links. Splitting the former head's RNG under the TLD list lock
        // prevents a concurrent `heap::destroy` from freeing that head before the split.
        let nonce = unsafe { self.random_ptr() }.addr() as u64;
        let split_random = unsafe { tld.push_theap_front_and_split_random(self, nonce) };

        // SAFETY: after TLD publication the caller still excludes concurrent use.
        // Subprocess/configuration state stay live while random, guarded state, and
        // stats are initialized in exact order.
        unsafe {
            if let Some(random) = split_random {
                *self.random_ptr() = random;
            } else {
                self.init_random_fresh();
            }
            // SAFETY: the initialized current-thread heap remains exclusively owned
            // during publication setup; guarded fields/random state are mutable,
            // option storage and diagnostics are valid and non-unwinding, and
            // incompatible reentry is excluded.
            self.init_guarded();
            subproc_stats().theaps.increase(1);
        }

        // SAFETY: initialization and accounting are complete; the caller owns the
        // live heap list and `self` has clear heap-list links for final publication.
        unsafe { heap.push_theap_front(self) };
    }

    /// Add one live reference to refcounted thread-heap metadata.
    ///
    /// # Safety
    /// `self` must remain live through the AcqRel increment, with a stable MemId
    /// and refcount. The caller must already own a live reference or otherwise
    /// exclude the final decrement and backing release until this increment lands.
    #[inline(always)]
    pub(crate) unsafe fn incref(self) {
        // SAFETY: the caller keeps the MemId and atomic refcount live and excludes
        // the terminal release while this conditional AcqRel increment executes.
        unsafe {
            if self.memid().is_refcounted() {
                self.refcount_cell().fetch_add(1, Ordering::AcqRel);
            }
        }
    }

    /// Drop one live reference, releasing backing on the final decrement.
    ///
    /// # Safety
    /// `self` must identify live allocator-owned metadata with a stable MemId and
    /// one reference owned by the caller. Its refcount, subprocess stats, backing,
    /// and release callbacks/opaque arguments must remain valid through the AcqRel
    /// decrement and possible terminal free. Concurrent users may act only through
    /// valid references. The caller must not access `self` after this call because
    /// it may free the backing.
    #[inline(always)]
    pub(crate) unsafe fn decref(self) {
        // SAFETY: the owned live reference keeps the initialized MemId field
        // readable and stable through this single raw snapshot.
        let memid = unsafe { self.memid() };
        if !memid.is_refcounted() {
            return;
        }

        // SAFETY: the caller owns one live reference, the refcount field remains
        // live for atomic access, and every concurrent user participates through
        // the same reference protocol. AcqRel publishes prior reference use to the
        // thread that observes the terminal transition.
        let previous = unsafe { self.refcount_cell().fetch_sub(1, Ordering::AcqRel) };
        if previous != 1 {
            return;
        }

        // SAFETY: `previous == 1` exclusively owns the terminal release. Decrement
        // subprocess thread-heap stats first, then release the backing once using
        // the pre-decrement MemId snapshot. Do not access `self` afterward.
        unsafe {
            subproc_stats().theaps.decrease(1);
            meta::free(self.as_ptr().cast(), size_of::<ThreadHeap>(), memid);
        }
    }

    /// Detach active pages still queued on `self` during `heap::destroy`
    /// before `self` is unlinked and freed.
    ///
    /// Unlike `LocalClass::abandon`, this runs safely from any thread
    /// holding the exclusive heap-teardown epoch without touching `theap->tld`,
    /// without asserting current-thread identity, without writing a dying `theap`
    /// pointer back into `page->theap`, and without performing OS decommit syscalls
    /// while holding the heap and TLD thread-heap list locks. Each detached page
    /// keeps its `thread_free` owner bit claimed (`is_owned == 1`) until the
    /// immediately following `OwnedHeap::destroy_pages` pass destroys it.
    ///
    /// # Safety
    /// Both the heap and TLD thread-heap list locks must be held during an
    /// exclusive heap-teardown epoch on `heap`, and `OwnedHeap::destroy_pages` must
    /// process `heap`'s arena and `os_abandoned_pages` lists immediately afterward.
    unsafe fn detach_pages_for_teardown(self, heap_ptr: HeapPtr) {
        let theap = self.as_ptr();
        unsafe {
            self.fill_direct_pages(
                DirectBin::new_unchecked(0),
                DirectBin::new_unchecked((PAGES_DIRECT - 1) as u16),
                empty_page(),
            );
            for pq in &mut (*theap).pages {
                let queue = PageQueuePtr::new_unchecked(pq);
                let pages = queue.iter();
                queue.clear();
                for page_ptr in pages {
                    let _ = page_ptr.thread_free_cell().claim_ownership();
                    page_ptr.set_queue_next(None);
                    page_ptr.set_queue_prev(None);
                    page_ptr.set_in_full(false);
                    page_ptr.set_theap(None);
                    (*self.stats()).pages_abandoned.increase(1);
                    if !page_ptr.memid().is_arena() {
                        heap_ptr.push_os_abandoned(page_ptr);
                    }
                }
            }
            self.set_page_count(0);
            self.set_retired_bounds(BIN_FULL, 0);
            model_event!(LTeardown, theap.addr());
        }
    }

    /// Atomically detach and unlink one initialized thread heap.
    ///
    /// # Safety
    /// `self` must identify live allocator-owned thread-heap metadata. Its heap
    /// field, associated heap and TLD, list links, source/destination stats,
    /// refcount, MemId, and backing must remain live until terminal decref. The
    /// caller must exclude concurrent detach, list relink, stats reset, TLD clear,
    /// teardown, and non-refcounted metadata access. Existing users may finish only
    /// through refcounting. Release, arena, tracking, and diagnostic callbacks and
    /// opaque arguments must remain valid for synchronous invocation, exclude
    /// incompatible reentry, and must not unwind. After terminal decref no field
    /// of `self` may be accessed.
    #[inline(never)]
    unsafe fn free(self, held: HeldList<'_>) -> DetachOutcome {
        // SAFETY: the caller holds one of the two teardown list locks and keeps
        // metadata live; a null `heap` field indicates an uninitialized or
        // already-detached thread heap.
        let Some(initial_heap) = (unsafe { self.heap() }) else {
            return DetachOutcome::AlreadyDetached;
        };

        // Take the opposite list lock with a try-lock BEFORE claiming `heap`, so
        // `TldPtr::abandon_and_drain_theaps` (tld, then heap) and
        // `HeapPtr::drain_theaps` (heap, then tld) cannot AB-BA deadlock: on
        // contention return `Contended`, and the caller's retry loop releases its
        // lock, yields, and retries. The guard drops before the terminal decref.
        let outcome = match held {
            HeldList::Tld(tld_list) => {
                alloc_debug_assert!(unsafe { self.page_count() == 0 });
                // SAFETY: the caller's TLD list lock keeps `initial_heap` live.
                let Some(mut heap_list) = (unsafe { initial_heap.thread_heaps_list() }).try_lock()
                else {
                    return DetachOutcome::Contended;
                };
                unsafe { self.detach_locked(&mut heap_list, tld_list) }
            }
            HeldList::Heap(heap_list) => {
                // SAFETY: the caller's heap list lock keeps any linked TLD live.
                let Some(tld) = (unsafe { self.tld() }) else {
                    return DetachOutcome::AlreadyDetached;
                };
                let Some(mut tld_list) = (unsafe { tld.thread_heaps_list() }).try_lock() else {
                    return DetachOutcome::Contended;
                };
                unsafe { self.detach_locked(heap_list, &mut tld_list) }
            }
        };

        if outcome == DetachOutcome::Freed {
            // SAFETY: all metadata reads and list mutations are complete. Consume
            // the final reference under the backing/MemId release contract; do not
            // access `self` after this call.
            unsafe { self.decref() };
        }
        outcome
    }

    /// Detaches `self` from its heap with both of its lists locked: hands its
    /// pages to the heap, folds its statistics in, and unlinks it from both.
    ///
    /// # Safety
    /// `heap_list` and `tld_list` must be the locked lists of `self`'s heap and
    /// TLD, which `self` is linked into; the rest is [`Self::free`]'s contract.
    unsafe fn detach_locked(
        self,
        heap_list: &mut IntrusiveList<HeapThreadLinks>,
        tld_list: &mut IntrusiveList<TldThreadLinks>,
    ) -> DetachOutcome {
        // SAFETY: both list locks are held, excluding any concurrent drain.
        if let Some(heap_ptr) = unsafe { self.heap() }
            && unsafe { self.page_count() > 0 }
        {
            unsafe { self.detach_pages_for_teardown(heap_ptr) };
        }

        // SAFETY: the heap pointer field is live atomic storage. The AcqRel
        // exchange is the unique detach claim; null reports a prior detach.
        let Some(heap) = (unsafe { self.swap_heap(None) }) else {
            return DetachOutcome::AlreadyDetached;
        };

        // SAFETY: the successful detach exclusively owns this source stats reset,
        // and the heap's atomic destination stats remain live for the merge.
        unsafe {
            heap.stats().merge_local(&mut *self.stats());
            heap_list.unlink(self.as_non_null());
            tld_list.unlink(self.as_non_null());
            self.set_tld(None);
        }
        DetachOutcome::Freed
    }
}

/// # Safety
///
/// Must be called only after allocator process/thread initialization has made
/// the default thread heap accessible.
pub(crate) unsafe fn collect(force: bool) {
    unsafe {
        default_theap().collect(force);
    }
}

impl HeapPtr {
    /// # Safety
    ///
    /// `self` must point to a live heap managed by this allocator.
    pub(crate) unsafe fn collect(self, force: bool) {
        unsafe {
            if let Some(theap) = self.theap() {
                theap.collect(force);
            }
        }
    }

    /// Drain and free every thread heap currently attached to `self`.
    ///
    /// # Safety
    /// `self` must remain live with initialized thread-heap list, lock, statistics,
    /// and list nodes during an exclusive heap delete/destroy epoch (no new thread
    /// heap may attach and no competing teardown or list relink may occur).
    pub(crate) unsafe fn drain_theaps(self) {
        unsafe {
            drain_theaps_with_retry(self.thread_heaps_list(), &self.stats().heaps_delete_wait);
        }
    }
}

/// # Safety
///
/// `heap` and `tld` must point to live initialized allocator metadata objects
/// used to own the new thread heap. Their allocation policy, exclusive-arena
/// selection, thread sequence, NUMA node, list heads/locks, options, random
/// state, subprocess association/stats, and guarded configuration must remain
/// stable through allocation and publication. The caller must exclusively own
/// the relevant heap/TLD lifecycle against concurrent teardown or relink.
/// Allocation, commit, purge, guarded, tracking, and diagnostic callbacks and
/// opaque arguments must remain valid for synchronous invocation, exclude
/// incompatible reentry, and must not unwind. On failure nothing is published;
/// on success the returned pointer is the newly initialized, linked thread heap.
#[inline(never)]
pub(crate) unsafe fn create_theap(heap: HeapPtr, tld: TldPtr) -> Option<ThreadHeapPtr> {
    // SAFETY: the live metadata allocator and callbacks return zeroed backing
    // for the requested object together with its ownership MemId.
    let Some(alloc) = (unsafe { meta::zalloc(size_of::<ThreadHeap>()) }) else {
        error_message(
            DiagnosticError::OutOfMemory,
            format_args!("unable to allocate theap meta-data\n"),
        );
        return None;
    };
    let theap = ThreadHeapPtr::from_non_null(alloc.ptr.cast());

    // SAFETY: successful allocation returned live aligned writable backing and
    // matching MemId for initialization and list publication.
    unsafe {
        theap.init(heap, tld, alloc.memid);
    }
    Some(theap)
}

/// What [`ThreadHeapPtr::free`] did with one thread heap.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[must_use]
enum DetachOutcome {
    /// Detached, unlinked from both lists, and released.
    Freed,
    /// The opposite list lock was busy: release the held lock and retry.
    Contended,
    /// Its heap or TLD was already cleared. Both are set before the thread heap
    /// is linked and cleared only while unlinking it under both locks, so a
    /// linked thread heap never reports this.
    AlreadyDetached,
}

/// The thread-heap list whose lock the caller of [`ThreadHeapPtr::free`]
/// already holds; `free` try-locks the other one.
enum HeldList<'a> {
    Heap(&'a mut IntrusiveList<HeapThreadLinks>),
    Tld(&'a mut IntrusiveList<TldThreadLinks>),
}

/// The two thread-heap lists a thread heap is linked into.
trait ThreadHeapList: IntrusiveLinks<Node = ThreadHeap> + Sized {
    fn held(list: &mut IntrusiveList<Self>) -> HeldList<'_>;
}

impl ThreadHeapList for HeapThreadLinks {
    fn held(list: &mut IntrusiveList<Self>) -> HeldList<'_> {
        HeldList::Heap(list)
    }
}

impl ThreadHeapList for TldThreadLinks {
    fn held(list: &mut IntrusiveList<Self>) -> HeldList<'_> {
        HeldList::Tld(list)
    }
}

/// Shared AB-BA try-lock drain retry loop for [`HeapPtr::drain_theaps`] and
/// [`TldPtr::abandon_and_drain_theaps`].
///
/// Locks `list` and calls [`ThreadHeapPtr::free`] on every linked thread heap.
/// If one contended on its other list's lock, releases `list`, counts a wait in
/// `wait_stat`, yields, and retries until the list is empty.
///
/// # Safety
/// `list` must be a live teardown list, and the contract of
/// [`ThreadHeapPtr::free`] must hold for every thread heap linked into it.
unsafe fn drain_theaps_with_retry<L: ThreadHeapList>(
    list: &AllocMutex<IntrusiveList<L>>,
    wait_stat: &AtomicStatCounter,
) {
    loop {
        let all_freed = {
            let mut theaps = list.lock();
            let mut all_freed = true;
            let mut next = theaps.head();
            while let Some(node) = next {
                // Read the link first: freeing unlinks and releases `node`.
                next = unsafe { theaps.next(node) };
                match unsafe { ThreadHeapPtr::from_non_null(node).free(L::held(&mut theaps)) } {
                    DetachOutcome::Freed => {}
                    DetachOutcome::Contended => all_freed = false,
                    // Retrying cannot change it; the emptiness check below reports
                    // a still-linked thread heap in debug builds.
                    DetachOutcome::AlreadyDetached => {}
                }
            }
            if all_freed {
                alloc_debug_assert!(theaps.is_empty());
            }
            all_freed
        };

        if all_freed {
            break;
        }
        wait_stat.increase(1);
        crate::pal::thread_yield();
    }
}

impl TldPtr {
    /// Abandon all pages across every thread heap belonging to `self`, then detach
    /// and free each thread heap with AB-BA contention retry.
    ///
    /// # Safety
    /// `self` must belong to the current thread during exclusive thread teardown,
    /// with its non-null subprocess association and all linked thread heaps live.
    pub(crate) unsafe fn abandon_and_drain_theaps(self) {
        // SAFETY: exclusive thread teardown lets this thread abandon all pages of
        // its linked thread heaps while holding its thread-heap list lock; abandonment
        // preserves `tnext` links.
        unsafe {
            let theaps = self.thread_heaps_list().lock();
            for theap in theaps.iter().map(ThreadHeapPtr::from_non_null) {
                theap.collect_with_mode(CollectMode::Abandon);
                alloc_debug_assert!(theap.page_count() == 0);
            }
        }

        unsafe {
            let subproc = self.subproc().unwrap_unchecked();
            drain_theaps_with_retry(self.thread_heaps_list(), &subproc.stats().heaps_delete_wait);
        }
    }
}

#[cfg(test)]
mod tests {
    use core::mem::MaybeUninit;

    use super::*;
    use crate::allocator::init::page_queues_empty;
    use crate::allocator::page::{
        Page, PageFlags, PageOwnerId, PageQueue, PageThreadId, ThreadId, bin_from_block_size,
    };
    use crate::allocator::scalar::BlockSize;

    struct PageTraversalFixture {
        seen_pages: [*mut Page; 3],
        seen_queues: [*mut PageQueue; 3],
        len: usize,
        stop_after: Option<usize>,
        detach_first: bool,
    }

    impl PageTraversalFixture {
        fn new(stop_after: Option<usize>, detach_first: bool) -> Self {
            Self {
                seen_pages: [ptr::null_mut(); 3],
                seen_queues: [ptr::null_mut(); 3],
                len: 0,
                stop_after,
                detach_first,
            }
        }
    }

    fn traversal_flow(keep_going: bool) -> ControlFlow<()> {
        if keep_going {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(())
        }
    }

    unsafe fn record_page_traversal(
        fixture: &mut PageTraversalFixture,
        theap: ThreadHeapPtr,
        queue: PageQueuePtr,
        current: PagePtr,
    ) -> bool {
        unsafe {
            let index = fixture.len;
            if index >= fixture.seen_pages.len() {
                return false;
            }
            fixture.seen_pages[index] = current.as_ptr();
            fixture.seen_queues[index] = queue.as_ptr();
            fixture.len += 1;

            if fixture.detach_first && index == 0 {
                let Some(successor) = current.queue_next() else {
                    return false;
                };
                let queue_count = queue.count();
                let page_count = theap.page_count();
                if queue_count == 0 || page_count == 0 {
                    return false;
                };
                queue.set_first(Some(successor));
                successor.set_queue_prev(None);
                current.set_queue_next(None);
                current.set_queue_prev(None);
                queue.set_count(queue_count - 1);
                theap.set_page_count(page_count - 1);
            }

            match fixture.stop_after {
                Some(stop_after) => fixture.len < stop_after,
                None => true,
            }
        }
    }

    #[test]
    fn typed_page_traversal_preserves_order_short_circuit_and_saved_successor() {
        let mut theap = MaybeUninit::<ThreadHeap>::zeroed();
        let mut first_page = MaybeUninit::<Page>::zeroed();
        let mut second_page = MaybeUninit::<Page>::zeroed();
        let mut full_page = MaybeUninit::<Page>::zeroed();

        // SAFETY: the stack-local heap receives the complete initialized queue
        // table and every linked page remains live with stable ownership. All
        // topology mutation is exclusive. The final traversal's callback
        // detaches only the current head after the worker has captured its
        // successor, preserving that successor and the remaining topology.
        unsafe {
            let theap_raw = theap.as_mut_ptr();
            (*theap_raw).pages = page_queues_empty();
            (*theap_raw).page_count = 3;
            let theap = ThreadHeapPtr::new_unchecked(theap_raw);
            let block_size = BlockSize::new_unchecked(64);
            let normal_queue = theap.page_queue(bin_from_block_size(block_size));
            let full_queue = theap.page_queue(Bin::FULL);
            let thread_id =
                ThreadId::new(0x1000).expect("fixture thread id must not overlap page flag bits");
            let active_owner = PageThreadId::from_parts(
                PageOwnerId::Thread(thread_id),
                PageFlags::new(0).expect("zero page flags"),
            )
            .raw();
            let full_owner =
                PageThreadId::from_parts(PageOwnerId::Thread(thread_id), PageFlags::IN_FULL_QUEUE)
                    .raw();

            let first_raw = first_page.as_mut_ptr();
            let second_raw = second_page.as_mut_ptr();
            let full_raw = full_page.as_mut_ptr();
            let first = PagePtr::new_unchecked(first_raw);
            let second = PagePtr::new_unchecked(second_raw);
            let full = PagePtr::new_unchecked(full_raw);
            for page in [first, second] {
                page.set_theap_raw(theap_raw);
                page.set_block_size_raw(block_size.get());
                page.thread_id_cell().store_raw(active_owner);
            }
            full.set_theap_raw(theap_raw);
            full.set_block_size_raw(block_size.get());
            full.thread_id_cell().store_raw(full_owner);
            first.set_queue_prev(None);
            first.set_queue_next(Some(second));
            second.set_queue_prev(Some(first));
            second.set_queue_next(None);
            full.set_queue_prev(None);
            full.set_queue_next(None);
            normal_queue.set_first(Some(first));
            normal_queue.set_last(Some(second));
            normal_queue.set_count(2);
            full_queue.set_first(Some(full));
            full_queue.set_last(Some(full));
            full_queue.set_count(1);

            let mut normal_only = PageTraversalFixture::new(None, false);
            assert!(
                theap
                    .visit_pages(false, |t, q, p| traversal_flow(record_page_traversal(
                        &mut normal_only,
                        t,
                        q,
                        p,
                    )))
                    .is_continue()
            );
            assert_eq!(normal_only.len, 2);
            assert_eq!(&normal_only.seen_pages[..2], &[first_raw, second_raw]);
            assert_eq!(
                &normal_only.seen_queues[..2],
                &[normal_queue.as_ptr(), normal_queue.as_ptr()]
            );

            let mut with_full = PageTraversalFixture::new(None, false);
            assert!(
                theap
                    .visit_pages(true, |t, q, p| traversal_flow(record_page_traversal(
                        &mut with_full,
                        t,
                        q,
                        p,
                    )))
                    .is_continue()
            );
            assert_eq!(with_full.len, 3);
            assert_eq!(with_full.seen_pages, [first_raw, second_raw, full_raw]);

            let mut stopped = PageTraversalFixture::new(Some(2), false);
            assert!(
                theap
                    .visit_pages(true, |t, q, p| traversal_flow(record_page_traversal(
                        &mut stopped,
                        t,
                        q,
                        p,
                    )))
                    .is_break()
            );
            assert_eq!(stopped.len, 2);
            assert_eq!(&stopped.seen_pages[..2], &[first_raw, second_raw]);

            let mut detached = PageTraversalFixture::new(None, true);
            assert!(
                theap
                    .visit_pages(true, |t, q, p| traversal_flow(record_page_traversal(
                        &mut detached,
                        t,
                        q,
                        p,
                    )))
                    .is_continue()
            );
            assert_eq!(detached.seen_pages, [first_raw, second_raw, full_raw]);
            assert_eq!(normal_queue.first(), Some(second));
            assert_eq!(normal_queue.last(), Some(second));
            assert_eq!(normal_queue.count(), 1);
            assert_eq!((*theap_raw).page_count, 2);
        }
    }
}
