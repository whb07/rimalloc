//! Page metadata layout (`Page`), pointer wrapper (`PagePtr`), geometry, and owner/flag words.

use core::cell::{Cell, UnsafeCell};
use core::num::{NonZeroU8, NonZeroUsize};
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::allocator::arena::ARENA_SLICE_SIZE;
use crate::allocator::block::{
    AtomicThreadFree, AvailableFreeList, Block, BlockPtr, LocalFreeList, PageKeys,
};
use crate::allocator::config::{
    LARGE_MAX_OBJ_SIZE, PAGE_ALIGN, PAGE_FLAG_MASK, PAGE_HAS_INTERIOR_POINTERS, PAGE_IN_FULL_QUEUE,
    THREADID_ABANDONED_MAPPED,
};
use crate::allocator::heap::{HeapMeta, HeapPtr};
use crate::allocator::init::heap_main;
use crate::allocator::memid::MemId;
use crate::allocator::model_trace::model_event;
use crate::allocator::ptr::{define_ptr_wrapper, ptr_align_down, ptr_is_aligned};
use crate::allocator::scalar::{
    BlockSize, PageCapacity, ReservedBlockCount, UsableSize, UsedBlockCount,
};
use crate::allocator::thread_heap::{ThreadHeap, ThreadHeapPtr};
use crate::internal::alloc_debug_assert;

#[cfg(any(
    feature = "secure",
    debug_assertions,
    feature = "track-valgrind",
    feature = "track-asan"
))]
mod page_keys_slot {
    use super::PageKeys;

    /// Per-page freelist/padding key storage.
    #[repr(transparent)]
    #[derive(Clone, Copy)]
    pub struct PageKeysSlot([usize; 2]);

    impl PageKeysSlot {
        pub(crate) const ZERO: Self = Self([0, 0]);

        #[inline(always)]
        pub(crate) unsafe fn read(this: *const Self) -> PageKeys {
            PageKeys::from_raw(unsafe { core::ptr::read(this).0 })
        }

        #[inline(always)]
        pub(crate) unsafe fn write(this: *mut Self, keys: PageKeys) {
            unsafe { core::ptr::write(this, Self(*keys.as_raw())) };
        }
    }
}

#[cfg(not(any(
    feature = "secure",
    debug_assertions,
    feature = "track-valgrind",
    feature = "track-asan"
)))]
mod page_keys_slot {
    use super::PageKeys;

    /// Zero-sized placeholder when neither freelist encoding nor padding is enabled.
    /// Alignment matches `usize` (and adjacent pointer fields) so `#[repr(C)]` layout
    /// adds zero bytes of padding.
    #[repr(transparent)]
    #[derive(Clone, Copy)]
    pub struct PageKeysSlot([usize; 0]);

    impl PageKeysSlot {
        pub(crate) const ZERO: Self = Self([]);

        #[inline(always)]
        pub(crate) unsafe fn read(_this: *const Self) -> PageKeys {
            PageKeys::from_raw([0, 0])
        }

        #[inline(always)]
        pub(crate) unsafe fn write(_this: *mut Self, _keys: PageKeys) {}
    }
}

pub use page_keys_slot::PageKeysSlot;

