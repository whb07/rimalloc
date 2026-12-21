//! Shared subprocess (`Subproc`) and heap (`HeapMeta`, `OwnedHeap`) metadata, lifecycle, and page ownership.

use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::marker::PhantomData;
use core::mem::size_of;
use core::ops::ControlFlow;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicPtr, AtomicU16, AtomicU32, AtomicUsize, Ordering};

use crate::allocator::arena::{
    AllowPinned, Arena, ArenaPages, ArenaRingIter, MatchNuma, arena_matches_request,
};
use crate::allocator::config::{BIN_COUNT, MAX_ARENAS, MIB};
use crate::allocator::free::free;
use crate::allocator::init::{
    default_theap_safe, heap_main, heap_main_stats, main_theap_safe, theap_cached_set, thread_init,
    thread_is_initialized,
};
use crate::allocator::options::{error_message, warning_message};
use crate::allocator::os;
use crate::allocator::page::{AbandonedPage, HeldPage, OwnedAbandonedPage, Page, PagePtr};
use crate::allocator::page_map;
use crate::allocator::ptr::define_ptr_wrapper;
use crate::allocator::scalar::{
    ArenaIndex, AtomicPurgeExpire, Bin, DiagnosticError, NumaNode, ThreadLocalKey,
};
use crate::allocator::stats::AtomicStats;
use crate::allocator::thread_heap::HeapThreadLinks;
use crate::allocator::thread_heap::{ThreadHeapPtr, create_theap};
use crate::internal::atomic::{AllocLock, AllocMutex};
use crate::internal::intrusive::{IntrusiveLinks, IntrusiveList, Link};
use crate::internal::{DEBUG_MODE, GUARDED_MODE, alloc_debug_assert};
use crate::pal::Pal;

/// Abandoned-page counters are sharded per bin into one bucket for each NUMA
/// node (`node % NUMA_NODE_BUCKETS`) and a last one for `NumaNode::Any`.
const NUMA_NODE_BUCKETS: usize = 8;
const NUMA_ABANDONED_ANY_BUCKET: usize = NUMA_NODE_BUCKETS;
const NUMA_ABANDONED_BUCKETS: usize = NUMA_NODE_BUCKETS + 1;

/// How much memory the abandoned pages of a bin may take up before a thread that
/// found none on its own node takes another node's rather than fresh memory. In
/// bytes, because pages are 64 KiB to 4 MiB: the bound holds for every bin.
pub(crate) const ABANDONED_BACKLOG_BYTES: usize = 2 * MIB;

/// Bit-packed immutable arena summary stored in [`Subproc::arena_meta`] so
/// NUMA/pinned filtering reads 5 local cache lines instead of dereferencing
/// remote-socket [`Arena`] headers.
///
/// Encoding: `0` = unpublished; bit 15 = published; bit 14 = `is_pinned`;
/// bit 8 = `NumaNode::Any`; bits 0..8 = node ID (`0..=255`).
const ARENA_META_PUBLISHED: u16 = 1 << 15;
const ARENA_META_PINNED: u16 = 1 << 14;
const ARENA_META_NUMA_ANY: u16 = 1 << 8;

#[inline(always)]
const fn encode_arena_meta(numa_node: NumaNode, is_pinned: bool) -> u16 {
    let numa_bits = match numa_node {
        NumaNode::Any => ARENA_META_NUMA_ANY,
        NumaNode::Node(n) => n as u16,
    };
    ARENA_META_PUBLISHED | (if is_pinned { ARENA_META_PINNED } else { 0 }) | numa_bits
}

#[inline(always)]
const fn decode_arena_meta(raw: u16) -> Option<(NumaNode, bool)> {
    if (raw & ARENA_META_PUBLISHED) == 0 {
        return None;
    }
    let is_pinned = (raw & ARENA_META_PINNED) != 0;
    let numa_node = if (raw & ARENA_META_NUMA_ANY) != 0 {
        NumaNode::Any
    } else {
        NumaNode::Node((raw & 0x00FF) as u8)
    };
    Some((numa_node, is_pinned))
}

/// Cache-line-isolated purge timer so concurrent purge writes do not false-share
/// with read-mostly subprocess counters (`heap_count`, `arena_reserve_lock`).
#[repr(C, align(64))]
struct AlignedPurgeExpire(AtomicPurgeExpire);

/// Process-wide allocator state. `#[repr(C)]` keeps each lock adjacent to the
/// list head it protects and prevents `#[repr(Rust)]` from packing all
/// `AllocLock` fields onto a single cache line on Unix.
#[repr(C)]
pub struct Subproc {
    arena_count: AtomicUsize,
    arenas: [AtomicPtr<Arena>; MAX_ARENAS],
    arena_meta: [AtomicU16; MAX_ARENAS],
    arena_reserve_lock: AllocLock,
    heaps: AllocMutex<IntrusiveList<SubprocHeapLinks>>,
    thread_total_count: AtomicUsize,
    heap_count: AtomicUsize,
    heap_total_count: AtomicUsize,
    purge_expire: AlignedPurgeExpire,
    stats: AtomicStats,
    #[cfg(rimalloc_inspect)]
    inspect: &'static crate::allocator::inspect::Table,
}

