//! Shared subprocess (`Subproc`) and heap (`HeapMeta`, `OwnedHeap`) metadata, lifecycle, and page ownership.

use core::ffi::c_void;
use core::mem::size_of;
use core::ops::ControlFlow;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

use crate::allocator::arena::{Arena, ArenaPages, ArenaPtr, ArenaRingIter};
use crate::allocator::config::{BIN_COUNT, MAX_ARENAS};
use crate::allocator::free::free;
use crate::allocator::init::{
    default_theap_safe, heap_main, heap_main_stats, main_theap_safe, theap_cached_set, thread_init,
    thread_is_initialized,
};
use crate::allocator::options::{error_message, warning_message};
use crate::allocator::os;
use crate::allocator::page::{AbandonedPage, AllFreePage, OwnedAbandonedPage, Page, PagePtr};
use crate::allocator::page_map;
use crate::allocator::ptr::define_ptr_wrapper;
use crate::allocator::scalar::{
    ArenaIndex, AtomicPurgeExpire, Bin, DiagnosticError, ThreadLocalKey, UsedBlockCount,
};
use crate::allocator::stats::AtomicStats;
use crate::allocator::thread_heap::{ThreadHeap, ThreadHeapPtr, create_theap};
use crate::internal::atomic::AllocLock;
use crate::internal::{DEBUG_MODE, GUARDED_MODE, alloc_debug_assert};

/// Process-wide allocator state. `#[repr(C)]` keeps each lock adjacent to the
/// list head it protects and prevents `#[repr(Rust)]` from packing all
/// `AllocLock` fields onto a single cache line on Unix.
#[repr(C)]
pub struct Subproc {
    arena_count: AtomicUsize,
    arenas: [AtomicPtr<Arena>; MAX_ARENAS],
    arena_reserve_lock: AllocLock,
    purge_expire: AtomicPurgeExpire,
    heaps: Option<NonNull<HeapMeta>>,
    heaps_lock: AllocLock,
    thread_total_count: AtomicUsize,
    heap_count: AtomicUsize,
    heap_total_count: AtomicUsize,
    stats: AtomicStats,
}

/// Per-heap metadata shared across threads. `#[repr(C)]` keeps each lock on the
/// same cache line as the list it guards, separates independent locks across
/// cache lines, and keeps hot `abandoned_count[1]` off read-mostly cache line 0.
#[repr(C)]
pub struct HeapMeta {
    subproc: Option<NonNull<Subproc>>,
    heap_seq: usize,
    next: Option<NonNull<HeapMeta>>,
    prev: Option<NonNull<HeapMeta>>,
    theap: Option<ThreadLocalKey>,
    theaps: Option<NonNull<ThreadHeap>>,
    theaps_lock: AllocLock,
    abandoned_count: [AtomicUsize; BIN_COUNT],
    os_abandoned_pages: Option<NonNull<Page>>,
    os_abandoned_pages_lock: AllocLock,
    arena_pages: [AtomicPtr<ArenaPages>; MAX_ARENAS],
    arena_pages_lock: AllocLock,
    stats: AtomicStats,
}

impl Subproc {
    /// The process-main subprocess before initialization: no arenas or heaps.
    pub(crate) const fn new_main() -> Self {
        Self {
            arena_count: AtomicUsize::new(0),
            arenas: [const { AtomicPtr::new(ptr::null_mut()) }; MAX_ARENAS],
            arena_reserve_lock: AllocLock::new(),
            purge_expire: AtomicPurgeExpire::unscheduled(),
            heaps: None,
            heaps_lock: AllocLock::new(),
            thread_total_count: AtomicUsize::new(1),
            heap_count: AtomicUsize::new(0),
            heap_total_count: AtomicUsize::new(0),
            stats: AtomicStats::new(),
        }
    }
}

impl HeapMeta {
    /// The process-main heap before initialization links it to its subprocess
    /// and main thread heap.
    pub(crate) const fn new_main() -> Self {
        Self {
            subproc: None,
            heap_seq: 0,
            next: None,
            prev: None,
            theap: None,
            theaps: None,
            theaps_lock: AllocLock::new(),
            abandoned_count: [const { AtomicUsize::new(0) }; BIN_COUNT],
            os_abandoned_pages: None,
            os_abandoned_pages_lock: AllocLock::new(),
            arena_pages: [const { AtomicPtr::new(ptr::null_mut()) }; MAX_ARENAS],
            arena_pages_lock: AllocLock::new(),
            stats: AtomicStats::new(),
        }
    }
}

define_ptr_wrapper!(
    SubprocPtr,
    Subproc,
    "Non-null raw subproc metadata",
    new_unchecked,
    from_non_null,
    as_non_null
);

impl SubprocPtr {
    /// # Safety
    /// The subproc pointer must refer to subproc metadata whose count field is valid.
    #[inline(always)]
    pub(crate) unsafe fn arena_count(self, order: Ordering) -> usize {
        let raw = self.as_ptr();
        unsafe { (*raw).arena_count.load(order) }
    }