/// The visibility of the writers of a page's lists and counters (`free`,
/// `local_free`, `used`, `capacity`, `free_is_zero`): the page kernel only, so no
/// code outside `crate::allocator::page` can write one page's list or count into
/// another (`page_changes_by_ops` in `formal/Rimalloc/Proofs/Access.lean`). Test
/// and bench-diagnostics builds widen it for fixtures that lay pages out by hand.
#[cfg(not(any(test, feature = "bench-diagnostics")))]
macro_rules! kernel_writer {
    ($(#[$m:meta])* unsafe fn $($rest:tt)*) => {
        $(#[$m])* pub(in crate::allocator::page) unsafe fn $($rest)*
    };
}
#[cfg(any(test, feature = "bench-diagnostics"))]
macro_rules! kernel_writer {
    ($(#[$m:meta])* unsafe fn $($rest:tt)*) => {
        $(#[$m])* pub(crate) unsafe fn $($rest)*
    };
}

/// Page metadata. Fields are private to the page module tree; everything else
/// goes through [`PagePtr`]. Nullable pointers are `Option<NonNull<_>>`, which
/// has the same layout as a raw pointer with `None` as null, so the offsets the
/// release assembly relies on are unchanged.
///
/// A field's type says who writes it once the page is published:
///
/// * plain fields (`reserved`, `block_size`, `start`, `keys`, `heap`, `memid`)
///   are written only while the page is set up or released;
/// * atomic fields (`xthread_id`, `xthread_free`) are written by any thread;
/// * `Cell` fields are written by the thread that holds the page (its owner,
///   or the thread that claimed it), and read by no other;
/// * the `next` and `prev` links are also written by the neighbours' holders
///   under the lock of a heap's list of abandoned OS-backed pages, so they are
///   `UnsafeCell` slots that only the queue and list kernels touch.
///
/// The cells make `Page` `!Sync`, as it should be: a page is shared between
/// threads only through `PagePtr` and the capabilities built on it.
#[repr(C)]
pub struct Page {
    pub(in crate::allocator::page) xthread_id: AtomicPageThreadId,
    pub(in crate::allocator::page) free: Cell<Option<NonNull<Block>>>,
    pub(in crate::allocator::page) used: Cell<u16>,
    pub(in crate::allocator::page) capacity: Cell<u16>,
    pub(in crate::allocator::page) reserved: u16,
    pub(in crate::allocator::page) retire_expire: Cell<u8>,
    pub(in crate::allocator::page) free_is_zero: Cell<bool>,
    pub(in crate::allocator::page) local_free: Cell<Option<NonNull<Block>>>,
    pub(in crate::allocator::page) xthread_free: AtomicThreadFree,
    pub(in crate::allocator::page) block_size: usize,
    pub(in crate::allocator::page) start: Option<NonNull<u8>>,
    pub(in crate::allocator::page) keys: PageKeysSlot,
    pub(in crate::allocator::page) theap: Cell<Option<NonNull<ThreadHeap>>>,
    pub(in crate::allocator::page) heap: Option<NonNull<HeapMeta>>,
    pub(in crate::allocator::page) next: UnsafeCell<Option<NonNull<Page>>>,
    pub(in crate::allocator::page) prev: UnsafeCell<Option<NonNull<Page>>>,
    pub(in crate::allocator::page) slice_committed: Cell<usize>,
    pub(in crate::allocator::page) memid: MemId,
}

impl Page {
    /// The empty-page sentinel's contents: no blocks, so every free list is
    /// empty and every allocation from it misses.
    pub(crate) const fn empty() -> Self {
        Self {
            xthread_id: AtomicPageThreadId::new(0),
            free: Cell::new(None),
            used: Cell::new(0),
            capacity: Cell::new(0),
            reserved: 0,
            retire_expire: Cell::new(0),
            free_is_zero: Cell::new(false),
            local_free: Cell::new(None),
            xthread_free: AtomicThreadFree::empty(),
            block_size: 0,
            start: None,
            keys: PageKeysSlot::ZERO,
            theap: Cell::new(None),
            heap: None,
            next: UnsafeCell::new(None),
            prev: UnsafeCell::new(None),
            slice_committed: Cell::new(ARENA_SLICE_SIZE),
            memid: MemId::static_mem(),
        }
    }
}

/// Byte offsets of [`Page`] fields, for layout checks outside this module:
/// the release interposition assembly hard-codes several of them.
#[cfg(any(test, rimalloc_c_malloc_fast))]
pub(crate) mod offsets {
    use core::mem::offset_of;

    use super::Page;

    pub(crate) const XTHREAD_ID: usize = offset_of!(Page, xthread_id);
    pub(crate) const FREE: usize = offset_of!(Page, free);
    pub(crate) const USED: usize = offset_of!(Page, used);
    pub(crate) const CAPACITY: usize = offset_of!(Page, capacity);
    pub(crate) const RETIRE_EXPIRE: usize = offset_of!(Page, retire_expire);
    pub(crate) const FREE_IS_ZERO: usize = offset_of!(Page, free_is_zero);
    #[cfg(test)]
    pub(crate) const LOCAL_FREE: usize = offset_of!(Page, local_free);
    pub(crate) const XTHREAD_FREE: usize = offset_of!(Page, xthread_free);
    pub(crate) const BLOCK_SIZE: usize = offset_of!(Page, block_size);
    #[cfg(test)]
    pub(crate) const START: usize = offset_of!(Page, start);
    #[cfg(test)]
    pub(crate) const KEYS: usize = offset_of!(Page, keys);
    #[cfg(test)]
    pub(crate) const THEAP: usize = offset_of!(Page, theap);
    #[cfg(test)]
    pub(crate) const MEMID: usize = offset_of!(Page, memid);
}

/// Addresses of a page's `prev` and `next` link fields.
pub(crate) struct PageLinkSlots {
    pub(crate) prev: *mut Option<NonNull<Page>>,
    pub(crate) next: *mut Option<NonNull<Page>>,
}

/// A cell field of the page behind `$page`, without a reference to the page.
macro_rules! cell {
    ($page:expr, $field:ident) => {
        &(*$page.as_ptr()).$field
    };
}

/// Reads a nullable pointer field as a raw pointer, null for `None`.
///
/// `Option<NonNull<T>>` has the same layout as `*mut T`, so this is a plain
/// load: the free-list paths use it to keep a link's bits, provenance
/// included, without the compare-and-select an `Option` round trip costs.
///
/// # Safety
/// `field` must be valid for reads.
#[inline(always)]
unsafe fn read_raw<T>(field: *const Option<NonNull<T>>) -> *mut T {
    unsafe { field.cast::<*mut T>().read() }
}

/// Writes a raw pointer into a nullable pointer field; see [`read_raw`].
///
/// # Safety
/// `field` must be valid for writes.
#[inline(always)]
unsafe fn write_raw<T>(field: *mut Option<NonNull<T>>, value: *mut T) {
    unsafe { field.cast::<*mut T>().write(value) }
}

#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct PageFlags(usize);

impl PageFlags {
    pub(crate) const IN_FULL_QUEUE: Self = Self(PAGE_IN_FULL_QUEUE);
    pub(crate) const HAS_INTERIOR_POINTERS: Self = Self(PAGE_HAS_INTERIOR_POINTERS);

    #[cfg(test)]
    #[inline(always)]
    pub(crate) const fn new(bits: usize) -> Option<Self> {
        if (bits & !PAGE_FLAG_MASK) == 0 {
            Some(Self(bits))
        } else {
            None
        }
    }

    #[inline(always)]
    pub(crate) const fn bits(self) -> usize {
        self.0
    }

    #[inline(always)]
    pub(crate) const fn contains(self, flag: Self) -> bool {
        (self.0 & flag.0) == flag.0
    }

    #[inline(always)]
    pub(crate) const fn from_low_bits(bits: usize) -> Self {
        Self(bits & PAGE_FLAG_MASK)
    }
}

/// Represents a real owning thread id. Non-zero, distinct from allocator owner
/// sentinels, and with all page flag bits clear.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct ThreadId(NonZeroUsize);

impl ThreadId {
    #[inline(always)]
    pub(crate) fn new(id: usize) -> Option<Self> {
        if id <= THREADID_ABANDONED_MAPPED || (id & PAGE_FLAG_MASK) != 0 {
            None
        } else {
            // SAFETY: the branch rejects zero, the mapped-abandoned sentinel,
            // and all page flag bits before constructing the thread id.
            Some(unsafe { Self::new_unchecked(id) })
        }
    }

    /// # Safety
    /// `id` must be non-zero, distinct from `THREADID_ABANDONED_MAPPED`, and
    /// must not conflict with `PAGE_FLAG_MASK`.
    // SAFETY: callers must prove the raw thread id is non-zero, is not the
    // mapped-abandoned sentinel, and has no page flag bits set.
    #[inline(always)]
    pub(crate) const unsafe fn new_unchecked(id: usize) -> Self {
        // SAFETY: the function safety contract includes the non-zero condition
        // required by `NonZeroUsize::new_unchecked`.
        Self(unsafe { NonZeroUsize::new_unchecked(id) })
    }

    #[inline(always)]
    pub(crate) fn get(self) -> usize {
        self.0.get()
    }
}

#[derive(Clone, Copy)]
pub(crate) enum PageOwnerId {
    Thread(ThreadId),
    Abandoned,
    AbandonedMapped,
}

/// Wraps the raw tagged `xthread_id` page field.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct PageThreadId(usize);

impl PageThreadId {
    #[inline(always)]
    pub(crate) fn new(tagged_id: usize) -> Self {
        Self(tagged_id)
    }

    #[inline(always)]
    pub(crate) fn from_parts(owner: PageOwnerId, flags: PageFlags) -> Self {
        let tid_val = match owner {
            PageOwnerId::Thread(tid) => tid.get(),
            PageOwnerId::Abandoned => 0,
            PageOwnerId::AbandonedMapped => THREADID_ABANDONED_MAPPED,
        };
        Self(tid_val | flags.bits())
    }

    #[inline(always)]
    pub(crate) fn raw(self) -> usize {
        self.0
    }

    #[inline(always)]
    pub(crate) fn flags(self) -> PageFlags {
        PageFlags::from_low_bits(self.0)
    }

    #[inline(always)]
    pub(crate) fn owner_bits(self) -> usize {
        self.0 & !PAGE_FLAG_MASK
    }

    #[inline(always)]
    pub(crate) fn is_abandoned(self) -> bool {
        self.owner_bits() == 0
    }

    #[inline(always)]
    pub(crate) fn is_abandoned_mapped(self) -> bool {
        self.owner_bits() == THREADID_ABANDONED_MAPPED
    }

    #[inline(always)]
    pub(crate) fn with_owner(self, owner: PageOwnerId) -> Self {
        Self::from_parts(owner, self.flags())
    }

    #[inline(always)]
    pub(crate) fn classify_free_path(self, current: ThreadId) -> FreePathKind {
        let delta = current.get() ^ self.0;
        if delta == 0 {
            FreePathKind::LocalFast
        } else if delta <= PAGE_FLAG_MASK {
            FreePathKind::LocalSlowFlags
        } else if (delta & PAGE_FLAG_MASK) == 0 {
            FreePathKind::RemotePlain
        } else {
            FreePathKind::RemoteSlowFlags
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum FreePathKind {
    LocalFast,
    LocalSlowFlags,
    RemotePlain,
    RemoteSlowFlags,
}

#[repr(transparent)]
pub(crate) struct AtomicPageThreadId(AtomicUsize);

impl AtomicPageThreadId {
    #[inline(always)]
    pub(crate) const fn new(raw: usize) -> Self {
        Self(AtomicUsize::new(raw))
    }

    /// Load the page's tagged thread-id word (thread id + flag bits) as a typed
    /// `PageThreadId`.
    #[inline(always)]
    pub(crate) fn load(&self) -> PageThreadId {
        PageThreadId::new(self.0.load(Ordering::Relaxed))
    }

    /// Store a raw tagged thread-id word with relaxed ordering (used in tests).
    #[cfg(test)]
    #[inline(always)]
    pub(crate) fn store_raw(&self, raw: usize) {
        self.0.store(raw, Ordering::Relaxed);
    }

    /// Set or clear the given flag bits in the page's `xthread_id` field using a
    /// single relaxed atomic RMW (`fetch_or` / `fetch_and`). Returns the previous
    /// `PageThreadId`.
    #[inline(always)]
    pub(crate) fn set_flags(&self, flags: PageFlags, set: bool) -> PageThreadId {
        let old = if set {
            self.0.fetch_or(flags.bits(), Ordering::Relaxed)
        } else {
            self.0.fetch_and(!flags.bits(), Ordering::Relaxed)
        };
        PageThreadId::new(old)
    }

    /// Update the owner encoding of `xthread_id` while atomically preserving
    /// any concurrently updated flag bits (such as `HAS_INTERIOR_POINTERS`).
    ///
    /// Every load of `xthread_id` is `Relaxed` (`Proofs/ThreadId.lean`), and
    /// plain page fields (including `page->theap`) are published via
    /// `AtomicThreadFree::release_ownership` (`Release`), so `Relaxed` suffices.
    #[inline(always)]
    pub(crate) fn store_owner(&self, owner: PageOwnerId) {
        let mut current = self.0.load(Ordering::Relaxed);
        loop {
            // `with_owner` preserves the existing flag bits from the observed
            // word; retrying on mismatch avoids clobbering concurrent `set_flags`
            // read-modify-writes.
            let new = PageThreadId::new(current).with_owner(owner).raw();
            match self
                .0
                .compare_exchange_weak(current, new, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => break,
                Err(observed) => current = observed,
            }
        }
    }
}

define_ptr_wrapper!(
    PagePtr,
    Page,
    "Non-null, aligned raw page metadata",
    new,
    new_unchecked,
    from_non_null,
    as_non_null
);

impl PagePtr {
    /// # Safety
    /// The page pointer must refer to initialized page metadata.
    #[inline(always)]
    pub(crate) unsafe fn block_size(self) -> BlockSize {
        let raw = self.as_ptr();
        // SAFETY: the caller keeps the initialized page metadata live and
        // readable, so its block-size field may be copied without aliasing it.
        let block_size = unsafe { ptr::read(ptr::addr_of!((*raw).block_size)) };
        alloc_debug_assert!(block_size > 0);
        // SAFETY: asserted above; initialized pages keep block_size non-zero.
        unsafe { BlockSize::new_unchecked(block_size) }
    }

    /// # Safety
    /// The page pointer must refer to initialized page metadata, or to fresh
    /// metadata at a boundary where a zero block-size sentinel is valid.
    #[inline(always)]
    pub(crate) unsafe fn block_size_raw(self) -> usize {
        let raw = self.as_ptr();
        // SAFETY: the caller permits reading the live page's initialized
        // block-size field, including its fresh-page zero sentinel.
        unsafe { ptr::read(ptr::addr_of!((*raw).block_size)) }
    }

    /// # Safety
    /// The page pointer must refer to initialized page metadata.
    #[inline(always)]
    pub(crate) unsafe fn used(self) -> UsedBlockCount {
        UsedBlockCount::new(unsafe { cell!(self, used) }.get())
    }

    /// Lay out a fresh page: its block geometry, committed bytes, memory
    /// identity, and whether its blocks start zeroed.
    ///
    /// # Safety
    /// The caller exclusively owns this unpublished page's metadata. `reserved`
    /// blocks of `block_size` bytes from `start` must lie in the backing `memid`
    /// describes, and `slice_committed` must say how much of it is committed.
    pub(crate) unsafe fn set_up_geometry(
        self,
        reserved: ReservedBlockCount,
        start: *mut u8,
        block_size: usize,
        slice_committed: Option<NonZeroUsize>,
        memid: MemId,
    ) {
        // SAFETY: the caller's exclusive, unpublished page and described backing.
        unsafe {
            self.set_reserved(reserved);
            self.set_start_raw(start);
            self.set_block_size_raw(block_size);
            self.set_slice_committed(slice_committed);
            self.set_memid(memid);
            self.set_free_is_zero(memid.initially_zero());
        }
    }

    kernel_writer! {
        /// # Safety
        /// The page backing allocation must remain live, aligned, and writable for
        /// the `used` field; fresh metadata initialization is allowed. The caller
        /// must have exclusive access to that field, and `used` must not exceed the
        /// current initialized, stable capacity.
        #[inline(always)]
        unsafe fn set_used(self, used: UsedBlockCount) {
            unsafe { cell!(self, used) }.set(used.get());
        }
    }

    /// # Safety
    /// The page pointer must refer to initialized page metadata satisfying
    /// `used <= capacity <= reserved`.
    #[inline(always)]
    pub(crate) unsafe fn capacity(self) -> PageCapacity {
        let capacity = unsafe { cell!(self, capacity) }.get();
        alloc_debug_assert!(unsafe {
            self.used().get() <= capacity && capacity <= self.reserved().get()
        });
        // SAFETY: page metadata maintains `used <= capacity <= reserved`.
        unsafe { PageCapacity::new_unchecked(capacity) }
    }

    kernel_writer! {
        /// # Safety
        /// The page pointer must refer to live page metadata with exclusive local
        /// access to `used`, `capacity`, and `reserved`.
        #[inline(always)]
        unsafe fn add_capacity(self, extend: u16) -> PageCapacity {
            let current = unsafe { self.capacity() };
            let used = unsafe { self.used() };
            let reserved = unsafe { self.reserved() };
            let capacity = current.add(used, extend, reserved).unwrap_or_else(|| {
                alloc_debug_assert!(false);
                // SAFETY: fallback preserves existing wrapping behavior if violated.
                unsafe { PageCapacity::new_unchecked(current.get().wrapping_add(extend)) }
            });
            unsafe { cell!(self, capacity) }.set(capacity.get());
            capacity
        }
    }

    /// Writes the owner word of a page that may still be uninitialized, for
    /// fixtures that lay out a page by hand.
    ///
    /// # Safety
    /// The page pointer must refer to writable page storage.
    #[cfg(test)]
    #[inline(always)]
    pub(crate) unsafe fn init_thread_id(self, value: AtomicPageThreadId) {
        unsafe { ptr::write(ptr::addr_of_mut!((*self.as_ptr()).xthread_id), value) };
    }

    /// Writes the remote free word of a page that may still be uninitialized,
    /// for fixtures that lay out a page by hand.
    ///
    /// # Safety
    /// The page pointer must refer to writable page storage.
    #[cfg(test)]
    #[inline(always)]
    pub(crate) unsafe fn init_thread_free(self, value: AtomicThreadFree) {
        unsafe { ptr::write(ptr::addr_of_mut!((*self.as_ptr()).xthread_free), value) };
    }

    /// Sets the capacity directly, for fixtures that lay out a page by hand.
    ///
    /// # Safety
    /// The page pointer must refer to live writable page metadata, and the
    /// caller must keep `used <= capacity <= reserved`.
    #[cfg(any(test, feature = "bench-diagnostics"))]
    #[inline(always)]
    pub(crate) unsafe fn set_capacity_raw(self, capacity: u16) {
        unsafe { cell!(self, capacity) }.set(capacity);
    }

    /// # Safety
    /// The page pointer must refer to initialized page metadata.
    #[inline(always)]
    pub(crate) unsafe fn reserved(self) -> ReservedBlockCount {
        ReservedBlockCount::new(unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).reserved)) })
    }

    /// # Safety
    /// The page pointer must refer to live writable page metadata with exclusive
    /// access to `reserved`.
    #[inline(always)]
    pub(crate) unsafe fn set_reserved(self, reserved: ReservedBlockCount) {
        unsafe { ptr::write(ptr::addr_of_mut!((*self.as_ptr()).reserved), reserved.get()) };
    }

    /// # Safety
    /// The page pointer must refer to initialized page metadata.
    #[inline(always)]
    pub(crate) unsafe fn free(self) -> AvailableFreeList {
        // SAFETY: the caller owns or otherwise stabilizes the live page's
        // initialized available-list head for this raw-pointer snapshot.
        unsafe { AvailableFreeList::from_raw(read_raw(cell!(self, free).as_ptr())) }
    }

    /// # Safety
    /// The page pointer must refer to initialized page metadata.
    #[inline(always)]
    pub(crate) unsafe fn free_raw(self) -> *mut Block {
        // SAFETY: the caller keeps the page and its available-list head live
        // and stable while the raw head value is copied.
        unsafe { read_raw(cell!(self, free).as_ptr()) }
    }

    kernel_writer! {
        /// # Safety
        /// The page pointer must refer to writable page metadata.
        #[inline(always)]
        unsafe fn set_free(self, free: AvailableFreeList) {
            let head = free.as_raw();
            // SAFETY: the caller exclusively owns publication of the live page's
            // available-list head, and `free` supplies its initialized value.
            unsafe { write_raw(cell!(self, free).as_ptr(), head) };
        }
    }

    kernel_writer! {
        /// Store a decoded free-list link as the available-list head as is.
        ///
        /// The allocation pop uses this instead of [`Self::set_free`]: wrapping the
        /// link in `Option<BlockPtr>` and back makes the compiler choose between
        /// the link and a fresh null on every pop, since a link with address zero
        /// still carries the page's provenance.
        ///
        /// # Safety
        /// The page pointer must refer to writable page metadata, and `head` must
        /// be null (address zero) or a free block of this page.
        #[inline(always)]
        unsafe fn set_free_raw(self, head: *mut Block) {
            // SAFETY: the caller exclusively owns publication of the live page's
            // available-list head and supplies a valid link value.
            unsafe { write_raw(cell!(self, free).as_ptr(), head) };
        }
    }

    /// # Safety
    /// The page pointer must refer to initialized page metadata.
    #[inline(always)]
    pub(crate) unsafe fn local_free(self) -> LocalFreeList {
        // SAFETY: the caller has local ownership of the live page and keeps
        // its initialized local-list head stable for this snapshot.
        unsafe { LocalFreeList::from_raw(read_raw(cell!(self, local_free).as_ptr())) }
    }

    kernel_writer! {
        /// # Safety
        /// The page pointer must refer to writable page metadata.
        #[inline(always)]
        unsafe fn set_local_free(self, local_free: LocalFreeList) {
            let head = local_free.as_raw();
            // SAFETY: the caller has exclusive local ownership of this page field,
            // and `local_free` is the initialized head to publish.
            unsafe { write_raw(cell!(self, local_free).as_ptr(), head) };
        }
    }

    /// The `prev` and `next` link fields, for intrusive lists that reuse the
    /// queue links (the heap's OS-abandoned list).
    ///
    /// # Safety
    /// The page pointer must refer to live page metadata.
    #[inline(always)]
    pub(crate) unsafe fn link_slots(self) -> PageLinkSlots {
        let raw = self.as_ptr();
        unsafe {
            PageLinkSlots {
                prev: UnsafeCell::raw_get(ptr::addr_of!((*raw).prev)),
                next: UnsafeCell::raw_get(ptr::addr_of!((*raw).next)),
            }
        }
    }

    /// # Safety
    /// The page pointer must refer to initialized page metadata whose queue
    /// links may be inspected by the page-queue protocol.
    #[inline(always)]
    pub(crate) unsafe fn queue_next(self) -> Option<PagePtr> {
        let raw = self.as_ptr();
        // SAFETY: the queue protocol keeps this live page linked and its
        // initialized `next` field stable during the read.
        unsafe { *UnsafeCell::raw_get(ptr::addr_of!((*raw).next)) }.map(PagePtr::from_non_null)
    }

    /// # Safety
    /// The page pointer must refer to writable page metadata whose queue links
    /// are owned by the current page-queue mutation. A non-null `next` must be
    /// suitable for that caller-owned queue transition.
    #[inline(always)]
    pub(crate) unsafe fn set_queue_next(self, next: Option<PagePtr>) {
        let raw = self.as_ptr();
        // SAFETY: this live page participates in the caller-owned queue
        // transition; the destination field is exclusive and `next` is not dereferenced.
        unsafe {
            ptr::write(
                UnsafeCell::raw_get(ptr::addr_of!((*raw).next)),
                next.map(PagePtr::as_non_null),
            )
        };
    }

    /// # Safety
    /// The page pointer must refer to initialized page metadata whose queue
    /// links may be inspected by the page-queue protocol.
    #[inline(always)]
    pub(crate) unsafe fn queue_prev(self) -> Option<PagePtr> {
        let raw = self.as_ptr();
        // SAFETY: the queue protocol keeps this live page linked and its
        // initialized `prev` field stable during the read.
        unsafe { *UnsafeCell::raw_get(ptr::addr_of!((*raw).prev)) }.map(PagePtr::from_non_null)
    }

    /// # Safety
    /// The page pointer must refer to writable page metadata whose queue links
    /// are owned by the current page-queue mutation. A non-null `prev` must be
    /// suitable for that caller-owned queue transition.
    #[inline(always)]
    pub(crate) unsafe fn set_queue_prev(self, prev: Option<PagePtr>) {
        let raw = self.as_ptr();
        // SAFETY: this live page participates in the caller-owned queue
        // transition; the destination field is exclusive and `prev` is not dereferenced.
        unsafe {
            ptr::write(
                UnsafeCell::raw_get(ptr::addr_of!((*raw).prev)),
                prev.map(PagePtr::as_non_null),
            )
        };
    }

    /// # Safety
    /// The page pointer and `xthread_id` field must remain live and initialized
    /// for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn thread_id_cell<'a>(self) -> &'a AtomicPageThreadId {
        // SAFETY: projects directly to the owner word without creating `&Page`.
        unsafe { &(*self.as_ptr()).xthread_id }
    }

    /// # Safety
    /// The page pointer and remote-free field must remain live and
    /// initialized for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn thread_free_cell<'a>(self) -> &'a AtomicThreadFree {
        // SAFETY: projects directly to the remote-free word without creating `&Page`.
        unsafe { &(*self.as_ptr()).xthread_free }
    }

    /// # Safety
    /// When encoding or tracking is enabled, the page must remain live and its
    /// initialized `keys` field must be stable and readable for this snapshot.
    #[inline(always)]
    pub(crate) unsafe fn keys(self) -> PageKeys {
        unsafe { PageKeysSlot::read(ptr::addr_of!((*self.as_ptr()).keys)) }
    }

    /// # Safety
    /// When encoding or tracking is enabled, the page backing allocation must
    /// remain live, aligned, and writable for the `keys` field; fresh metadata
    /// initialization is allowed. The caller must exclusively initialize or
    /// replace that field before any encoded-list operation can observe it.
    #[inline(always)]
    pub(crate) unsafe fn set_keys(self, keys: PageKeys) {
        unsafe { PageKeysSlot::write(ptr::addr_of_mut!((*self.as_ptr()).keys), keys) }
    }

    /// Returns `None` when the page is fully committed up front, or `Some(bytes)`
    /// when lazy incremental commit has committed `bytes` so far.
    ///
    /// # Safety
    /// The page pointer must refer to valid page metadata.
    #[inline(always)]
    pub(crate) unsafe fn slice_committed(self) -> Option<NonZeroUsize> {
        NonZeroUsize::new(unsafe { cell!(self, slice_committed) }.get())
    }

    /// # Safety
    /// The page pointer must refer to writable page metadata.
    #[inline(always)]
    pub(crate) unsafe fn set_slice_committed(self, committed: Option<NonZeroUsize>) {
        unsafe { cell!(self, slice_committed) }.set(committed.map_or(0, NonZeroUsize::get));
    }

    /// Returns `None` when the page is not pending retirement, or `Some(countdown)`
    /// for an active retirement countdown.
    ///
    /// # Safety
    /// The page pointer must refer to valid page metadata.
    #[inline(always)]
    pub(crate) unsafe fn retire_expire(self) -> Option<NonZeroU8> {
        NonZeroU8::new(unsafe { cell!(self, retire_expire) }.get())
    }

    /// # Safety
    /// The page pointer must refer to writable page metadata.
    #[inline(always)]
    pub(crate) unsafe fn set_retire_expire(self, expire: Option<NonZeroU8>) {
        unsafe { cell!(self, retire_expire) }.set(expire.map_or(0, NonZeroU8::get));
        model_event!(@lpage LRetire, self);
    }

    /// # Safety
    /// The page pointer must refer to writable page metadata.
    #[inline(always)]
    pub(crate) unsafe fn reset_retire_expire(self) {
        unsafe { self.set_retire_expire(None) };
    }

    /// Decrements a live retirement countdown, returning `None` once it reaches
    /// zero or `Some(remaining)` while still pending.
    ///
    /// # Safety
    /// The page pointer must refer to writable page metadata with a nonzero
    /// retirement countdown.
    #[inline(always)]
    pub(crate) unsafe fn decrement_retire_expire(self) -> Option<NonZeroU8> {
        unsafe {
            let current = cell!(self, retire_expire).get();
            alloc_debug_assert!(current > 0);
            let next = NonZeroU8::new(current - 1);
            self.set_retire_expire(next);
            next
        }
    }

    /// Returns the explicit owning heap stored on this page, or `None` when the
    /// page uses the implicit process main heap.
    ///
    /// # Safety
    /// The page pointer must refer to live page metadata owned by this allocator.
    #[inline(always)]
    pub(crate) unsafe fn explicit_heap(self) -> Option<HeapPtr> {
        unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).heap)) }.map(HeapPtr::from_non_null)
    }

    /// Returns the owning heap of this page (falling back to the process main
    /// heap when the page stores none).
    ///
    /// # Safety
    /// The page pointer must refer to live page metadata owned by this allocator.
    #[inline]
    pub(crate) unsafe fn heap(self) -> HeapPtr {
        unsafe { self.explicit_heap() }.unwrap_or_else(|| heap_main().ptr())
    }

    /// # Safety
    /// The page pointer must refer to initialized page metadata with a non-null
    /// block-area start.
    #[inline(always)]
    pub(crate) unsafe fn start(self) -> PageStart {
        let raw = self.as_ptr();
        // SAFETY: the caller keeps the initialized page metadata live and its
        // non-null block-area start stable for this read and wrapper creation.
        unsafe { PageStart::new_unchecked(read_raw(ptr::addr_of!((*raw).start))) }
    }

    /// # Safety
    /// The page pointer must refer to live initialized page metadata whose
    /// block-area range is valid for address comparisons.
    #[inline(always)]
    pub(crate) unsafe fn area(self) -> Option<PageArea> {
        // SAFETY: the caller proves the page metadata and its non-null block
        // start are initialized for this read-only range projection.
        unsafe { PageArea::from_page(self) }
    }

    /// # Safety
    /// The page pointer must refer to live initialized page metadata.
    #[inline(always)]
    pub(crate) unsafe fn thread_id(self) -> PageThreadId {
        unsafe { self.thread_id_cell().load() }
    }

    /// # Safety
    /// The page pointer must refer to live initialized page metadata.
    #[inline(always)]
    pub(crate) unsafe fn flags(self) -> PageFlags {
        unsafe { self.thread_id() }.flags()
    }

    /// # Safety
    /// The page pointer must refer to live initialized page metadata.
    #[inline(always)]
    pub(crate) unsafe fn has_interior_pointers(self) -> bool {
        unsafe { self.flags() }.contains(PageFlags::HAS_INTERIOR_POINTERS)
    }

    /// # Safety
    /// The page pointer must refer to live mutable page metadata.
    #[inline(always)]
    pub(crate) unsafe fn set_has_interior_pointers(self, has_aligned: bool) {
        unsafe {
            self.thread_id_cell()
                .set_flags(PageFlags::HAS_INTERIOR_POINTERS, has_aligned);
        }
        if !has_aligned {
            model_event!(Uninterior, self.as_ptr().addr());
        }
    }

    /// # Safety
    /// The page pointer must refer to live initialized page metadata.
    #[inline(always)]
    pub(crate) unsafe fn is_in_full(self) -> bool {
        unsafe { self.flags() }.contains(PageFlags::IN_FULL_QUEUE)
    }

    /// # Safety
    /// The page pointer must refer to live mutable page metadata.
    #[inline(always)]
    pub(crate) unsafe fn set_in_full(self, in_full: bool) {
        unsafe {
            self.thread_id_cell()
                .set_flags(PageFlags::IN_FULL_QUEUE, in_full);
        }
    }

    /// # Safety
    /// The page pointer must refer to live initialized page metadata.
    #[inline(always)]
    pub(crate) unsafe fn is_abandoned(self) -> bool {
        let tid = unsafe { self.thread_id() };
        tid.is_abandoned() || tid.is_abandoned_mapped()
    }

    /// # Safety
    /// The page pointer must refer to live initialized page metadata.
    #[inline(always)]
    pub(crate) unsafe fn is_abandoned_mapped(self) -> bool {
        unsafe { self.thread_id() }.is_abandoned_mapped()
    }

    /// # Safety
    /// The page pointer must refer to live abandoned-mapped page metadata.
    #[inline(always)]
    pub(crate) unsafe fn clear_abandoned_mapped(self) {
        alloc_debug_assert!(unsafe { self.is_abandoned_mapped() });
        unsafe { self.thread_id_cell().store_owner(PageOwnerId::Abandoned) };
    }

    /// # Safety
    /// The page pointer must refer to live initialized page metadata.
    #[inline(always)]
    pub(crate) unsafe fn thread_free_head(self) -> Option<BlockPtr> {
        // `Acquire` pairs with `AtomicThreadFree::try_push` (`AcqRel`) so callers
        // that traverse the remote free chain (e.g., `scan_lists_for_double_free`)
        // synchronize with the remote producer's encoded link write.
        unsafe { self.thread_free_cell().load_acquire().head() }
    }

    /// # Safety
    /// The page pointer must refer to live initialized page metadata.
    #[inline(always)]
    pub(crate) unsafe fn is_owned(self) -> bool {
        unsafe { self.thread_free_cell().load_relaxed().is_owned() }
    }

    /// # Safety
    /// The page pointer must refer to live initialized page metadata.
    #[inline(always)]
    pub(crate) unsafe fn usable_block_size(self) -> UsableSize {
        unsafe { self.block_size() }.usable()
    }

    /// # Safety
    /// The page pointer must refer to live initialized page metadata.
    #[inline(always)]
    pub(crate) unsafe fn is_singleton(self) -> bool {
        unsafe { self.reserved() }.get() == 1
    }

    /// # Safety
    /// The page pointer must refer to live initialized page metadata.
    #[inline(always)]
    pub(crate) unsafe fn all_free(self) -> bool {
        unsafe { self.used() }.get() == 0
    }

    /// # Safety
    /// The page pointer must refer to live initialized page metadata.
    #[inline(always)]
    pub(crate) unsafe fn has_immediate_free(self) -> bool {
        !unsafe { self.free() }.is_empty()
    }

    /// # Safety
    /// The page pointer must refer to live initialized page metadata.
    #[inline(always)]
    pub(crate) unsafe fn is_expandable(self) -> bool {
        let capacity = unsafe { self.capacity() };
        let reserved = unsafe { self.reserved() };
        alloc_debug_assert!(capacity.get() <= reserved.get());
        capacity.get() < reserved.get()
    }

    /// # Safety
    /// The page pointer must refer to live initialized page metadata whose
    /// `reserved`, `used`, and `free` fields are stable under caller ownership.
    #[inline(always)]
    pub(crate) unsafe fn is_full(self) -> bool {
        let full = unsafe { self.reserved().get() == self.used().get() };
        alloc_debug_assert!(!full || unsafe { self.free().is_empty() });
        full
    }

    /// # Safety
    /// The page pointer must refer to live initialized page metadata with
    /// stable `reserved` and `used` fields.
    #[inline(always)]
    pub(crate) unsafe fn is_mostly_used(self) -> bool {
        let reserved = unsafe { self.reserved() }.get();
        let used = unsafe { self.used() }.get();
        let frac = reserved / 8u16;
        reserved - used <= frac
    }

    /// # Safety
    /// The page pointer must refer to live initialized page metadata.
    #[inline]
    pub(crate) unsafe fn is_huge(self) -> bool {
        unsafe {
            if !self.is_singleton() {
                return false;
            }
            if self.block_size().get() > LARGE_MAX_OBJ_SIZE {
                return true;
            }
            match self.memid() {
                MemId::Os { base, .. } => {
                    base.is_some_and(|base| base.as_ptr() < self.as_ptr().cast::<u8>())
                }
                _ => false,
            }
        }
    }

    /// # Safety
    /// The page pointer must refer to live initialized page metadata.
    #[inline(always)]
    pub(crate) unsafe fn free_is_zero(self) -> bool {
        unsafe { cell!(self, free_is_zero) }.get()
    }

    kernel_writer! {
        /// # Safety
        /// The page pointer must refer to live exclusively writable page metadata.
        #[inline(always)]
        unsafe fn set_free_is_zero(self, value: bool) {
            unsafe { cell!(self, free_is_zero) }.set(value);
        }
    }

    /// # Safety
    /// The page pointer must refer to live initialized page metadata.
    #[inline(always)]
    pub(crate) unsafe fn memid(self) -> MemId {
        unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).memid)) }
    }

    /// # Safety
    /// The page pointer must refer to live writable page metadata.
    #[inline(always)]
    pub(crate) unsafe fn set_memid(self, memid: MemId) {
        unsafe { ptr::write(ptr::addr_of_mut!((*self.as_ptr()).memid), memid) };
    }

    /// The block-area start as stored, null for a page that has none yet.
    /// Free-list decoding derives each link's provenance from it.
    ///
    /// # Safety
    /// The page pointer must refer to live page metadata.
    #[inline(always)]
    pub(crate) unsafe fn start_raw(self) -> *mut u8 {
        unsafe { read_raw(ptr::addr_of!((*self.as_ptr()).start)) }
    }

    /// # Safety
    /// The page pointer must refer to live writable page metadata.
    #[inline(always)]
    pub(crate) unsafe fn set_start_raw(self, start: *mut u8) {
        unsafe { write_raw(ptr::addr_of_mut!((*self.as_ptr()).start), start) };
    }

    /// # Safety
    /// The page pointer must refer to live writable page metadata.
    #[inline(always)]
    pub(crate) unsafe fn set_block_size_raw(self, block_size: usize) {
        unsafe { ptr::write(ptr::addr_of_mut!((*self.as_ptr()).block_size), block_size) };
    }

    /// # Safety
    /// The page pointer must refer to live writable page metadata.
    #[inline(always)]
    pub(crate) unsafe fn set_heap(self, heap: Option<HeapPtr>) {
        unsafe {
            ptr::write(
                ptr::addr_of_mut!((*self.as_ptr()).heap),
                heap.map(HeapPtr::as_non_null),
            )
        };
    }

    /// # Safety
    /// The page pointer must refer to live initialized page metadata.
    #[inline(always)]
    pub(crate) unsafe fn theap_raw(self) -> *mut ThreadHeap {
        unsafe { read_raw(cell!(self, theap).as_ptr()) }
    }

    /// # Safety
    /// The page pointer must refer to live writable page metadata.
    #[inline(always)]
    pub(crate) unsafe fn set_theap_raw(self, theap: *mut ThreadHeap) {
        unsafe { write_raw(cell!(self, theap).as_ptr(), theap) };
    }

    /// # Safety
    /// The page pointer must refer to live non-abandoned page metadata.
    #[inline(always)]
    pub(crate) unsafe fn theap(self) -> ThreadHeapPtr {
        alloc_debug_assert!(!unsafe { self.is_abandoned() });
        let theap = unsafe { self.theap_raw() };
        alloc_debug_assert!(!theap.is_null());
        unsafe { ThreadHeapPtr::new_unchecked(theap) }
    }

    /// # Safety
    /// The page pointer must refer to live writable page metadata, and `theap`
    /// (if `Some`) must point to an initialized thread heap with a valid TLD.
    #[inline]
    pub(crate) unsafe fn set_theap(self, theap: Option<ThreadHeapPtr>) {
        unsafe {
            self.set_theap_raw(theap.map_or(ptr::null_mut(), ThreadHeapPtr::as_ptr));
            let owner = match theap {
                Some(theap) => {
                    let tid = theap.as_ref().tld_local().as_ref().thread_id();
                    let thread_id = ThreadId::new(tid).unwrap_or_else(|| {
                        alloc_debug_assert!(false);
                        // SAFETY: local thread-heap ownership requires TLD initialization
                        // with a real platform thread id, never a page-owner sentinel.
                        ThreadId::new_unchecked(tid)
                    });
                    PageOwnerId::Thread(thread_id)
                }
                None => PageOwnerId::Abandoned,
            };
            self.thread_id_cell().store_owner(owner);
        }
    }

    /// # Safety
    /// The page pointer must refer to live initialized page metadata.
    #[inline(always)]
    pub(crate) unsafe fn slice_start(self) -> *mut u8 {
        unsafe {
            if self.memid().is_arena() {
                ptr_align_down(self.start().as_ptr(), PAGE_ALIGN)
            } else {
                self.as_ptr().cast::<u8>()
            }
        }
    }

    /// # Safety
    /// The page pointer must refer to live initialized page metadata.
    #[inline(always)]
    pub(crate) unsafe fn slice_offset_of(self, offset_relative_to_page_start: usize) -> usize {
        unsafe {
            (self.start().as_ptr().addr() - self.slice_start().addr())
                + offset_relative_to_page_start
        }
    }
}