/// Per-heap metadata shared across threads. `#[repr(C)]` keeps each lock on the
/// same cache line as the list it guards, separates independent locks across
/// cache lines, and shards abandoned counts by NUMA bucket so idle remote
/// abandoned pages do not trigger local arena scans or cross-socket RFOs.
/// The counts start past cache line 0, which every arena walk reads.
///
/// Once a heap is published only its atomics, the lists under its locks, and
/// its subprocess-list links change, so a live heap is read through `&HeapMeta`.
#[repr(C)]
pub struct HeapMeta {
    subproc: Option<NonNull<Subproc>>,
    heap_seq: usize,
    /// Links of the subprocess heap list. Other threads rewire them under
    /// that list's lock while this heap is in use, so they are cells that only
    /// the list reaches (`SubprocHeapLinks`).
    next: UnsafeCell<Link<HeapMeta>>,
    prev: UnsafeCell<Link<HeapMeta>>,
    theap: Option<ThreadLocalKey>,
    theaps: AllocMutex<IntrusiveList<HeapThreadLinks>>,
    _line0_pad: [u8; 8],
    abandoned_count: [[AtomicU32; BIN_COUNT]; NUMA_ABANDONED_BUCKETS],
    os_abandoned_pages: AllocMutex<IntrusiveList<OsAbandonedLinks>>,
    arena_pages: [AtomicPtr<ArenaPages>; MAX_ARENAS],
    arena_pages_lock: AllocLock,
    stats: AtomicStats,
}

/// Links of the subprocess heap list (`HeapMeta::prev`/`next`).
pub(crate) struct SubprocHeapLinks;

impl IntrusiveLinks for SubprocHeapLinks {
    type Node = HeapMeta;

    #[inline(always)]
    unsafe fn prev_slot(node: NonNull<HeapMeta>) -> *mut Link<HeapMeta> {
        unsafe { UnsafeCell::raw_get(ptr::addr_of!((*node.as_ptr()).prev)) }
    }

    #[inline(always)]
    unsafe fn next_slot(node: NonNull<HeapMeta>) -> *mut Link<HeapMeta> {
        unsafe { UnsafeCell::raw_get(ptr::addr_of!((*node.as_ptr()).next)) }
    }
}

/// Links of a heap's list of OS-allocated abandoned pages, which reuse the
/// page-queue links (an abandoned page is in no queue).
pub(crate) struct OsAbandonedLinks;

impl IntrusiveLinks for OsAbandonedLinks {
    type Node = Page;

    #[inline(always)]
    unsafe fn prev_slot(node: NonNull<Page>) -> *mut Link<Page> {
        unsafe { PagePtr::from_non_null(node).link_slots().prev }
    }

    #[inline(always)]
    unsafe fn next_slot(node: NonNull<Page>) -> *mut Link<Page> {
        unsafe { PagePtr::from_non_null(node).link_slots().next }
    }
}

impl Subproc {
    /// The process-main subprocess before initialization: no arenas or heaps.
    pub(crate) const fn new_main() -> Self {
        Self {
            arena_count: AtomicUsize::new(0),
            arenas: [const { AtomicPtr::new(ptr::null_mut()) }; MAX_ARENAS],
            arena_meta: [const { AtomicU16::new(0) }; MAX_ARENAS],
            arena_reserve_lock: AllocLock::new(),
            heaps: AllocMutex::new(IntrusiveList::new()),
            thread_total_count: AtomicUsize::new(1),
            heap_count: AtomicUsize::new(0),
            heap_total_count: AtomicUsize::new(0),
            purge_expire: AlignedPurgeExpire(AtomicPurgeExpire::unscheduled()),
            stats: AtomicStats::new(),
            #[cfg(rimalloc_inspect)]
            inspect: &crate::allocator::inspect::TABLE,
        }
    }
}

crate::allocator::inspect::fields!(Subproc {
    arena_count,
    arenas,
    heaps = core::mem::offset_of!(Subproc, heaps)
        + AllocMutex::<IntrusiveList<SubprocHeapLinks>>::DATA_OFFSET,
    stats,
});

impl HeapMeta {
    /// The process-main heap of `subproc`, before initialization links it
    /// into that subprocess's heap list and to the main thread heap.
    pub(crate) const fn new_main(subproc: NonNull<Subproc>) -> Self {
        Self {
            subproc: Some(subproc),
            heap_seq: 0,
            next: UnsafeCell::new(None),
            prev: UnsafeCell::new(None),
            theap: None,
            theaps: AllocMutex::new(IntrusiveList::new()),
            _line0_pad: [0; 8],
            abandoned_count: [const { [const { AtomicU32::new(0) }; BIN_COUNT] };
                NUMA_ABANDONED_BUCKETS],
            os_abandoned_pages: AllocMutex::new(IntrusiveList::new()),
            arena_pages: [const { AtomicPtr::new(ptr::null_mut()) }; MAX_ARENAS],
            arena_pages_lock: AllocLock::new(),
            stats: AtomicStats::new(),
        }
    }
}