    /// # Safety
    /// The subproc pointer must refer to live subproc metadata whose lock field
    /// stays valid for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn arena_reserve_lock<'a>(self) -> &'a AllocLock {
        let raw = self.as_ptr();
        unsafe { &(*raw).arena_reserve_lock }
    }

    /// # Safety
    /// The subproc pointer must refer to live subproc metadata whose lock field
    /// stays valid for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn heaps_lock<'a>(self) -> &'a AllocLock {
        let raw = self.as_ptr();
        unsafe { &(*raw).heaps_lock }
    }

    /// # Safety
    /// The subproc pointer must refer to live subproc metadata for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn thread_total_count_cell<'a>(self) -> &'a AtomicUsize {
        let raw = self.as_ptr();
        unsafe { &(*raw).thread_total_count }
    }

    /// # Safety
    /// The subproc pointer must refer to live subproc metadata for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn heap_count_cell<'a>(self) -> &'a AtomicUsize {
        let raw = self.as_ptr();
        unsafe { &(*raw).heap_count }
    }

    /// # Safety
    /// The subproc pointer must refer to live initialized `Subproc` storage for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn arena_slot<'a>(self, idx: ArenaIndex) -> &'a AtomicPtr<Arena> {
        // SAFETY: projects directly to the atomic element without creating `&Subproc`.
        unsafe { &(*self.as_ptr()).arenas[idx.get() as usize] }
    }

    /// # Safety
    /// The subproc pointer must refer to live initialized `Subproc` storage.
    #[inline(always)]
    pub(crate) unsafe fn arena_at(self, idx: ArenaIndex) -> Option<ArenaPtr> {
        ArenaPtr::new(unsafe { self.arena_slot(idx).load(Ordering::Acquire) })
    }

    /// # Safety
    /// The subproc pointer must refer to live subproc metadata for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn arena_count_cell<'a>(self) -> &'a AtomicUsize {
        let raw = self.as_ptr();
        unsafe { &(*raw).arena_count }
    }

    /// # Safety
    /// The subproc pointer must refer to live subproc metadata for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn purge_expire_cell<'a>(self) -> &'a AtomicPurgeExpire {
        let raw = self.as_ptr();
        unsafe { &(*raw).purge_expire }
    }

    /// # Safety
    /// The subproc pointer must refer to live subproc metadata for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn heap_total_count_cell<'a>(self) -> &'a AtomicUsize {
        let raw = self.as_ptr();
        unsafe { &(*raw).heap_total_count }
    }

    /// # Safety
    /// The subproc pointer must refer to initialized subproc metadata, and the
    /// caller must hold `heaps_lock` or otherwise stabilize the list head.
    #[cfg(rimalloc_os_process)]
    #[inline(always)]
    pub(crate) unsafe fn heaps(self) -> Option<HeapPtr> {
        unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).heaps)) }.map(HeapPtr::from_non_null)
    }

    /// # Safety
    /// The subproc pointer must refer to writable subproc metadata.
    #[inline(always)]
    pub(crate) unsafe fn set_heaps_head(self, head: HeapPtr) {
        unsafe {
            ptr::write(
                ptr::addr_of_mut!((*self.as_ptr()).heaps),
                Some(head.as_non_null()),
            )
        };
    }

    /// # Safety
    /// The subproc pointer must refer to live initialized subproc metadata whose
    /// stats field remains live for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn stats<'a>(self) -> &'a AtomicStats {
        // SAFETY: projects directly to the interior-mutable `Sync` stats field
        // without creating `&Subproc`.
        unsafe { &(*self.as_ptr()).stats }
    }
}

define_ptr_wrapper!(
    HeapPtr,
    HeapMeta,
    "Non-null raw heap metadata",
    new,
    new_unchecked,
    from_non_null,
    as_non_null
);