define_ptr_wrapper!(PageStart, u8, "Start of page block area", new_unchecked);

impl PageStart {
    /// The block at `addr` in this page, carrying the page start's provenance
    /// rather than that of whichever pointer `addr` came from.
    ///
    /// # Safety
    /// `addr` must be nonzero.
    #[inline(always)]
    pub(crate) unsafe fn block_at(self, addr: usize) -> BlockPtr {
        // SAFETY: the caller supplies a nonzero address.
        unsafe { BlockPtr::new_unchecked(self.as_ptr().with_addr(addr).cast::<Block>()) }
    }
}

/// Geometry for a non-null start and a non-overflowing half-open exposed-address interval.
///
/// This value supports address arithmetic only. It does not prove backing
/// allocation coverage, provenance, ownership, or liveness, and it creates no
/// slice or reference.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct PageArea {
    start: PageStart,
    byte_len: usize,
}

impl PageArea {
    #[inline(always)]
    fn from_start_and_len(start: PageStart, byte_len: usize) -> Option<Self> {
        start.as_ptr().addr().checked_add(byte_len)?;
        Some(Self { start, byte_len })
    }

    /// # Safety
    /// `page` must refer to live initialized page metadata whose non-null
    /// block-area start and reserved block count describe its current range.
    #[inline(always)]
    unsafe fn from_page(page: PagePtr) -> Option<Self> {
        // SAFETY: the caller proves the page metadata and block-area start are
        // initialized; typed accessors preserve their scalar invariants.
        let start = unsafe { page.start() };
        // SAFETY: the caller proves initialized page sizing metadata.
        let byte_len = unsafe {
            page.block_size()
                .get()
                .checked_mul(page.reserved().as_usize())?
        };
        Self::from_start_and_len(start, byte_len)
    }