crate::allocator::inspect::fields!(HeapMeta {
    heap_seq,
    next,
    theaps = core::mem::offset_of!(HeapMeta, theaps)
        + AllocMutex::<IntrusiveList<HeapThreadLinks>>::DATA_OFFSET,
    os_abandoned_pages = core::mem::offset_of!(HeapMeta, os_abandoned_pages)
        + AllocMutex::<IntrusiveList<OsAbandonedLinks>>::DATA_OFFSET,
    arena_pages,
    stats,
});

// There is one subprocess, the static `SUBPROC_MAIN`, never freed (process
// teardown only drains it): every subprocess reference is `&'static Subproc`.
// All its fields are atomics or locks, so it is `Sync` and shared freely.
impl Subproc {
    #[inline(always)]
    pub(crate) fn arena_count(&self, order: Ordering) -> usize {
        self.arena_count.load(order)
    }

    #[inline(always)]
    pub(crate) fn arena_reserve_lock(&self) -> &AllocLock {
        &self.arena_reserve_lock
    }

    /// The subprocess's heap list, under its lock.
    #[inline(always)]
    pub(crate) fn heaps_list(&self) -> &AllocMutex<IntrusiveList<SubprocHeapLinks>> {
        &self.heaps
    }

    #[inline(always)]
    pub(crate) fn thread_total_count_cell(&self) -> &AtomicUsize {
        &self.thread_total_count
    }

    #[inline(always)]
    pub(crate) fn heap_count_cell(&self) -> &AtomicUsize {
        &self.heap_count
    }

    #[inline(always)]
    pub(crate) fn arena_slot(&self, idx: ArenaIndex) -> &AtomicPtr<Arena> {
        &self.arenas[idx.get() as usize]
    }

    /// Publishes an arena's immutable `(numa_node, is_pinned)` summary in the
    /// compact side-table after its pointer slot is published.
    #[inline(always)]
    pub(crate) fn set_arena_meta(&self, idx: ArenaIndex, numa_node: NumaNode, is_pinned: bool) {
        self.arena_meta[idx.get() as usize]
            .store(encode_arena_meta(numa_node, is_pinned), Ordering::Release);
    }

    #[cfg(rimalloc_os_process)]
    #[inline(always)]
    pub(crate) fn clear_arena_meta(&self, idx: ArenaIndex) {
        self.arena_meta[idx.get() as usize].store(0, Ordering::Release);
    }

    /// Checks whether slot `idx` holds a published arena matching `(match_numa,
    /// numa_node, allow_pinned)` without dereferencing remote-NUMA arena headers
    /// on the steady-state path.
    #[inline]
    pub(crate) fn arena_slot_matches(
        &self,
        idx: ArenaIndex,
        match_numa: MatchNuma,
        numa_node: NumaNode,
        allow_pinned: AllowPinned,
    ) -> bool {
        let raw = self.arena_meta[idx.get() as usize].load(Ordering::Acquire);
        if let Some((arena_numa, is_pinned)) = decode_arena_meta(raw) {
            return arena_matches_request(
                arena_numa,
                is_pinned,
                match_numa,
                numa_node,
                allow_pinned,
            );
        }
        self.arena_at(idx)
            .is_some_and(|arena| arena.matches_request(match_numa, numa_node, allow_pinned))
    }

    #[inline(always)]
    pub(crate) fn arena_count_cell(&self) -> &AtomicUsize {
        &self.arena_count
    }

    #[inline(always)]
    pub(crate) fn purge_expire_cell(&self) -> &AtomicPurgeExpire {
        &self.purge_expire.0
    }

    #[inline(always)]
    pub(crate) fn heap_total_count_cell(&self) -> &AtomicUsize {
        &self.heap_total_count
    }

    #[inline(always)]
    pub(crate) fn stats(&self) -> &AtomicStats {
        &self.stats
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
    /// The heap this handle points to.
    ///
    /// # Safety
    /// The heap must be initialized and stay live for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn as_ref<'a>(self) -> &'a HeapMeta {
        // SAFETY: the caller's contract.
        unsafe { &*self.as_ptr() }
    }

    /// # Safety
    /// The heap pointer must refer to writable heap metadata that is not yet
    /// published.
    #[inline(always)]
    pub(crate) unsafe fn set_theap_key(self, key: Option<ThreadLocalKey>) {
        unsafe { ptr::write(ptr::addr_of_mut!((*self.as_ptr()).theap), key) };
    }

    /// # Safety
    /// The heap pointer must refer to writable heap metadata that is not yet
    /// published.
    #[inline(always)]
    pub(crate) unsafe fn set_subproc(self, subproc: &'static Subproc) {
        unsafe {
            ptr::write(
                ptr::addr_of_mut!((*self.as_ptr()).subproc),
                Some(NonNull::from(subproc)),
            )
        };
    }
}