impl HeapPtr {
    /// # Safety
    /// The heap pointer must refer to initialized heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn subproc(self) -> Option<SubprocPtr> {
        let raw = self.as_ptr();
        // SAFETY: the caller keeps the initialized heap live and its `subproc`
        // association stable and readable for this pointer-value copy.
        unsafe { ptr::read(ptr::addr_of!((*raw).subproc)) }.map(SubprocPtr::from_non_null)
    }

    /// # Safety
    /// The heap pointer must refer to initialized heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn thread_heaps(self) -> Option<ThreadHeapPtr> {
        let raw = self.as_ptr();
        // SAFETY: the caller keeps the initialized heap live and stabilizes its
        // thread-heap list head while this pointer value is copied.
        unsafe { ptr::read(ptr::addr_of!((*raw).theaps)) }.map(ThreadHeapPtr::from_non_null)
    }

    /// # Safety
    /// The heap pointer must refer to live heap metadata whose lock field stays
    /// valid for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn thread_heaps_lock<'a>(self) -> &'a AllocLock {
        let raw = self.as_ptr();
        unsafe { &(*raw).theaps_lock }
    }

    /// # Safety
    /// The heap pointer must refer to live heap metadata whose lock field stays
    /// valid for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn arena_pages_lock<'a>(self) -> &'a AllocLock {
        let raw = self.as_ptr();
        unsafe { &(*raw).arena_pages_lock }
    }

    /// # Safety
    /// The heap pointer must refer to live heap metadata whose lock field stays
    /// valid for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn os_abandoned_pages_lock<'a>(self) -> &'a AllocLock {
        let raw = self.as_ptr();
        unsafe { &(*raw).os_abandoned_pages_lock }
    }

    /// # Safety
    /// The heap pointer must refer to live initialized heap metadata whose stats
    /// field remains live for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn stats<'a>(self) -> &'a AtomicStats {
        // SAFETY: projects directly to the interior-mutable `Sync` stats field
        // without creating `&HeapMeta`.
        unsafe { &(*self.as_ptr()).stats }
    }

    /// # Safety
    /// The heap pointer must refer to live initialized `HeapMeta` storage for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn abandoned_count_cell<'a>(self, bin: Bin) -> &'a AtomicUsize {
        // SAFETY: projects directly to the atomic element without creating `&HeapMeta`.
        unsafe { &(*self.as_ptr()).abandoned_count[bin.as_usize()] }
    }

    /// # Safety
    /// The heap pointer must refer to initialized heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn heap_seq(self) -> usize {
        unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).heap_seq)) }
    }

    /// # Safety
    /// The heap pointer must refer to initialized heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn theap_key(self) -> Option<ThreadLocalKey> {
        unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).theap)) }
    }

    /// # Safety
    /// The heap pointer must refer to writable heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn set_theap_key(self, key: Option<ThreadLocalKey>) {
        unsafe { ptr::write(ptr::addr_of_mut!((*self.as_ptr()).theap), key) };
    }

    /// # Safety
    /// The heap pointer must refer to writable heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn set_theaps_head(self, head: ThreadHeapPtr) {
        unsafe {
            ptr::write(
                ptr::addr_of_mut!((*self.as_ptr()).theaps),
                Some(head.as_non_null()),
            )
        };
    }

    /// The thread-heap list head, for the list helpers in `thread_heap`.
    ///
    /// # Safety
    /// The heap pointer must refer to live heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn thread_heaps_head(
        self,
    ) -> *mut crate::internal::intrusive::Link<ThreadHeap> {
        unsafe { ptr::addr_of_mut!((*self.as_ptr()).theaps) }
    }

    /// # Safety
    /// The heap pointer must refer to writable heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn set_subproc(self, subproc: SubprocPtr) {
        unsafe {
            ptr::write(
                ptr::addr_of_mut!((*self.as_ptr()).subproc),
                Some(subproc.as_non_null()),
            )
        };
    }

    /// # Safety
    /// The heap pointer must refer to live initialized `HeapMeta` storage for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn arena_pages_slot<'a>(self, idx: ArenaIndex) -> &'a AtomicPtr<ArenaPages> {
        // SAFETY: projects directly to the atomic element without creating `&HeapMeta`.
        unsafe { &(*self.as_ptr()).arena_pages[idx.get() as usize] }
    }
}

#[cfg(any(test, rimalloc_os_process))]
#[repr(transparent)]
#[derive(Clone, Copy)]
pub(crate) struct MainHeap(HeapPtr);

#[cfg(any(test, rimalloc_os_process))]
impl MainHeap {
    /// # Safety
    /// `heap` must point to initialized heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn new(heap: HeapPtr) -> Option<Self> {
        if heap.is_main() {
            Some(Self(heap))
        } else {
            None
        }
    }

    /// # Safety
    /// `heap` must point to the process main heap.
    #[cfg(test)]
    #[inline(always)]
    pub(crate) unsafe fn new_unchecked(heap: HeapPtr) -> Self {
        Self(heap)
    }

    #[inline(always)]
    pub(crate) fn ptr(self) -> HeapPtr {
        self.0
    }
}

#[repr(transparent)]
pub(crate) struct OwnedHeap(HeapPtr);

impl OwnedHeap {
    /// # Safety
    /// `heap` must point to initialized heap metadata owned by the current
    /// delete or destroy path.
    #[inline(always)]
    pub(crate) unsafe fn new(heap: HeapPtr) -> Option<Self> {
        if heap.is_main() {
            None
        } else {
            Some(Self(heap))
        }
    }

    /// # Safety
    /// `heap` must point to a non-main heap owned by the current deletion or
    /// destruction path.
    #[cfg(test)]
    #[inline(always)]
    pub(crate) unsafe fn new_unchecked(heap: HeapPtr) -> Self {
        Self(heap)
    }

    #[inline(always)]
    pub(crate) fn ptr(&self) -> HeapPtr {
        self.0
    }
}