    #[inline(always)]
    pub(crate) fn start(self) -> PageStart {
        self.start
    }

    #[inline(always)]
    pub(crate) fn byte_len(self) -> usize {
        self.byte_len
    }

    #[inline(always)]
    pub(crate) fn start_address(self) -> usize {
        self.start.as_ptr().addr()
    }

    #[inline(always)]
    pub(crate) fn end_address(self) -> usize {
        // Construction proves this addition cannot overflow.
        self.start_address() + self.byte_len
    }

    #[inline(always)]
    pub(crate) fn contains<T>(self, ptr: *const T) -> bool {
        let address = ptr.addr();
        self.start_address() <= address && address < self.end_address()
    }
}

/// Non-owning snapshot of a page's fixed-size block geometry.
///
/// This value validates the reserved block interval and can derive raw block
/// pointers within it. It does not extend the backing allocation lifetime or
/// prove ownership, initialization of block contents, or permission to access
/// a returned pointer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct PageBlockLayout {
    area: PageArea,
    block_size: BlockSize,
    reserved: ReservedBlockCount,
}

/// Validated non-empty block-index interval within a [`PageBlockLayout`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct PageBlockRange {
    first: BlockPtr,
    block_size: BlockSize,
    block_count: usize,
}

impl PageBlockLayout {
    #[inline(always)]
    fn from_parts(
        start: PageStart,
        block_size: BlockSize,
        reserved: ReservedBlockCount,
    ) -> Option<Self> {
        let alignment = core::mem::align_of::<Block>();
        if !ptr_is_aligned(start.as_ptr(), alignment) || !block_size.get().is_multiple_of(alignment)
        {
            return None;
        }
        let byte_len = block_size.get().checked_mul(reserved.as_usize())?;
        let area = PageArea::from_start_and_len(start, byte_len)?;
        Some(Self {
            area,
            block_size,
            reserved,
        })
    }