impl HeapMeta {
    /// The subprocess, which every heap is created with: the never-freed
    /// `SUBPROC_MAIN`.
    #[inline(always)]
    pub(crate) fn subproc(&self) -> &'static Subproc {
        alloc_debug_assert!(self.subproc.is_some());
        // SAFETY: the main heap is created with its subprocess and `create`
        // sets one before publishing a heap; the subprocess is never freed.
        unsafe { self.subproc.unwrap_unchecked().as_ref() }
    }

    /// The heap's thread-heap list, under its lock.
    #[inline(always)]
    pub(crate) fn thread_heaps_list(&self) -> &AllocMutex<IntrusiveList<HeapThreadLinks>> {
        &self.theaps
    }

    #[inline(always)]
    pub(crate) fn arena_pages_lock(&self) -> &AllocLock {
        &self.arena_pages_lock
    }

    /// The heap's list of OS-allocated abandoned pages, under its lock.
    #[inline(always)]
    pub(crate) fn os_abandoned_list(&self) -> &AllocMutex<IntrusiveList<OsAbandonedLinks>> {
        &self.os_abandoned_pages
    }

    #[inline(always)]
    pub(crate) fn stats(&self) -> &AtomicStats {
        &self.stats
    }

    /// The bucket that counts the abandoned pages of arenas on `arena_numa`.
    #[inline(always)]
    const fn abandoned_bucket(arena_numa: NumaNode) -> usize {
        match arena_numa {
            NumaNode::Any => NUMA_ABANDONED_ANY_BUCKET,
            NumaNode::Node(n) => n as usize % NUMA_NODE_BUCKETS,
        }
    }

    /// Counts a page abandoned in an arena on `arena_numa` (the node of the
    /// page's arena, not of the calling thread).
    #[inline(always)]
    pub(crate) fn inc_abandoned_count(&self, bin: Bin, arena_numa: NumaNode) {
        self.abandoned_count[Self::abandoned_bucket(arena_numa)][bin.as_usize()]
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Undoes [`Self::inc_abandoned_count`] for the same arena node.
    #[inline(always)]
    pub(crate) fn dec_abandoned_count(&self, bin: Bin, arena_numa: NumaNode) {
        self.abandoned_count[Self::abandoned_bucket(arena_numa)][bin.as_usize()]
            .fetch_sub(1, Ordering::Relaxed);
    }

    /// Fast pre-filter before scanning arenas for an abandoned page in `bin`:
    /// checks only the NUMA buckets that could hold a matching arena so idle
    /// abandoned pages on other sockets never trigger remote arena scans.
    #[inline]
    pub(crate) fn has_abandoned<P: Pal>(
        &self,
        bin: Bin,
        numa_node: NumaNode,
        match_numa: MatchNuma,
    ) -> bool {
        let any_in = |bucket: usize| {
            self.abandoned_count[bucket][bin.as_usize()].load(Ordering::Relaxed) != 0
        };
        match numa_node {
            NumaNode::Any if os::numa_node_count::<P>() <= 1 => any_in(NUMA_ABANDONED_ANY_BUCKET),
            NumaNode::Any => (0..NUMA_ABANDONED_BUCKETS).any(any_in),
            NumaNode::Node(_) if match_numa.get() => {
                any_in(Self::abandoned_bucket(numa_node)) || any_in(NUMA_ABANDONED_ANY_BUCKET)
            }
            // `MatchNuma(false)` never matches `NumaNode::Any` arenas; check all
            // node buckets, since nodes that share a bucket cannot be told apart.
            NumaNode::Node(_) => (0..NUMA_NODE_BUCKETS).any(any_in),
        }
    }

    /// Whether so many abandoned pages of `bin` lie idle that a thread which
    /// found none on its own node should take another node's. Without this, work
    /// that moves to another node leaves its half-empty pages behind for as long
    /// as they hold a live block, once for every node it visits.
    #[inline]
    pub(crate) fn has_abandoned_backlog(&self, bin: Bin, page_size: usize) -> bool {
        self.abandoned_total(bin).saturating_mul(page_size) >= ABANDONED_BACKLOG_BYTES
    }

    pub(crate) fn abandoned_total(&self, bin: Bin) -> usize {
        let b = bin.as_usize();
        self.abandoned_count
            .iter()
            .map(|bucket| bucket[b].load(Ordering::Relaxed) as usize)
            .sum()
    }

    #[inline(always)]
    pub(crate) fn heap_seq(&self) -> usize {
        self.heap_seq
    }

    #[inline(always)]
    pub(crate) fn theap_key(&self) -> Option<ThreadLocalKey> {
        self.theap
    }

    #[inline(always)]
    pub(crate) fn arena_pages_slot(&self, idx: ArenaIndex) -> &AtomicPtr<ArenaPages> {
        &self.arena_pages[idx.get() as usize]
    }
}

/// A heap that stays live for `'a`: the main heap (`'static`), the heap behind
/// a current-thread heap proof or a held page, or a public `Heap` while it is
/// borrowed. It keeps the heap's own pointer, to store and compare, and reads
/// the heap's metadata as `&HeapMeta`.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HeapRef<'a> {
    heap: HeapPtr,
    _live: PhantomData<&'a HeapMeta>,
}

impl HeapRef<'_> {
    /// # Safety
    /// `heap` must be initialized and stay live for the returned lifetime.
    #[inline(always)]
    pub(crate) const unsafe fn new_unchecked(heap: HeapPtr) -> Self {
        Self {
            heap,
            _live: PhantomData,
        }
    }

    #[inline(always)]
    pub(crate) fn ptr(self) -> HeapPtr {
        self.heap
    }

    #[inline(always)]
    pub(crate) fn is_main(self) -> bool {
        self.heap.is_main()
    }
}