mod subproc_heaps {
    use core::ptr::{self, NonNull};
    use core::sync::atomic::Ordering;

    use super::{HeapMeta, HeapPtr, SubprocPtr};
    use crate::internal::intrusive::{self, IntrusiveLinks};

    struct SubprocHeapLinks;

    impl IntrusiveLinks for SubprocHeapLinks {
        type Node = HeapMeta;

        #[inline(always)]
        unsafe fn prev_slot(node: NonNull<HeapMeta>) -> *mut intrusive::Link<HeapMeta> {
            unsafe { ptr::addr_of_mut!((*node.as_ptr()).prev) }
        }

        #[inline(always)]
        unsafe fn next_slot(node: NonNull<HeapMeta>) -> *mut intrusive::Link<HeapMeta> {
            unsafe { ptr::addr_of_mut!((*node.as_ptr()).next) }
        }
    }

    impl SubprocPtr {
        /// # Safety
        /// `self` must own initialized subprocess metadata, and `heap` must be a
        /// freshly initialized heap whose subprocess list links are not yet published.
        pub(super) unsafe fn push_heap(self, heap: HeapPtr) {
            unsafe {
                {
                    let _guard = self.heaps_lock().lock();
                    let head = ptr::addr_of_mut!((*self.as_ptr()).heaps);
                    intrusive::push_front::<SubprocHeapLinks>(head, heap.as_non_null());
                }

                self.heap_count_cell().fetch_add(1, Ordering::Relaxed);
                self.stats().heaps.increase(1);
            }
        }

        /// # Safety
        /// `self` must own initialized subprocess metadata, and `heap` must be linked
        /// in that subprocess heap list.
        pub(super) unsafe fn remove_heap(self, heap: HeapPtr) {
            unsafe {
                self.heap_count_cell().fetch_sub(1, Ordering::Relaxed);
                self.stats().heaps.decrease(1);

                let _guard = self.heaps_lock().lock();
                let head = ptr::addr_of_mut!((*self.as_ptr()).heaps);
                intrusive::unlink::<SubprocHeapLinks>(head, heap.as_non_null());
            }
        }

        /// Calls `visit` for each heap in `self.heaps` under `heaps_lock`.
        ///
        /// # Safety
        /// `self` must own initialized subprocess metadata, and `visit` must not
        /// acquire `self.heaps_lock()` or unwind.
        pub(crate) unsafe fn visit_heaps(self, visit: impl FnMut(HeapPtr)) {
            unsafe {
                let _guard = self.heaps_lock().lock();
                intrusive::iter::<SubprocHeapLinks>((*self.as_ptr()).heaps)
                    .map(HeapPtr::from_non_null)
                    .for_each(visit);
            }
        }
    }
}

mod os_abandoned {
    use core::ptr::{self, NonNull};

    use super::HeapPtr;
    use crate::allocator::page::{Page, PagePtr};
    use crate::internal::intrusive::{self, IntrusiveLinks};

    struct OsAbandonedLinks;

    impl IntrusiveLinks for OsAbandonedLinks {
        type Node = Page;

        #[inline(always)]
        unsafe fn prev_slot(node: NonNull<Page>) -> *mut intrusive::Link<Page> {
            unsafe { PagePtr::from_non_null(node).link_slots().prev }
        }

        #[inline(always)]
        unsafe fn next_slot(node: NonNull<Page>) -> *mut intrusive::Link<Page> {
            unsafe { PagePtr::from_non_null(node).link_slots().next }
        }
    }

    impl HeapPtr {
        /// # Safety
        /// `self` must wrap valid heap metadata, and `page` must be an abandoned non-arena
        /// page whose list links are currently clear.
        pub(crate) unsafe fn push_os_abandoned(self, page: PagePtr) {
            unsafe {
                let _guard = self.os_abandoned_pages_lock().lock();
                let head = ptr::addr_of_mut!((*self.as_ptr()).os_abandoned_pages);
                intrusive::push_front::<OsAbandonedLinks>(head, page.as_non_null());
            }
        }

        /// # Safety
        /// `self` must wrap valid heap metadata, and `page` must be linked in that
        /// heap's OS abandoned-page list or have already-clear list links.
        pub(crate) unsafe fn remove_os_abandoned(self, page: PagePtr) {
            unsafe {
                let _guard = self.os_abandoned_pages_lock().lock();
                let head = ptr::addr_of_mut!((*self.as_ptr()).os_abandoned_pages);
                intrusive::unlink::<OsAbandonedLinks>(head, page.as_non_null());
            }
        }

        /// # Safety
        /// `self` must wrap valid heap metadata and the caller must exclude concurrent
        /// list mutations for the lifetime of the returned iterator. Each page's `next`
        /// link is read before it is yielded, so the caller may unlink and release the
        /// yielded page during iteration.
        pub(super) unsafe fn iter_os_abandoned_snapshot(self) -> impl Iterator<Item = PagePtr> {
            let head = unsafe {
                let _guard = self.os_abandoned_pages_lock().lock();
                (*self.as_ptr()).os_abandoned_pages
            };
            unsafe { intrusive::iter::<OsAbandonedLinks>(head) }.map(PagePtr::from_non_null)
        }