    /// # Safety
    /// `page` must refer to live initialized page metadata whose non-null block
    /// start, block size, and reserved count describe the current backing
    /// allocation. Concurrent mutation or teardown must be excluded while the
    /// snapshot and pointers derived from it are used.
    #[inline(always)]
    pub(crate) unsafe fn from_current_page(page: PagePtr) -> Option<Self> {
        // SAFETY: the caller proves all three page geometry fields are
        // initialized and stable for this snapshot.
        let (start, block_size, reserved) =
            unsafe { (page.start(), page.block_size(), page.reserved()) };
        Self::from_parts(start, block_size, reserved)
    }

    /// # Safety
    /// `page` must refer to live initialized page metadata whose non-null block
    /// start, block size, and reserved count describe the current backing
    /// allocation. Concurrent mutation or teardown must be excluded while the
    /// snapshot and pointers derived from it are used.
    #[inline(always)]
    pub(crate) unsafe fn from_page(page: PagePtr, expected: BlockSize) -> Option<Self> {
        // SAFETY: the caller provides the live, stable page geometry required
        // by the delegated snapshot constructor.
        let layout = unsafe { Self::from_current_page(page) }?;
        if layout.block_size != expected {
            return None;
        }
        Some(layout)
    }

    #[cfg(test)]
    #[inline(always)]
    pub(crate) fn area(self) -> PageArea {
        self.area
    }