impl core::ops::Deref for HeapRef<'_> {
    type Target = HeapMeta;

    #[inline(always)]
    fn deref(&self) -> &HeapMeta {
        // SAFETY: the heap is live for this handle's lifetime.
        unsafe { self.heap.as_ref() }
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

/// A non-main heap that the caller is destroying.
#[repr(transparent)]
pub(crate) struct OwnedHeap(HeapPtr);

impl OwnedHeap {
    /// # Safety
    /// `heap` must be a live heap that the caller is destroying, quiescent as
    /// [`destroy`] describes: no other thread uses it or any of its blocks,
    /// during the destruction or after it, and no other path destroys it.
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

    #[cfg(test)]
    #[inline(always)]
    pub(crate) fn ptr(&self) -> HeapPtr {
        self.0
    }

    /// Take the heap out of its subprocess's list of heaps, then free its
    /// thread heaps, handing their pages to the heap.
    pub(crate) fn unlink_and_drain<P: Pal>(self) -> DrainedHeap {
        let heap = self.0;
        // SAFETY: a live non-main heap is in its subprocess's list from its
        // creation until this, which consumes the only claim to destroy it;
        // in the destroy epoch no thread heap attaches to it meanwhile.
        unsafe {
            heap.as_ref().subproc().remove_heap::<P>(heap);
            heap.drain_theaps::<P>();
        }
        DrainedHeap(heap)
    }
}

/// A heap being destroyed that is out of its subprocess's list and has no
/// thread heaps: what is left is its pages, which [`Self::destroy_pages`]
/// releases, and its own metadata, which [`Self::free_meta`] frees.
#[repr(transparent)]
pub(crate) struct DrainedHeap(HeapPtr);

impl DrainedHeap {
    /// The heap, live until [`Self::free_meta`] consumes this.
    #[inline(always)]
    fn heap(&self) -> HeapRef<'_> {
        // SAFETY: above.
        unsafe { HeapRef::new_unchecked(self.0) }
    }
}

mod subproc_heaps {
    use core::sync::atomic::Ordering;

    use super::{HeapPtr, HeapRef, Pal, Subproc};

    impl Subproc {
        /// # Safety
        /// `heap` must be a freshly initialized heap whose subprocess list links are
        /// not yet published.
        pub(super) unsafe fn push_heap<P: Pal>(&self, heap: HeapPtr) {
            unsafe {
                let _ = self.heaps_list().lock::<P>().push_front(heap.as_non_null());
                self.heap_count_cell().fetch_add(1, Ordering::Relaxed);
                self.stats().heaps.increase(1);
            }
        }

        /// # Safety
        /// `heap` must be linked in this subprocess's heap list.
        pub(super) unsafe fn remove_heap<P: Pal>(&self, heap: HeapPtr) {
            unsafe {
                self.heap_count_cell().fetch_sub(1, Ordering::Relaxed);
                self.stats().heaps.decrease(1);
                self.heaps_list().lock::<P>().unlink(heap.as_non_null());
            }
        }

        /// Calls `visit` for each heap in the subprocess heap list, under its
        /// lock, which keeps each listed heap live for the call.
        ///
        /// # Safety
        /// `visit` must not lock the heap list or unwind.
        pub(crate) unsafe fn visit_heaps<P: Pal>(&self, visit: impl FnMut(HeapRef<'_>)) {
            let heaps = self.heaps_list().lock::<P>();
            // SAFETY: a heap leaves the list, under this lock, before it is freed.
            unsafe { heaps.iter() }
                .map(|heap| unsafe { HeapRef::new_unchecked(HeapPtr::from_non_null(heap)) })
                .for_each(visit);
        }
    }
}

mod os_abandoned {
    use super::{HeapMeta, Pal};
    use crate::allocator::page::PagePtr;

    impl HeapMeta {
        /// # Safety
        /// `page` must be an abandoned non-arena page whose list links are
        /// currently clear.
        pub(crate) unsafe fn push_os_abandoned<P: Pal>(&self, page: PagePtr) {
            // SAFETY: the caller's contract.
            unsafe {
                let _ = self
                    .os_abandoned_list()
                    .lock::<P>()
                    .push_front(page.as_non_null());
            }
        }

        /// # Safety
        /// `page` must be linked in this heap's OS abandoned-page list or have
        /// already-clear list links.
        pub(crate) unsafe fn remove_os_abandoned<P: Pal>(&self, page: PagePtr) {
            // SAFETY: the caller's contract.
            unsafe {
                self.os_abandoned_list()
                    .lock::<P>()
                    .unlink(page.as_non_null())
            };
        }

        pub(super) fn os_abandoned_is_empty<P: Pal>(&self) -> bool {
            self.os_abandoned_list().lock::<P>().is_empty()
        }