        /// # Safety
        /// `self` must wrap valid heap metadata.
        pub(super) unsafe fn os_abandoned_is_empty(self) -> bool {
            unsafe {
                let _guard = self.os_abandoned_pages_lock().lock();
                (*self.as_ptr()).os_abandoned_pages.is_none()
            }
        }

        /// # Safety
        /// `self` must wrap valid heap metadata. `target` is treated strictly as an
        /// opaque address identity and is never dereferenced.
        pub(super) unsafe fn os_abandoned_contains(self, target: PagePtr) -> bool {
            unsafe {
                let _guard = self.os_abandoned_pages_lock().lock();
                intrusive::iter::<OsAbandonedLinks>((*self.as_ptr()).os_abandoned_pages)
                    .any(|node| node == target.as_non_null())
            }
        }
    }
}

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
    if !GUARDED_MODE {
        return;
    }
    // SAFETY: the caller owns the live page; the range is the part of its block
    // area that was ever handed out, all of it mapped.
    unsafe {
        if page_ptr.all_free() || page_ptr.memid().is_pinned() || !page_ptr.has_interior_pointers()
        {
            return;
        }
        let block_size = page_ptr.block_size().get();
        if block_size <= os::page_size() {
            return;
        }
        let handed_out = block_size * page_ptr.capacity().as_usize();
        // Best effort, as in mimalloc: a failure is reported as a warning, and the
        // page is being destroyed, so only a later reuse of its memory can fault.
        let _ = os::unprotect(page_ptr.start().as_ptr(), handed_out);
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
    // SAFETY: the destroy epoch keeps this page's initialized owner state stable for
    // classification before any queue/list mutation.
    let is_abandoned = unsafe { page_ptr.is_abandoned() };
    let owned = if is_abandoned {
        // Pages detached during `HeapPtr::drain_theaps` arrive pre-claimed
        // (`page_ptr.is_owned()`) so no concurrent remote `free` can
        // mutate `arena_pages` or `os_abandoned_pages` across the handoff.
        // Previously abandoned pages acquire that ownership claim here.
        let owned = if unsafe { page_ptr.is_owned() } {
            unsafe { OwnedAbandonedPage::new_unchecked(page_ptr) }
        } else {
            let abandoned = unsafe { AbandonedPage::new_unchecked(page_ptr) };
            let Ok(owned) = abandoned.try_claim_ownership() else {
                alloc_debug_assert!(false);
                return;
            };
            owned
        };
        // SAFETY: the claimed page retains stable heap/MemId/list state; null
        // current thread heap selects atomic source stats while abandoned
        // publication is removed. Clear any stale `page->theap` hint before
        // freeing.
        unsafe {
            owned.unabandon_from_arena(None);
            page_ptr.set_theap_raw(ptr::null_mut());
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
            OwnedAbandonedPage::new_unchecked(page_ptr)
        }
    };
    // SAFETY: drain remote frees published before the epoch under the claimed abandoned
    // witness, so the page's free lists are consistent when it is released.
    unsafe { owned.collect_free_lists(false) };
    #[cfg(debug_assertions)]
    // SAFETY: both branches above leave the page abandoned and exclusively owned.
    unsafe {
        alloc_debug_assert!(page_ptr.is_abandoned());
        alloc_debug_assert!(page_ptr.is_owned());
    }

    // SAFETY: claimed ownership keeps the used count stable. Whatever is still allocated is
    // released with the page, so the count is reset first; the detached, abandoned, owned page
    // then goes through the null current-thread release path.
    unsafe {
        unguard_remaining_page_blocks(page_ptr);
        page_ptr.set_used(UsedBlockCount::new(0));
        let abandoned = AbandonedPage::new_unchecked(owned.page());
        let all_free = AllFreePage::from_abandoned_unchecked(abandoned);
        let destroyed = all_free.release_to_arena(None);
        let _ = destroyed.page();
    }
}