    #[inline(always)]
    fn block_at_validated(self, index: usize) -> BlockPtr {
        let byte_offset = index * self.block_size.get();
        let address = self.area.start_address() + byte_offset;
        // SAFETY: construction validated the full non-overflowing reserved
        // interval, and `index` is inside it, so `address` is non-zero.
        unsafe { self.area.start().block_at(address) }
    }

    #[inline(always)]
    pub(crate) fn nonempty_range(
        self,
        first_index: usize,
        block_count: usize,
    ) -> Option<PageBlockRange> {
        if block_count == 0 {
            return None;
        }
        let end = first_index.checked_add(block_count)?;
        if end > self.reserved.as_usize() {
            return None;
        }
        Some(PageBlockRange {
            first: self.block_at_validated(first_index),
            block_size: self.block_size,
            block_count,
        })
    }
}

impl PageBlockRange {
    /// Tests exposed-address geometry only; this does not prove provenance,
    /// liveness, initialization, or permission to access `block`.
    #[inline(always)]
    pub(crate) fn contains(self, block: BlockPtr) -> bool {
        self.index_of(block.as_ptr()).is_some()
    }

    /// Returns the block's range-relative index when it is an exact block
    /// start inside this exposed-address geometry. This does not prove
    /// provenance, liveness, initialization, or access permission.
    #[inline(always)]
    pub(crate) fn index_of(self, block: *const Block) -> Option<usize> {
        let byte_offset = block.addr().checked_sub(self.first.as_ptr().addr())?;
        if !byte_offset.is_multiple_of(self.block_size.get()) {
            return None;
        }
        let index = byte_offset / self.block_size.get();
        (index < self.block_count).then_some(index)
    }

    #[inline(always)]
    pub(crate) fn block_size(self) -> BlockSize {
        self.block_size
    }

    #[inline(always)]
    pub(crate) fn block_count(self) -> usize {
        self.block_count
    }

    #[inline(always)]
    pub(crate) fn first(self) -> BlockPtr {
        self.first
    }

    #[inline(always)]
    pub(crate) fn last(self) -> BlockPtr {
        // SAFETY: every constructed range is non-empty.
        unsafe { self.block_at_offset_unchecked(self.block_count - 1) }
    }

    /// Iterate every [`BlockPtr`] in this range in ascending address order.
    #[inline(always)]
    pub(crate) fn iter_blocks(self) -> PageBlockRangeIter {
        PageBlockRangeIter {
            range: self,
            index: 0,
        }
    }

    /// # Safety
    /// `offset` must be strictly less than this range's block count.
    #[inline(always)]
    unsafe fn block_at_offset_unchecked(self, offset: usize) -> BlockPtr {
        let byte_offset = offset * self.block_size.get();
        let address = self.first.as_ptr().addr() + byte_offset;
        let block = self.first.as_ptr().with_addr(address);
        // SAFETY: the caller bounds the offset; range construction proved the
        // full interval, alignment, and non-overflowing address arithmetic.
        unsafe { BlockPtr::new_unchecked(block) }
    }
}