        /// Whether `target` is in the list; `target` is only compared, never
        /// dereferenced.
        pub(super) fn os_abandoned_contains<P: Pal>(&self, target: PagePtr) -> bool {
            let pages = self.os_abandoned_list().lock::<P>();
            // SAFETY: the held lock keeps the list's pages linked for the walk.
            unsafe { pages.iter() }.any(|node| node == target.as_non_null())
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
/// The caller must exclusively own the page's block area, with no block of it
/// in use by the program.
unsafe fn unguard_remaining_page_blocks<P: Pal>(page: HeldPage<'_>) {
    if !GUARDED_MODE {
        return;
    }
    if page.all_free() || page.memid().is_pinned() || !page.has_interior_pointers() {
        return;
    }
    let block_size = page.block_size().get();
    if block_size <= os::page_size::<P>() {
        return;
    }
    let handed_out = block_size * page.capacity().as_usize();
    // Best effort, as in mimalloc: a failure is reported as a warning, and the
    // page is being destroyed, so only a later reuse of its memory can fault.
    // SAFETY: the range is the part of the page's block area that was ever
    // handed out, all of it mapped and the caller's.
    let _ = unsafe { os::unprotect::<P>(page.start().as_ptr(), handed_out) };
}

/// Releases one page of a heap that is being destroyed, whatever blocks are
/// still allocated in it.
///
/// # Safety
/// `page_ptr` must be a live page of a [`DrainedHeap`]: one its page table or
/// its list of OS-backed abandoned pages names. A remote free that published
/// before the destroy began is collected here.
unsafe fn destroy_heap_page<P: Pal>(page_ptr: PagePtr) {
    // SAFETY: in the destroy epoch this thread is the only one acting on the
    // heap's pages, so it holds each of them until it releases it below.
    let page = unsafe { page_ptr.as_held() };
    let owned = if page.is_abandoned() {
        // Pages detached during `HeapPtr::drain_theaps` arrive pre-claimed
        // (`page_ptr.is_owned()`) so no concurrent remote `free` can
        // mutate `arena_pages` or `os_abandoned_pages` across the handoff.
        // Previously abandoned pages acquire that ownership claim here.
        let owned = if page.is_owned() {
            unsafe { OwnedAbandonedPage::new_unchecked(page_ptr) }
        } else {
            let abandoned = unsafe { AbandonedPage::new_unchecked(page_ptr) };
            let Ok(owned) = abandoned.try_claim_ownership() else {
                alloc_debug_assert!(false);
                return;
            };
            owned
        };
        let owned = owned.unpublish::<P>(None);
        // SAFETY: an abandoned page has no owner; this drops a stale hint.
        unsafe { page.set_theap_raw(ptr::null_mut()) };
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
            page.set_theap(None);
            OwnedAbandonedPage::unpublished_unchecked(page_ptr)
        }
    };
    // Drain remote frees published before the epoch, so the page's free lists
    // are consistent when it is released.
    owned.collect_free_lists::<P>(false);
    // Both branches above leave the page abandoned and exclusively owned.
    alloc_debug_assert!(page.is_abandoned());
    alloc_debug_assert!(page.is_owned());

    // SAFETY: claimed ownership keeps the used count stable. Whatever is still allocated is
    // released with the page, so the count is reset first; the detached, abandoned, owned page
    // then goes through the null current-thread release path.
    unsafe {
        unguard_remaining_page_blocks::<P>(owned.held());
        let all_free = owned.into_all_free_for_destroy();
        let _ = all_free.release_to_arena::<P>(None);
    }
}

impl DrainedHeap {
    /// Release every page of the heap: those in its arenas, then its OS-backed
    /// abandoned ones, whatever blocks are still allocated in them.
    #[inline(never)]
    pub(crate) fn destroy_pages<P: Pal>(&self) {
        let heap = self.heap();
        for arena in ArenaRingIter::for_heap(heap, 0) {
            if let Some(table) = heap.arena_pages(arena) {
                let _ = table.pages().for_each_set(|slice_index| {
                    // SAFETY: a set bit in the heap's table marks a page of the
                    // heap that starts at that slice.
                    unsafe { destroy_heap_page::<P>(arena.page_at_slice::<P>(slice_index)) };
                    ControlFlow::Continue(())
                });
            }
        }

        // The list as it stood when the lock was briefly taken: each page's
        // `next` link is read before the page is yielded, so the page can be
        // unlinked and released. No other thread changes the list during the
        // destroy.
        let head = heap.os_abandoned_list().lock::<P>().head();
        // SAFETY: as above; the list's pages are live until released here.
        let pages = unsafe { crate::internal::intrusive::iter::<OsAbandonedLinks>(head) };
        for current in pages.map(PagePtr::from_non_null) {
            // SAFETY: the list holds abandoned OS-backed pages of the heap.
            unsafe { destroy_heap_page::<P>(current) };
        }

        if DEBUG_MODE {
            for arena in ArenaRingIter::for_heap(heap, 0) {
                alloc_debug_assert!(
                    heap.arena_pages(arena)
                        .is_none_or(|table| table.pages().is_all_clear())
                );
            }
            alloc_debug_assert!(heap.os_abandoned_is_empty::<P>());
            for i in 0..BIN_COUNT {
                let Some(bin) = Bin::new(i as u16) else {
                    alloc_debug_assert!(false);
                    continue;
                };
                alloc_debug_assert!(heap.abandoned_total(bin) == 0);
            }
        }
    }