impl OwnedHeap {
    /// Releases every page of `self`: those in its arenas, then its OS-backed abandoned ones.
    ///
    /// # Safety
    /// `self` must be live in a quiescent, exclusive destroy epoch (see
    /// [`destroy_heap_page`]), with all prior operations and block reads/writes
    /// synchronized before the epoch, all thread heaps already detached and freed,
    /// no overlapping allocation, claim, local or remote free, or block access, and
    /// its arena-page tables, OS-abandoned list, and page backing live for this
    /// synchronous traversal.
    #[inline(never)]
    pub(crate) unsafe fn destroy_pages(&self) {
        let heap_ptr = self.ptr();
        for arena in unsafe { ArenaRingIter::for_heap(heap_ptr, 0) } {
            // SAFETY: the destroy epoch keeps this registered arena and the heap's published table
            // for it live; the page bitmap is traversed synchronously.
            if let Some(arena_pages) = unsafe { heap_ptr.arena_pages(arena) } {
                let pages = unsafe { ArenaPages::pages_bitmap(arena_pages) };
                let _ = pages.for_each_set(|slice_index| {
                    // SAFETY: bitmap traversal keeps the registered arena and page metadata live, and
                    // the index identifies an initialized page start of the heap in its exclusive
                    // destroy epoch.
                    unsafe { destroy_heap_page(arena.page_at_slice(slice_index)) };
                    ControlFlow::Continue(())
                });
            }
        }

        // SAFETY: the destroy epoch excludes every other user of the list, so the snapshot taken
        // under its lock stays the list; `iter_os_abandoned_snapshot` reads each page's next link before yielding.
        for current in unsafe { heap_ptr.iter_os_abandoned_snapshot() } {
            unsafe { destroy_heap_page(current) };
        }

        if DEBUG_MODE {
            for arena_idx in ArenaIndex::iter_up_to(MAX_ARENAS) {
                if let Some(arena_pages) = NonNull::new(unsafe {
                    heap_ptr.arena_pages_slot(arena_idx).load(Ordering::Acquire)
                }) {
                    alloc_debug_assert!(
                        unsafe { ArenaPages::pages_bitmap(arena_pages) }.is_all_clear()
                    );
                }
            }
            alloc_debug_assert!(unsafe { heap_ptr.os_abandoned_is_empty() });
            for i in 0..BIN_COUNT {
                let Some(bin) = Bin::new(i as u16) else {
                    alloc_debug_assert!(false);
                    continue;
                };
                alloc_debug_assert!(unsafe {
                    heap_ptr.abandoned_count_cell(bin).load(Ordering::Relaxed) == 0
                });
            }
        }
    }

    /// Release an already-unlinked, already-drained owned heap.
    ///
    /// # Safety
    /// `self` must be live, non-main, already removed from `subproc.heaps`, and
    /// exclusively owned for final teardown. Its thread heaps must already be
    /// drained and its pages moved or destroyed. The arena-page table and each
    /// nonnull table allocation, statistics, TLS slot, locks, and heap backing must
    /// remain initialized and valid. The main heap and subprocess must remain live.
    /// No concurrent source-stat update/reset, heap relink, teardown, arena-table
    /// access, TLS use, lock use, or other metadata access may occur; concurrent
    /// main-heap destination updates may continue through the allocator's atomic
    /// stats protocol. Platform TLS/lock state and registered release, tracking,
    /// and diagnostic callbacks and opaque arguments must remain valid for
    /// synchronous use, must not incompatibly reenter this heap/subprocess
    /// teardown, and must not unwind. No heap field may be accessed after the
    /// final backing release.
    unsafe fn free_meta(self) {
        let heap = self.ptr();
        let heap_raw = heap.as_ptr();
        // SAFETY: the final-teardown contract keeps the heap and subprocess
        // association live for the assertion-only main classification. It also
        // keeps the arena-page cells and lock live. Each atomic swap detaches one
        // owned page-table allocation before its terminal free; no cell is accessed
        // afterward.
        unsafe {
            alloc_debug_assert!(!heap.is_main());
            let _lock = heap.arena_pages_lock().lock();
            for arena_pages in &mut (*heap_raw).arena_pages {
                let pages = arena_pages.swap(ptr::null_mut(), Ordering::Relaxed);
                if !pages.is_null() {
                    free(pages.cast());
                }
            }
        }

        // SAFETY: all heap pages/theaps are already drained and `heap` was already
        // unlinked from `subproc.heaps` at delete/destroy entry before any teardown
        // mutation began. The live main heap remains the destination for the
        // destructive source-stat merge.
        unsafe {
            heap_main_stats().merge_atomic(heap.stats());
        }

        // SAFETY: the heap is now drained, merged, and unlinked. Its TLS key and
        // three unheld locks remain live and exclusively owned for ordered
        // destruction. Preserve TLS release before lock destruction and destroy
        // the locks in their original order. The final `free` consumes the heap
        // backing, so no access through `heap_raw` or `heap` follows this block.
        unsafe {
            if let Some(key) = heap.theap_key() {
                key.free();
            }
            free(heap_raw.cast::<c_void>());
        }
    }
}