/// Ascending iterator over every block start in a [`PageBlockRange`].
pub(crate) struct PageBlockRangeIter {
    range: PageBlockRange,
    index: usize,
}

impl Iterator for PageBlockRangeIter {
    type Item = BlockPtr;

    #[inline(always)]
    fn next(&mut self) -> Option<Self::Item> {
        if self.index >= self.range.block_count {
            return None;
        }
        // SAFETY: `self.index < self.range.block_count`.
        let block = unsafe { self.range.block_at_offset_unchecked(self.index) };
        self.index += 1;
        Some(block)
    }

    #[inline(always)]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let rem = self.range.block_count - self.index;
        (rem, Some(rem))
    }
}

impl ExactSizeIterator for PageBlockRangeIter {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::allocator::ptr::ptr_is_aligned;
    use core::mem::{MaybeUninit, align_of, size_of};

    #[test]
    fn page_thread_id_splits_owner_and_flags() {
        let owner = ThreadId::new(0x1000).expect("valid thread id");
        let tagged = PageThreadId::from_parts(PageOwnerId::Thread(owner), PageFlags::IN_FULL_QUEUE);

        assert!(tagged.flags().contains(PageFlags::IN_FULL_QUEUE));
        assert!(!tagged.is_abandoned());
        assert!(!tagged.is_abandoned_mapped());
    }

    #[test]
    fn page_thread_id_from_parts_round_trips_owner_and_flags() {
        let owner = ThreadId::new(0x3000).expect("valid thread id");
        let flags = PageFlags::new(PAGE_FLAG_MASK).expect("valid flags");
        let tagged = PageThreadId::from_parts(PageOwnerId::Thread(owner), flags);

        assert_eq!(tagged.raw(), owner.get() | PAGE_FLAG_MASK);
        assert_eq!(tagged.flags().bits(), flags.bits());

        let abandoned = PageThreadId::from_parts(PageOwnerId::Abandoned, flags);
        assert!(abandoned.is_abandoned());
        assert_eq!(abandoned.flags().bits(), flags.bits());

        let mapped = PageThreadId::from_parts(PageOwnerId::AbandonedMapped, flags);
        assert!(mapped.is_abandoned_mapped());
        assert_eq!(mapped.flags().bits(), flags.bits());
    }

    #[test]
    fn page_thread_id_preserves_flags_when_owner_changes() {
        let tagged = PageThreadId::new(PageFlags::HAS_INTERIOR_POINTERS.bits())
            .with_owner(PageOwnerId::AbandonedMapped);

        assert!(tagged.is_abandoned_mapped());
        assert!(tagged.flags().contains(PageFlags::HAS_INTERIOR_POINTERS));

        let abandoned = tagged.with_owner(PageOwnerId::Abandoned);
        assert!(abandoned.is_abandoned());
        assert!(abandoned.flags().contains(PageFlags::HAS_INTERIOR_POINTERS));
    }

    #[test]
    fn xthread_delta_classifies_fast_and_slow_paths() {
        let tid = ThreadId::new(0x2000).expect("valid thread id");
        let local = PageThreadId::new(tid.get());
        assert_eq!(local.classify_free_path(tid), FreePathKind::LocalFast);

        let flagged = PageThreadId::new(tid.get() | PageFlags::IN_FULL_QUEUE.bits());
        assert_eq!(
            flagged.classify_free_path(tid),
            FreePathKind::LocalSlowFlags
        );

        let remote = PageThreadId::new(0x4000);
        assert_eq!(remote.classify_free_path(tid), FreePathKind::RemotePlain);

        let remote_flagged = PageThreadId::new(0x4000 | PageFlags::IN_FULL_QUEUE.bits());
        assert_eq!(
            remote_flagged.classify_free_path(tid),
            FreePathKind::RemoteSlowFlags
        );
    }

    #[test]
    fn free_path_classifier_matches_raw_xor_branch_rules() {
        let current = ThreadId::new(0x2000).expect("valid thread id");
        let cases = [
            PageThreadId::new(current.get()),
            PageThreadId::new(current.get() | PageFlags::IN_FULL_QUEUE.bits()),
            PageThreadId::new(0x4000),
            PageThreadId::new(0x4000 | PageFlags::HAS_INTERIOR_POINTERS.bits()),
        ];

        for tagged in cases {
            let raw_delta = current.get() ^ tagged.raw();
            let expected = if raw_delta == 0 {
                FreePathKind::LocalFast
            } else if raw_delta <= PAGE_FLAG_MASK {
                FreePathKind::LocalSlowFlags
            } else if (raw_delta & PAGE_FLAG_MASK) == 0 {
                FreePathKind::RemotePlain
            } else {
                FreePathKind::RemoteSlowFlags
            };

            assert_eq!(tagged.classify_free_path(current), expected);
        }
    }

    #[test]
    fn thread_id_new_rejects_zero_and_flag_bits() {
        assert!(ThreadId::new(0).is_none());
        assert!(ThreadId::new(PAGE_FLAG_MASK).is_none());
        assert!(ThreadId::new(THREADID_ABANDONED_MAPPED).is_none());
        assert_eq!(ThreadId::new(0x1000).map(ThreadId::get), Some(0x1000));
    }

    #[test]
    fn page_flags_new_rejects_bits_outside_flag_mask() {
        assert_eq!(PageFlags::new(0).map(PageFlags::bits), Some(0));
        assert_eq!(
            PageFlags::new(PAGE_FLAG_MASK).map(PageFlags::bits),
            Some(PAGE_FLAG_MASK)
        );
        assert!(PageFlags::new(PAGE_FLAG_MASK + 1).is_none());
    }

    #[test]
    fn atomic_page_thread_id_updates_owner_and_flags() {
        let initial =
            PageThreadId::from_parts(PageOwnerId::Abandoned, PageFlags::HAS_INTERIOR_POINTERS);
        let field = AtomicPageThreadId::new(initial.raw());

        assert!(
            field
                .load()
                .flags()
                .contains(PageFlags::HAS_INTERIOR_POINTERS)
        );

        let old = field.set_flags(PageFlags::IN_FULL_QUEUE, true);
        assert!(!old.flags().contains(PageFlags::IN_FULL_QUEUE));
        assert!(field.load().flags().contains(PageFlags::IN_FULL_QUEUE));

        field.store_owner(PageOwnerId::AbandonedMapped);
        let stored = field.load();
        assert!(stored.is_abandoned_mapped());
        assert!(stored.flags().contains(PageFlags::HAS_INTERIOR_POINTERS));
        assert!(stored.flags().contains(PageFlags::IN_FULL_QUEUE));

        field.store_owner(PageOwnerId::Abandoned);
        let updated = field.load();
        assert!(updated.is_abandoned());
        assert!(updated.flags().contains(PageFlags::HAS_INTERIOR_POINTERS));
        assert!(updated.flags().contains(PageFlags::IN_FULL_QUEUE));
    }

    #[test]
    fn provenance_address_helpers_match_raw_pointer_math() {
        let bytes = [0u8; 16];
        let base = bytes.as_ptr();
        assert!(ptr_is_aligned(base, 1));
        assert!(ptr_is_aligned(base, 0));
    }

    #[test]
    fn page_area_uses_checked_half_open_address_bounds() {
        let mut bytes = [0u8; 8];
        // SAFETY: the non-null start points into live stack storage; PageArea only
        // performs exposed-address calculations and creates no references.
        let start = unsafe { PageStart::new_unchecked(bytes.as_mut_ptr()) };
        let start_address = start.as_ptr().addr();

        let zero =
            PageArea::from_start_and_len(start, 0).expect("zero-length range is representable");
        assert_eq!(zero.start_address(), start_address);
        assert_eq!(zero.end_address(), start_address);
        assert!(!zero.contains(start.as_ptr()));
        assert!(!zero.contains(core::ptr::null::<u8>()));

        let minimum =
            PageArea::from_start_and_len(start, 1).expect("one-byte range is representable");
        assert!(minimum.contains(start.as_ptr()));
        // SAFETY: one-past is valid for address comparison and is not dereferenced.
        let one_past_minimum = unsafe { start.as_ptr().add(1) };
        assert!(!minimum.contains(one_past_minimum));

        let area = PageArea::from_start_and_len(start, bytes.len()).expect("stack range is valid");
        // SAFETY: both pointers stay within or one-past the stack byte buffer and
        // are used only for address-domain checks.
        unsafe {
            assert!(area.contains(start.as_ptr().add(bytes.len() - 1)));
            assert!(!area.contains(start.as_ptr().add(bytes.len())));
        }

        let mut aligned_words = [0usize; 2];
        // SAFETY: adding one byte stays within the live stack buffer. PageArea is
        // geometry-only, so an intentionally misaligned start and interior address
        // remain valid inputs for half-open address checks.
        unsafe {
            let misaligned =
                PageStart::new_unchecked(aligned_words.as_mut_ptr().cast::<u8>().add(1));
            assert!(
                !misaligned
                    .as_ptr()
                    .addr()
                    .is_multiple_of(size_of::<usize>())
            );
            let misaligned_area = PageArea::from_start_and_len(misaligned, size_of::<usize>())
                .expect("misaligned exposed-address interval does not overflow");
            assert!(misaligned_area.contains(misaligned.as_ptr().add(3)));
        }

        // PageArea is geometry-only, so this intentionally synthetic maximum
        // interval tests integer bounds without claiming backing allocation bytes.
        let max_len = usize::MAX - start_address;
        let maximum = PageArea::from_start_and_len(start, max_len)
            .expect("largest non-overflowing exposed-address range is valid");
        assert_eq!(maximum.end_address(), usize::MAX);
        assert!(PageArea::from_start_and_len(start, max_len + 1).is_none());
    }