    /// Free the heap's own metadata: its page tables, its thread-local key and
    /// the heap itself, after folding its statistics into the main heap's.
    /// Pages not released by [`Self::destroy_pages`] first are leaked.
    pub(crate) fn free_meta<P: Pal>(self) {
        let heap = self.0;
        let heap_raw = heap.as_ptr();
        // SAFETY: the heap is live, out of every list and with no thread
        // heaps, so this thread alone reaches its metadata. Each atomic swap
        // detaches one page table before it is freed; no slot is read after.
        unsafe {
            alloc_debug_assert!(!heap.is_main());
            let _lock = heap.as_ref().arena_pages_lock().lock::<P>();
            for arena_pages in &mut (*heap_raw).arena_pages {
                let pages = arena_pages.swap(ptr::null_mut(), Ordering::Relaxed);
                if !pages.is_null() {
                    free::<P>(pages.cast());
                }
            }
        }

        // SAFETY: as above; the main heap is live, and takes the statistics.
        unsafe {
            heap_main_stats::<P>().merge_atomic(heap.as_ref().stats());
        }

        // SAFETY: the heap is now drained, merged, and unlinked. Its TLS key and
        // three unheld locks remain live and exclusively owned for ordered
        // destruction. Preserve TLS release before lock destruction and destroy
        // the locks in their original order. The final `free` consumes the heap
        // backing, so no access through `heap_raw` or `heap` follows this block.
        unsafe {
            if let Some(key) = heap.as_ref().theap_key() {
                key.free::<P>();
            }
            free::<P>(heap_raw.cast::<c_void>());
        }
    }
}

impl HeapRef<'_> {
    /// Checks whether `target_page` belongs to `self` without ever dereferencing
    /// `target_page`: it is used solely as an address.
    ///
    /// This makes ownership queries immune to concurrent unmapping or reuse of
    /// foreign pages returned by a lockless page-map lookup.
    fn contains_page_local<P: Pal>(self, target_page: PagePtr) -> bool {
        let target_addr = target_page.as_ptr() as usize;

        // 1. Check all arena-backed pages registered to this heap via its per-arena
        // bitmaps (atomic reads; never touches `target_page`).
        for arena in ArenaRingIter::for_heap(self, 0) {
            let Some(table) = self.arena_pages(arena) else {
                continue;
            };
            let (slice_count, base) = (
                arena.slice_count().get() as usize,
                arena.pages_meta().addr(),
            );
            if let Some(offset) = target_addr.checked_sub(base)
                && offset.is_multiple_of(size_of::<Page>())
            {
                let slice_index = offset / size_of::<Page>();
                if slice_index < slice_count && table.pages().is_set(slice_index) {
                    return true;
                }
            }
        }

        // 2. Check active (potentially OS-backed) pages on the calling thread's
        // local thread heap for `self` without initializing a new thread heap.
        // SAFETY: reading thread-initialization state and the current thread's
        // own `theap` for `self` is exclusively thread-local.
        if unsafe { thread_is_initialized::<P>() }
            && let Some(theap) = self.theap_peek::<P>()
            && unsafe { theap.as_ref().is_initialized() && theap.as_ref().page_count() > 0 }
        {
            for bin in 0..BIN_COUNT {
                // SAFETY: `theap` is exclusively owned by the calling thread,
                // so every page on its queues is live and cannot be unmapped
                // concurrently.
                let queue = unsafe { theap.as_ref().page_queue(Bin::new_unchecked(bin as u16)) };
                if unsafe { queue.contains(target_page) } {
                    return true;
                }
            }
        }

        // 3. Check abandoned OS-backed pages under `self`'s OS-abandoned lock.
        self.os_abandoned_contains::<P>(target_page)
    }

    /// Checks whether `p`, which may be null or arbitrary, maps to a registered
    /// page slice currently owned by `self`.
    pub(crate) fn contains_ptr<P: Pal>(self, p: *const c_void) -> bool {
        // SAFETY: the lookup takes any address.
        let Some(target_page) = (unsafe { page_map::lookup_registered::<P, _>(p) }) else {
            return false;
        };
        self.contains_page_local::<P>(target_page)
    }

    /// # Safety
    /// `self` must be a non-main heap whose reserved TLS key `key` is currently
    /// unset for this thread.
    #[inline(never)]
    unsafe fn init_theap_slot<P: Pal>(self, key: ThreadLocalKey) -> Option<ThreadHeapPtr> {
        // Reserve this current-thread slot before allocating the thread heap
        // so final publication cannot fail due to slot-table growth.
        if !key.reserve::<P>() {
            error_message::<P>(
                DiagnosticError::Corruption,
                format_args!("unable to allocate memory for thread local storage\n"),
            );
            return None;
        }
        let default_theap = default_theap_safe::<P>();
        if !unsafe { default_theap.as_ref().is_initialized() } {
            return None;
        }
        let Some(theap) =
            (unsafe { create_theap::<P>(self.ptr(), default_theap.as_ref().tld_local()) })
        else {
            error_message::<P>(
                DiagnosticError::Corruption,
                format_args!("unable to allocate memory for a thread local heap\n"),
            );
            return None;
        };
        // Cannot fail: `reserve` above grew this thread's slot table to hold `key`.
        let published = key.store::<P>(theap);
        alloc_debug_assert!(published);
        Some(theap)
    }