impl HeapPtr {
    /// Checks whether `target_page` belongs to `self` without ever dereferencing
    /// `target_page`.
    ///
    /// This makes ownership queries immune to concurrent unmapping or reuse of
    /// foreign pages returned by a lockless page-map lookup.
    ///
    /// # Safety
    /// `self` must be a live initialized heap whose active thread heap (if any) is
    /// exclusively owned by the calling thread (as guaranteed by Rust's `!Send`/
    /// `!Sync` `Heap`), and process teardown must not race this call. `target_page`
    /// is used solely as an address identity and is never dereferenced.
    unsafe fn contains_page_local(self, target_page: PagePtr) -> bool {
        let target_addr = target_page.as_ptr() as usize;

        // 1. Check all arena-backed pages registered to this heap via its per-arena
        // bitmaps (atomic reads; never touches `target_page`).
        for arena in unsafe { ArenaRingIter::for_heap(self, 0) } {
            // SAFETY: `self` and every registered arena remain live for this lookup.
            let Some(arena_pages) = (unsafe { self.arena_pages(arena) }) else {
                continue;
            };
            // SAFETY: registered arena geometry (`slice_count`, `pages_meta`)
            // is immutable after registration and `pages_meta` is non-null.
            let (slice_count, base) = unsafe {
                (
                    arena.slice_count().get() as usize,
                    arena.pages_meta().addr(),
                )
            };
            if let Some(offset) = target_addr.checked_sub(base)
                && offset.is_multiple_of(size_of::<Page>())
            {
                let slice_index = offset / size_of::<Page>();
                if slice_index < slice_count
                    // SAFETY: `arena_pages.pages` covers `0..slice_count` and uses atomic loads.
                    && unsafe { ArenaPages::pages_bitmap(arena_pages) }.is_set(slice_index)
                {
                    return true;
                }
            }
        }

        // 2. Check active (potentially OS-backed) pages on the calling thread's
        // local thread heap for `self` without initializing a new thread heap.
        // SAFETY: reading thread-initialization state and peeking the current
        // thread's own `theap` for `self` is exclusively thread-local.
        if unsafe { thread_is_initialized() }
            && let Some(theap) = unsafe { self.theap_peek() }
            && unsafe { theap.is_initialized() && theap.page_count() > 0 }
        {
            for bin in 0..BIN_COUNT {
                // SAFETY: `theap` is exclusively owned by the calling thread,
                // so every page on its queues is live and cannot be unmapped
                // concurrently.
                let queue = unsafe { theap.page_queue(Bin::new_unchecked(bin as u16)) };
                if unsafe { queue.contains(target_page) } {
                    return true;
                }
            }
        }

        // 3. Check abandoned OS-backed pages under `self`'s OS-abandoned lock.
        // SAFETY: `self` is live and `os_abandoned_contains` holds the list lock
        // while comparing pointer identities without dereferencing `target_page`.
        unsafe { self.os_abandoned_contains(target_page) }
    }

    /// Checks whether `p` maps to a registered page slice currently owned by `self`.
    ///
    /// # Safety
    /// `self` must remain live for this call, and any active thread heap for
    /// `self` must be exclusively owned by the calling thread. `p` may be null or
    /// arbitrary.
    pub(crate) unsafe fn contains_ptr(self, p: *const c_void) -> bool {
        let Some(target_page) = (unsafe { page_map::lookup_registered(p) }) else {
            return false;
        };
        // SAFETY: `self` is live and `contains_page_local` never dereferences `target_page`.
        unsafe { self.contains_page_local(target_page) }
    }

    /// # Safety
    ///
    /// `self` must be a nonnull live initialized non-main heap whose reserved TLS
    /// key `key` is currently unset for this thread. Its subprocess association,
    /// locks, and list metadata must remain live and stable through the call.
    #[inline(never)]
    unsafe fn init_theap_slot(self, key: ThreadLocalKey) -> Option<ThreadHeapPtr> {
        // Reserve this current-thread slot before allocating the thread heap
        // so final publication cannot fail due to slot-table growth.
        if !key.reserve() {
            error_message(
                DiagnosticError::Corruption,
                format_args!("unable to allocate memory for thread local storage\n"),
            );
            return None;
        }
        let default_theap = default_theap_safe();
        if !unsafe { default_theap.is_initialized() } {
            return None;
        }
        let Some(theap) = (unsafe { create_theap(self, default_theap.tld_local()) }) else {
            error_message(
                DiagnosticError::Corruption,
                format_args!("unable to allocate memory for a thread local heap\n"),
            );
            return None;
        };
        // Cannot fail: `reserve` above grew this thread's slot table to hold `key`.
        let published = key.store(theap);
        alloc_debug_assert!(published);
        Some(theap)
    }

    /// # Safety
    ///
    /// `self` must point to a live heap. Non-main heaps must have a valid
    /// thread-local slot and must not be concurrently destroyed.
    #[inline(never)]
    pub(crate) unsafe fn peek_theap(self) -> Option<ThreadHeapPtr> {
        unsafe {
            if self.is_main() {
                Some(main_theap_safe())
            } else {
                self.theap_key().and_then(ThreadLocalKey::load)
            }
        }
    }