    #[test]
    fn page_area_from_page_checks_size_multiplication() {
        let mut bytes = [0u8; 8];
        let mut raw_page = MaybeUninit::<Page>::zeroed();
        // SAFETY: the stack page fixture is initialized for exactly the metadata
        // fields read by PageArea and remains live through all range checks.
        unsafe {
            let raw = raw_page.as_mut_ptr();
            ptr::addr_of_mut!((*raw).start).write(NonNull::new(bytes.as_mut_ptr()));
            ptr::addr_of_mut!((*raw).block_size).write(4);
            ptr::addr_of_mut!((*raw).reserved).write(2);
            let page = PagePtr::new_unchecked(raw);
            let area = page.area().expect("4 * 2 byte page area is valid");
            assert_eq!(area.start().as_ptr(), bytes.as_mut_ptr());
            assert_eq!(area.byte_len(), bytes.len());

            ptr::addr_of_mut!((*raw).reserved).write(0);
            assert_eq!(
                page.area().expect("zero reserved area is valid").byte_len(),
                0
            );

            ptr::addr_of_mut!((*raw).block_size).write(usize::MAX);
            ptr::addr_of_mut!((*raw).reserved).write(2);
            assert!(page.area().is_none());
        }
    }

    #[test]
    fn page_block_layout_bounds_block_indexes_and_addresses() {
        assert_eq!(size_of::<PageBlockRange>(), 3 * size_of::<usize>());
        let mut blocks = [MaybeUninit::<Block>::uninit(); 4];
        // SAFETY: the aligned stack allocation remains live while the layout only
        // derives raw pointers within its complete four-block range.
        let start = unsafe { PageStart::new_unchecked(blocks.as_mut_ptr().cast::<u8>()) };
        // SAFETY: `Block` has a non-zero size.
        let block_size = unsafe { BlockSize::new_unchecked(size_of::<Block>()) };
        let layout = PageBlockLayout::from_parts(start, block_size, ReservedBlockCount::new(4))
            .expect("aligned four-block layout is valid");
        let range = layout
            .nonempty_range(0, 4)
            .expect("complete four-block range is valid");

        assert_eq!(layout.area().byte_len(), core::mem::size_of_val(&blocks));
        assert_eq!(range.first().as_ptr(), blocks.as_mut_ptr().cast::<Block>());
        assert_eq!(
            range.last().as_ptr(),
            blocks.as_mut_ptr().wrapping_add(3).cast::<Block>()
        );
        assert!(layout.nonempty_range(4, 1).is_none());
        assert!(layout.nonempty_range(usize::MAX, 1).is_none());
        assert!(layout.nonempty_range(0, 0).is_none());

        let single = layout
            .nonempty_range(0, 1)
            .expect("minimum non-empty block range is valid");
        assert_eq!(single.first(), single.last());

        let empty = PageBlockLayout::from_parts(start, block_size, ReservedBlockCount::new(0))
            .expect("zero-reserved layout has an empty valid interval");
        assert_eq!(empty.area().byte_len(), 0);
        assert!(empty.nonempty_range(0, 1).is_none());
    }

    #[test]
    fn page_block_range_contains_only_block_starts_inside_the_range() {
        let mut blocks = [MaybeUninit::<Block>::uninit(); 12];
        // SAFETY: the aligned stack allocation remains live while the layout and
        // test pointers describe addresses within its complete backing storage.
        let start = unsafe { PageStart::new_unchecked(blocks.as_mut_ptr().cast::<u8>()) };
        // SAFETY: three blocks form a non-power-of-two stride aligned for
        // `Block`.
        let block_size = unsafe { BlockSize::new_unchecked(3 * size_of::<Block>()) };
        let layout = PageBlockLayout::from_parts(start, block_size, ReservedBlockCount::new(4))
            .expect("aligned four-block layout is valid");
        let range = layout
            .nonempty_range(1, 2)
            .expect("middle two-block range is valid");

        // SAFETY: typed candidates are exact aligned block starts within the live
        // stack backing. The misaligned interior remains raw for classification.
        unsafe {
            let first = BlockPtr::new_unchecked(blocks.as_mut_ptr().add(3).cast());
            let last = BlockPtr::new_unchecked(blocks.as_mut_ptr().add(6).cast());
            let aligned_interior = blocks.as_ptr().add(4).cast::<Block>();
            let below_start = BlockPtr::new_unchecked(blocks.as_mut_ptr().cast());
            let one_past = BlockPtr::new_unchecked(blocks.as_mut_ptr().add(9).cast());

            assert!(range.contains(first));
            assert!(range.contains(last));
            assert!(!range.contains(below_start));
            assert!(!range.contains(one_past));
            assert_eq!(range.index_of(first.as_ptr()), Some(0));
            assert_eq!(range.index_of(last.as_ptr()), Some(1));
            assert_eq!(range.index_of(aligned_interior), None);
            assert_eq!(range.index_of(below_start.as_ptr()), None);
            assert_eq!(range.index_of(one_past.as_ptr()), None);
            assert_eq!(range.index_of(core::ptr::null()), None);
        }
    }

    #[test]
    fn page_block_layout_from_page_couples_expected_block_size() {
        let mut blocks = [MaybeUninit::<Block>::uninit(); 2];
        let mut raw_page = MaybeUninit::<Page>::zeroed();
        // SAFETY: the stack page fixture initializes every geometry field read by
        // PageBlockLayout and its block backing remains live through the checks.
        unsafe {
            let raw = raw_page.as_mut_ptr();
            ptr::addr_of_mut!((*raw).start).write(NonNull::new(blocks.as_mut_ptr().cast::<u8>()));
            ptr::addr_of_mut!((*raw).block_size).write(size_of::<Block>());
            ptr::addr_of_mut!((*raw).reserved).write(2);
            let page = PagePtr::new_unchecked(raw);
            let expected = BlockSize::new_unchecked(size_of::<Block>());
            assert!(PageBlockLayout::from_page(page, expected).is_some());

            let mismatched = BlockSize::new_unchecked(2 * size_of::<Block>());
            assert!(PageBlockLayout::from_page(page, mismatched).is_none());
        }
    }

    #[test]
    fn page_block_layout_rejects_misalignment_and_arithmetic_overflow() {
        let mut words = [0usize; 2];
        // SAFETY: both starts are non-null pointers into live stack storage. The
        // misaligned pointer is rejected before any block pointer is derived.
        let (aligned, misaligned) = unsafe {
            let start = words.as_mut_ptr().cast::<u8>();
            (
                PageStart::new_unchecked(start),
                PageStart::new_unchecked(start.add(1)),
            )
        };
        // SAFETY: the alignment is non-zero.
        let aligned_size = unsafe { BlockSize::new_unchecked(align_of::<Block>()) };
        assert!(
            PageBlockLayout::from_parts(misaligned, aligned_size, ReservedBlockCount::new(1))
                .is_none()
        );
        // SAFETY: adding one to the non-zero alignment remains non-zero.
        let misaligned_stride = unsafe { BlockSize::new_unchecked(align_of::<Block>() + 1) };
        assert!(
            PageBlockLayout::from_parts(aligned, misaligned_stride, ReservedBlockCount::new(1))
                .is_none()
        );

        let maximum_aligned = usize::MAX & !(align_of::<Block>() - 1);
        // SAFETY: the maximum aligned value is non-zero on supported targets.
        let overflowing_product = unsafe { BlockSize::new_unchecked(maximum_aligned) };
        assert!(
            PageBlockLayout::from_parts(aligned, overflowing_product, ReservedBlockCount::new(2),)
                .is_none()
        );

        let overflowing_end = usize::MAX - aligned.as_ptr().addr() + 1;
        assert!(overflowing_end.is_multiple_of(align_of::<Block>()));
        // SAFETY: an aligned non-null stack address makes this distance non-zero.
        let overflowing_end = unsafe { BlockSize::new_unchecked(overflowing_end) };
        assert!(
            PageBlockLayout::from_parts(aligned, overflowing_end, ReservedBlockCount::new(1))
                .is_none()
        );
    }
}