    /// The calling thread's thread heap for this heap, if it has one.
    #[inline(never)]
    pub(crate) fn peek_theap<P: Pal>(self) -> Option<ThreadHeapPtr> {
        if self.is_main() {
            Some(main_theap_safe::<P>())
        } else {
            self.theap_key().and_then(ThreadLocalKey::load::<P>)
        }
    }

    /// The calling thread's thread heap for this heap, created on first use.
    #[inline(never)]
    pub(crate) fn get_or_init_theap<P: Pal>(self) -> Option<ThreadHeapPtr> {
        let theap = if self.is_main() {
            main_theap_safe::<P>()
        } else {
            let Some(key) = self.theap_key() else {
                alloc_debug_assert!(false);
                error_message::<P>(
                    DiagnosticError::Corruption,
                    format_args!(
                        "no thread-local reserved for heap ({:p})\n",
                        self.ptr().as_ptr()
                    ),
                );
                return None;
            };
            match key.load::<P>() {
                Some(existing) => existing,
                None => unsafe { self.init_theap_slot::<P>(key) }?,
            }
        };
        unsafe { theap_cached_set::<P>(Some(theap)) };
        Some(theap)
    }
}

/// # Safety
///
/// The allocator runtime must be initialized or safe to initialize on this
/// thread. The returned heap, when non-null, owns initialized metadata linked
/// into its subprocess and must later be released through heap destruction.
pub(crate) unsafe fn create<P: Pal>() -> *mut HeapMeta {
    thread_init::<P>();
    let heap_main_ptr = heap_main::<P>();
    // SAFETY: `heap_main` is the initialized allocation owner. The construction
    // contract keeps allocator callbacks and state valid; a nonnull result is
    // uniquely owned zeroed storage for one complete `HeapMeta`.
    let Some(block) =
        (unsafe { heap_main_ptr.alloc_with_usable::<P>(size_of::<HeapMeta>(), true) })
    else {
        return ptr::null_mut();
    };
    let heap = block.as_c_void().cast::<HeapMeta>();
    let heap_ptr = unsafe { HeapPtr::new_unchecked(heap) };

    let Some(theap_slot) = ThreadLocalKey::create::<P>() else {
        error_message::<P>(
            DiagnosticError::Corruption,
            format_args!("unable to dynamically create a thread local for a heap\n"),
        );
        // SAFETY: the zeroed heap metadata remains uniquely owned and
        // unpublished, so TLS-slot failure rollback releases it exactly once.
        unsafe { free::<P>(heap.cast::<c_void>()) };
        return ptr::null_mut();
    };

    // SAFETY: `heap` is uniquely owned, writable, zeroed backing for a complete
    // heap and remains unpublished. `heap_main` and its initialized subprocess
    // stay live and stable. The arena-ID contract permits the top-level arena
    // projection. Initialize identity, counter, policy, stats, and lock fields
    // in their original order before publication.
    let subproc = unsafe {
        let subproc = heap_main_ptr.subproc();
        heap_ptr.set_theap_key(Some(theap_slot));
        heap_ptr.set_subproc(subproc);
        (*heap).heap_seq = subproc
            .heap_total_count_cell()
            .fetch_add(1, Ordering::Relaxed);
        ptr::addr_of_mut!((*heap).theaps).write(AllocMutex::new(IntrusiveList::new()));
        ptr::addr_of_mut!((*heap).os_abandoned_pages).write(AllocMutex::new(IntrusiveList::new()));
        ptr::addr_of_mut!((*heap).arena_pages_lock).write(AllocLock::new());
        subproc
    };

    // SAFETY: initialization above produced a fully initialized, still-unlinked
    // heap associated with this live subprocess. The subprocess-list lock
    // serializes terminal intrusive publication and its count/stat updates.
    unsafe {
        subproc.push_heap::<P>(heap_ptr);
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
pub(crate) unsafe fn destroy<P: Pal>(heap: *mut HeapMeta) {
    let Some(heap) = HeapPtr::new(heap) else {
        return;
    };
    let Some(heap) = (unsafe { OwnedHeap::new(heap) }) else {
        warning_message::<P>(format_args!("cannot destroy the main heap\n"));
        return;
    };
    // Unlink from the subprocess heap list first, under its lock, so
    // concurrent `Stats::capture()` / `visit_heaps` callers never observe
    // half-drained heap state or race `AtomicStats::merge_atomic`'s zeroing.
    let heap = heap.unlink_and_drain::<P>();
    heap.destroy_pages::<P>();
    heap.free_meta::<P>();
}

/// # Safety
///
/// `p` may be null. A non-null pointer must be suitable for mimalloc's safe
/// page lookup, such as an allocation pointer or supported interior pointer.
pub(crate) unsafe fn check_owned<P: Pal>(p: *const c_void) -> bool {
    // Only read the immortal atomic page map; never dereference the returned
    // page metadata pointer, which could be unmapped concurrently by another
    // thread.
    unsafe { page_map::lookup_registered::<P, _>(p) }.is_some()
}

#[cfg(test)]
mod tests;