    /// # Safety
    ///
    /// `self` must point to a live heap. Non-main heaps must have a valid
    /// thread-local slot and must not be concurrently destroyed.
    #[inline(never)]
    pub(crate) unsafe fn get_or_init_theap(self) -> Option<ThreadHeapPtr> {
        let theap = if self.is_main() {
            main_theap_safe()
        } else {
            let Some(key) = (unsafe { self.theap_key() }) else {
                alloc_debug_assert!(false);
                error_message(
                    DiagnosticError::Corruption,
                    format_args!("no thread-local reserved for heap ({:p})\n", self.as_ptr()),
                );
                return None;
            };
            match key.load() {
                Some(existing) => existing,
                None => unsafe { self.init_theap_slot(key) }?,
            }
        };
        unsafe { theap_cached_set(Some(theap)) };
        Some(theap)
    }
}

/// # Safety
///
/// The allocator runtime must be initialized or safe to initialize on this
/// thread. The returned heap, when non-null, owns initialized metadata linked
/// into its subprocess and must later be released through heap destruction.
pub(crate) unsafe fn create() -> *mut HeapMeta {
    thread_init();
    let heap_main_ptr = heap_main();
    // SAFETY: `heap_main` is the initialized allocation owner. The construction
    // contract keeps allocator callbacks and state valid; a nonnull result is
    // uniquely owned zeroed storage for one complete `HeapMeta`.
    let Some(block) = (unsafe { heap_main_ptr.alloc_with_usable(size_of::<HeapMeta>(), true) })
    else {
        return ptr::null_mut();
    };
    let heap = block.as_c_void().cast::<HeapMeta>();
    let heap_ptr = unsafe { HeapPtr::new_unchecked(heap) };

    let Some(theap_slot) = ThreadLocalKey::create() else {
        error_message(
            DiagnosticError::Corruption,
            format_args!("unable to dynamically create a thread local for a heap\n"),
        );
        // SAFETY: the zeroed heap metadata remains uniquely owned and
        // unpublished, so TLS-slot failure rollback releases it exactly once.
        unsafe { free(heap.cast::<c_void>()) };
        return ptr::null_mut();
    };

    // SAFETY: `heap` is uniquely owned, writable, zeroed backing for a complete
    // heap and remains unpublished. `heap_main` and its initialized subprocess
    // stay live and stable. The arena-ID contract permits the top-level arena
    // projection. Initialize identity, counter, policy, stats, and lock fields
    // in their original order before publication.
    let subproc = unsafe {
        let subproc = heap_main_ptr.subproc().unwrap_unchecked();
        heap_ptr.set_theap_key(Some(theap_slot));
        heap_ptr.set_subproc(subproc);
        (*heap).heap_seq = subproc
            .heap_total_count_cell()
            .fetch_add(1, Ordering::Relaxed);
        ptr::addr_of_mut!((*heap).theaps_lock).write(AllocLock::new());
        ptr::addr_of_mut!((*heap).os_abandoned_pages_lock).write(AllocLock::new());
        ptr::addr_of_mut!((*heap).arena_pages_lock).write(AllocLock::new());
        subproc
    };

    // SAFETY: initialization above produced a fully initialized, still-unlinked
    // heap associated with this live subprocess. The subprocess-list lock
    // serializes terminal intrusive publication and its count/stat updates.
    unsafe {
        subproc.push_heap(heap_ptr);
    }
    heap
}

/// # Safety
///
/// `heap` may be null. A non-null heap must be live, must not be the main heap,
/// and must be quiescent for exclusive destruction:
/// - All prior allocations, frees, claims, and reads/writes to blocks in `heap`
///   must happen-before this call.
/// - No allocation, claim, local or remote free, or read/write of any block
///   from `heap` may overlap this call, and neither `heap` nor any block
///   allocated from it may be used again after this call returns.
pub(crate) unsafe fn destroy(heap: *mut HeapMeta) {
    let Some(heap) = HeapPtr::new(heap) else {
        return;
    };
    let Some(heap) = (unsafe { OwnedHeap::new(heap) }) else {
        warning_message(format_args!("cannot destroy the main heap\n"));
        return;
    };
    let heap_ptr = heap.ptr();
    // SAFETY: unlink from `subproc.heaps` first under `heaps_lock` so
    // concurrent `Stats::capture()` / `visit_heaps` callers never
    // observe half-drained heap state or race `AtomicStats::merge_atomic`'s zeroing.
    unsafe {
        let subproc = heap_ptr.subproc().unwrap_unchecked();
        subproc.remove_heap(heap_ptr);
        heap_ptr.drain_theaps();
        heap.destroy_pages();
        heap.free_meta();
    }
}

/// # Safety
///
/// `p` may be null. A non-null pointer must be suitable for mimalloc's safe
/// page lookup, such as an allocation pointer or supported interior pointer.
pub(crate) unsafe fn check_owned(p: *const c_void) -> bool {
    // Only read the immortal atomic page map; never dereference the returned
    // page metadata pointer, which could be unmapped concurrently by another
    // thread.
    unsafe { page_map::lookup_registered(p) }.is_some()
}

#[cfg(test)]
mod tests;
