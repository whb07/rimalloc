//! DT-2 pointer domain types (zero-cost newtypes over NonNull).
//! All types are #[repr(transparent)], Copy, Clone, PartialEq, Eq, etc.
//! They do not implement Deref or DerefMut.

use core::num::{NonZeroU8, NonZeroUsize};
use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

use super::atomic::{AtomicPageThreadId, AtomicThreadFree};
use super::constants::{
    Arena, ArenaPages, Block, HeapMeta, LARGE_MAX_OBJ_SIZE, MAX_ARENAS, PAGE_ALIGN, Page,
    PageKeysSlot, PageQueue, PageQueueKind, Subproc, ThreadHeap, Tld,
};
use super::freelist_wrappers::{
    AvailableFreeList, BlockTag, LocalFreeList, PageKeys, block_next_with_keys,
    set_block_next_with_keys,
};
use super::memid::MemId;
use super::page::{PageFlags, PageOwnerId, PageThreadId, ThreadId};
use super::scalar::{
    ArenaIndex, Bin, BlockSize, DirectBin, PageCapacity, ReservedBlockCount, SliceCount,
    UsableSize, UsedBlockCount,
};
use core::ptr::{self, NonNull};

use crate::allocator::stats::{AtomicStats, LocalStats};
use crate::internal::atomic::AllocLock;

macro_rules! define_ptr_wrapper {
    (@cap $name:ident, $raw_type:ty, new) => {
        impl $name {
            #[inline(always)]
            pub(crate) fn new(ptr: *mut $raw_type) -> Option<Self> {
                NonNull::new(ptr).map(Self)
            }
        }
    };
    (@cap $name:ident, $raw_type:ty, from_non_null) => {
        impl $name {
            #[inline(always)]
            pub(crate) const fn from_non_null(ptr: NonNull<$raw_type>) -> Self {
                Self(ptr)
            }
        }
    };
    (@cap $name:ident, $raw_type:ty, as_non_null) => {
        impl $name {
            #[inline(always)]
            pub(crate) const fn as_non_null(self) -> NonNull<$raw_type> {
                self.0
            }
        }
    };
    ($name:ident, $raw_type:ty, $doc:expr $(, $cap:ident)* $(,)?) => {
        #[doc = $doc]
        #[repr(transparent)]
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
        pub(crate) struct $name(NonNull<$raw_type>);

        impl $name {
            #[inline(always)]
            pub(crate) fn as_ptr(self) -> *mut $raw_type {
                self.0.as_ptr()
            }

            /// # Safety
            /// `ptr` must be non-null. This constructor does not establish
            /// pointee validity, initialization, liveness, or ownership.
            #[inline(always)]
            pub(crate) unsafe fn new_unchecked(ptr: *mut $raw_type) -> Self {
                // SAFETY: the caller proves `ptr` is non-null; constructing the
                // wrapper neither dereferences it nor creates a reference.
                Self(unsafe { NonNull::new_unchecked(ptr) })
            }
        }

        $(define_ptr_wrapper!(@cap $name, $raw_type, $cap);)*
    };
}

#[inline(always)]
pub(crate) fn ptr_is_aligned<T>(ptr: *const T, alignment: usize) -> bool {
    alignment == 0 || ptr.addr().is_multiple_of(alignment)
}

#[inline(always)]
pub(crate) fn ptr_align_up<T>(ptr: *const T, alignment: usize) -> *mut T {
    ptr.map_addr(|addr| crate::internal::align_up(addr, alignment))
        .cast_mut()
}

#[inline(always)]
pub(crate) fn ptr_align_down<T>(ptr: *const T, alignment: usize) -> *mut T {
    ptr.map_addr(|addr| crate::internal::align_down(addr, alignment))
        .cast_mut()
}

define_ptr_wrapper!(
    PagePtr,
    Page,
    "Non-null, aligned raw page metadata",
    new,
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
        crate::internal::alloc_debug_assert!(block_size > 0);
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
        UsedBlockCount::new(unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).used)) })
    }

    /// # Safety
    /// The page backing allocation must remain live, aligned, and writable for
    /// the `used` field; fresh metadata initialization is allowed. The caller
    /// must have exclusive access to that field, and `used` must not exceed the
    /// current initialized, stable capacity.
    #[inline(always)]
    pub(crate) unsafe fn set_used(self, used: UsedBlockCount) {
        unsafe { ptr::write(ptr::addr_of_mut!((*self.as_ptr()).used), used.get()) };
    }

    /// # Safety
    /// The page pointer must refer to initialized page metadata satisfying
    /// `used <= capacity <= reserved`.
    #[inline(always)]
    pub(crate) unsafe fn capacity(self) -> PageCapacity {
        let capacity = unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).capacity)) };
        crate::internal::alloc_debug_assert!(unsafe {
            self.used().get() <= capacity && capacity <= self.reserved().get()
        });
        // SAFETY: page metadata maintains `used <= capacity <= reserved`.
        unsafe { PageCapacity::new_unchecked(capacity) }
    }

    /// # Safety
    /// The page pointer must refer to live page metadata with exclusive local
    /// access to `used`, `capacity`, and `reserved`.
    #[inline(always)]
    pub(crate) unsafe fn add_capacity(self, extend: u16) -> PageCapacity {
        let current = unsafe { self.capacity() };
        let used = unsafe { self.used() };
        let reserved = unsafe { self.reserved() };
        let capacity = current.add(used, extend, reserved).unwrap_or_else(|| {
            crate::internal::alloc_debug_assert!(false);
            // SAFETY: fallback preserves existing wrapping behavior if violated.
            unsafe { PageCapacity::new_unchecked(current.get().wrapping_add(extend)) }
        });
        unsafe { ptr::write(ptr::addr_of_mut!((*self.as_ptr()).capacity), capacity.get()) };
        capacity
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
        let raw = self.as_ptr();
        // SAFETY: the caller owns or otherwise stabilizes the live page's
        // initialized available-list head for this raw-pointer snapshot.
        unsafe { AvailableFreeList::from_raw(ptr::read(ptr::addr_of!((*raw).free))) }
    }

    /// # Safety
    /// The page pointer must refer to initialized page metadata.
    #[inline(always)]
    pub(crate) unsafe fn free_raw(self) -> *mut Block {
        let raw = self.as_ptr();
        // SAFETY: the caller keeps the page and its available-list head live
        // and stable while the raw head value is copied.
        unsafe { ptr::read(ptr::addr_of!((*raw).free)) }
    }

    /// # Safety
    /// The page pointer must refer to writable page metadata.
    #[inline(always)]
    pub(crate) unsafe fn set_free(self, free: AvailableFreeList) {
        let raw = self.as_ptr();
        let head = free.as_raw();
        // SAFETY: the caller exclusively owns publication of the live page's
        // available-list head, and `free` supplies its initialized value.
        unsafe { ptr::write(ptr::addr_of_mut!((*raw).free), head) };
    }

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
    pub(crate) unsafe fn set_free_raw(self, head: *mut Block) {
        let raw = self.as_ptr();
        // SAFETY: the caller exclusively owns publication of the live page's
        // available-list head and supplies a valid link value.
        unsafe { ptr::write(ptr::addr_of_mut!((*raw).free), head) };
    }

    /// # Safety
    /// The page pointer must refer to initialized page metadata.
    #[inline(always)]
    pub(crate) unsafe fn local_free(self) -> LocalFreeList {
        let raw = self.as_ptr();
        // SAFETY: the caller has local ownership of the live page and keeps
        // its initialized local-list head stable for this snapshot.
        unsafe { LocalFreeList::from_raw(ptr::read(ptr::addr_of!((*raw).local_free))) }
    }

    /// # Safety
    /// The page pointer must refer to writable page metadata.
    #[inline(always)]
    pub(crate) unsafe fn set_local_free(self, local_free: LocalFreeList) {
        let raw = self.as_ptr();
        let head = local_free.as_raw();
        // SAFETY: the caller has exclusive local ownership of this page field,
        // and `local_free` is the initialized head to publish.
        unsafe { ptr::write(ptr::addr_of_mut!((*raw).local_free), head) };
    }

    /// # Safety
    /// The page pointer must refer to initialized page metadata whose queue
    /// links may be inspected by the page-queue protocol.
    #[inline(always)]
    pub(crate) unsafe fn queue_next(self) -> Option<PagePtr> {
        let raw = self.as_ptr();
        // SAFETY: the queue protocol keeps this live page linked and its
        // initialized `next` field stable during the read.
        PagePtr::new(unsafe { ptr::read(ptr::addr_of!((*raw).next)) })
    }

    /// # Safety
    /// The page pointer must refer to writable page metadata whose queue links
    /// are owned by the current page-queue mutation. A non-null `next` must be
    /// suitable for that caller-owned queue transition.
    #[inline(always)]
    pub(crate) unsafe fn set_queue_next(self, next: Option<PagePtr>) {
        let raw = self.as_ptr();
        let next = next.map(PagePtr::as_ptr).unwrap_or(ptr::null_mut());
        // SAFETY: this live page participates in the caller-owned queue
        // transition; the destination field is exclusive and `next` is not dereferenced.
        unsafe { ptr::write(ptr::addr_of_mut!((*raw).next), next) };
    }

    /// # Safety
    /// The page pointer must refer to initialized page metadata whose queue
    /// links may be inspected by the page-queue protocol.
    #[inline(always)]
    pub(crate) unsafe fn queue_prev(self) -> Option<PagePtr> {
        let raw = self.as_ptr();
        // SAFETY: the queue protocol keeps this live page linked and its
        // initialized `prev` field stable during the read.
        PagePtr::new(unsafe { ptr::read(ptr::addr_of!((*raw).prev)) })
    }

    /// # Safety
    /// The page pointer must refer to writable page metadata whose queue links
    /// are owned by the current page-queue mutation. A non-null `prev` must be
    /// suitable for that caller-owned queue transition.
    #[inline(always)]
    pub(crate) unsafe fn set_queue_prev(self, prev: Option<PagePtr>) {
        let raw = self.as_ptr();
        let prev = prev.map(PagePtr::as_ptr).unwrap_or(ptr::null_mut());
        // SAFETY: this live page participates in the caller-owned queue
        // transition; the destination field is exclusive and `prev` is not dereferenced.
        unsafe { ptr::write(ptr::addr_of_mut!((*raw).prev), prev) };
    }

    /// # Safety
    /// The page pointer and `xthread_id` field must remain live and initialized
    /// for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn thread_id_cell<'a>(self) -> &'a AtomicPageThreadId {
        // SAFETY: projects directly to the owner word without creating `&Page`.
        unsafe { Page::thread_id_cell(self.as_ptr()) }
    }

    /// # Safety
    /// The page pointer and remote-free field must remain live and
    /// initialized for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn thread_free_cell<'a>(self) -> &'a AtomicThreadFree {
        // SAFETY: projects directly to the remote-free word without creating `&Page`.
        unsafe { Page::thread_free_cell(self.as_ptr()) }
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
        NonZeroUsize::new(unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).slice_committed)) })
    }

    /// # Safety
    /// The page pointer must refer to writable page metadata.
    #[inline(always)]
    pub(crate) unsafe fn set_slice_committed(self, committed: Option<NonZeroUsize>) {
        unsafe {
            ptr::write(
                ptr::addr_of_mut!((*self.as_ptr()).slice_committed),
                committed.map_or(0, NonZeroUsize::get),
            );
        }
    }

    /// Returns `None` when the page is not pending retirement, or `Some(countdown)`
    /// for an active retirement countdown.
    ///
    /// # Safety
    /// The page pointer must refer to valid page metadata.
    #[inline(always)]
    pub(crate) unsafe fn retire_expire(self) -> Option<NonZeroU8> {
        NonZeroU8::new(unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).retire_expire)) })
    }

    /// # Safety
    /// The page pointer must refer to writable page metadata.
    #[inline(always)]
    pub(crate) unsafe fn set_retire_expire(self, expire: Option<NonZeroU8>) {
        unsafe {
            ptr::write(
                ptr::addr_of_mut!((*self.as_ptr()).retire_expire),
                expire.map_or(0, NonZeroU8::get),
            );
        }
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
            let current = ptr::read(ptr::addr_of!((*self.as_ptr()).retire_expire));
            crate::internal::alloc_debug_assert!(current > 0);
            let next = NonZeroU8::new(current - 1);
            self.set_retire_expire(next);
            next
        }
    }

    /// Returns the owning heap of this page (falling back to the process main
    /// heap when `(*page).heap` is null).
    ///
    /// # Safety
    /// The page pointer must refer to live page metadata owned by this allocator.
    #[inline]
    pub(crate) unsafe fn heap(self) -> HeapPtr {
        unsafe {
            HeapPtr::new(ptr::read(ptr::addr_of!((*self.as_ptr()).heap)))
                .unwrap_or_else(crate::allocator::init::heap_main)
        }
    }

    /// # Safety
    /// The page pointer must refer to initialized page metadata with a non-null
    /// block-area start.
    #[inline(always)]
    pub(crate) unsafe fn start(self) -> PageStart {
        let raw = self.as_ptr();
        // SAFETY: the caller keeps the initialized page metadata live and its
        // non-null block-area start stable for this read and wrapper creation.
        unsafe { PageStart::new_unchecked(ptr::read(ptr::addr_of!((*raw).start))) }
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
        crate::internal::alloc_debug_assert!(unsafe { self.is_abandoned_mapped() });
        unsafe { self.thread_id_cell().store_owner(PageOwnerId::Abandoned) };
    }

    /// # Safety
    /// The page pointer must refer to live initialized page metadata.
    #[inline(always)]
    pub(crate) unsafe fn thread_free_head(self) -> *mut Block {
        unsafe { self.thread_free_cell().load_relaxed().head_raw() }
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
        crate::internal::alloc_debug_assert!(capacity.get() <= reserved.get());
        capacity.get() < reserved.get()
    }

    /// # Safety
    /// The page pointer must refer to live initialized page metadata whose
    /// `reserved`, `used`, and `free` fields are stable under caller ownership.
    #[inline(always)]
    pub(crate) unsafe fn is_full(self) -> bool {
        let full = unsafe { self.reserved().get() == self.used().get() };
        crate::internal::alloc_debug_assert!(!full || unsafe { self.free().is_empty() });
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
            match (*self.as_ptr()).memid {
                MemId::Os { base, .. } => {
                    base.is_some_and(|base| base.as_ptr() < self.as_ptr().cast::<u8>())
                }
                _ => false,
            }
        }
    }

    /// # Safety
    /// The page pointer must refer to live non-abandoned page metadata.
    #[inline(always)]
    pub(crate) unsafe fn theap(self) -> ThreadHeapPtr {
        let raw = self.as_ptr();
        crate::internal::alloc_debug_assert!(!unsafe { self.is_abandoned() });
        let theap = unsafe { (*raw).theap };
        crate::internal::alloc_debug_assert!(!theap.is_null());
        unsafe { ThreadHeapPtr::new_unchecked(theap) }
    }

    /// # Safety
    /// The page pointer must refer to live writable page metadata, and `theap`
    /// (if `Some`) must point to an initialized thread heap with a valid TLD.
    #[inline]
    pub(crate) unsafe fn set_theap(self, theap: Option<ThreadHeapPtr>) {
        let raw = self.as_ptr();
        unsafe {
            (*raw).theap = theap.map_or(ptr::null_mut(), ThreadHeapPtr::as_ptr);
            let owner = match theap {
                Some(theap) => {
                    let tid = (*theap.tld_local().as_ptr()).thread_id;
                    let thread_id = ThreadId::new(tid).unwrap_or_else(|| {
                        crate::internal::alloc_debug_assert!(false);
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
        let raw = self.as_ptr();
        unsafe {
            if (*raw).memid.is_arena() {
                ptr_align_down((*raw).start, PAGE_ALIGN)
            } else {
                raw.cast::<u8>()
            }
        }
    }

    /// # Safety
    /// The page pointer must refer to live initialized page metadata.
    #[inline(always)]
    pub(crate) unsafe fn slice_offset_of(self, offset_relative_to_page_start: usize) -> usize {
        unsafe {
            ((*self.as_ptr()).start.addr() - self.slice_start().addr())
                + offset_relative_to_page_start
        }
    }
}

define_ptr_wrapper!(
    BlockPtr,
    Block,
    "Non-null block pointer, block-aligned for its page",
    new,
    from_non_null
);

impl BlockPtr {
    /// Read the next block pointer in `page`'s free list (without a page-map
    /// lookup, since `scan_detached_chain` performs its own range validation
    /// and foreign-link classification).
    ///
    /// # Safety
    /// `self` must be a readable, properly aligned block link under the active
    /// tracking state. `page` must be its live owning page with initialized,
    /// stable encoding keys.
    #[inline(always)]
    pub(crate) unsafe fn next(self, page: PagePtr) -> Option<BlockPtr> {
        let keys = unsafe { page.keys() };
        BlockPtr::new(unsafe { block_next_with_keys(page, self, keys) })
    }

    /// # Safety
    /// `self` must be a writable, properly aligned block link under the active
    /// tracking state. `page` must be its live owning page with initialized,
    /// stable encoding keys, and `next` must be null or a block in that same
    /// free-list domain.
    #[inline(always)]
    pub(crate) unsafe fn set_next(self, page: PagePtr, next: Option<BlockPtr>) {
        let keys = unsafe { page.keys() };
        unsafe { set_block_next_with_keys(page, self, next, keys) };
    }

    /// Returns true if `user` is a guarded allocation inside this block.
    ///
    /// # Safety
    /// `self` and `user` must refer to the same allocated block when guarded
    /// allocation is enabled.
    #[inline]
    pub(crate) unsafe fn is_guarded(self, user: UserPtr) -> bool {
        if !crate::internal::GUARDED_MODE {
            return false;
        }
        unsafe {
            let offset = user.as_ptr().offset_from(self.as_ptr().cast::<u8>());
            offset >= core::mem::size_of::<Block>() as isize && BlockTag::is_guarded(self)
        }
    }
}
define_ptr_wrapper!(
    HeapPtr,
    HeapMeta,
    "Non-null raw heap metadata",
    new,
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
        SubprocPtr::new(unsafe { ptr::read(ptr::addr_of!((*raw).subproc)) })
    }

    /// # Safety
    /// The heap pointer must refer to initialized heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn thread_heaps(self) -> Option<ThreadHeapPtr> {
        let raw = self.as_ptr();
        // SAFETY: the caller keeps the initialized heap live and stabilizes its
        // thread-heap list head while this pointer value is copied.
        ThreadHeapPtr::new(unsafe { ptr::read(ptr::addr_of!((*raw).theaps)) })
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
    /// The heap pointer must refer to heap metadata whose stats field is valid.
    #[inline(always)]
    pub(crate) unsafe fn stats(self) -> *const AtomicStats {
        let raw = self.as_ptr();
        // SAFETY: the caller keeps the heap allocation live and in bounds;
        // projecting its initialized stats field creates only a raw pointer.
        unsafe { ptr::addr_of!((*raw).stats) }
    }

    /// # Safety
    /// The heap pointer must refer to live initialized `HeapMeta` storage for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn abandoned_count_cell<'a>(self, bin: Bin) -> &'a AtomicUsize {
        // SAFETY: projects directly to the atomic element without creating `&HeapMeta`.
        unsafe { &(*self.as_ptr()).abandoned_count[bin.as_usize()] }
    }

    /// # Safety
    /// The heap pointer must refer to live initialized `HeapMeta` storage for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn arena_pages_slot<'a>(self, idx: ArenaIndex) -> &'a AtomicPtr<ArenaPages> {
        // SAFETY: projects directly to the atomic element without creating `&HeapMeta`.
        unsafe { &(*self.as_ptr()).arena_pages[idx.get() as usize] }
    }
}

define_ptr_wrapper!(
    ThreadHeapPtr,
    ThreadHeap,
    "Non-null raw thread heap metadata",
    new,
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
        crate::internal::alloc_debug_assert!(!raw.is_null());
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

    /// # Safety
    /// The thread-heap pointer must refer to initialized thread-heap metadata.
    /// Every direct-cache slot must contain either the non-null empty-page
    /// sentinel or a live page pointer.
    #[inline(always)]
    pub(crate) unsafe fn direct_page(self, bin: DirectBin) -> PagePtr {
        let raw = self.as_ptr();
        // SAFETY: the initialized direct cache never contains null slots.
        unsafe {
            PagePtr::new_unchecked(ptr::read(ptr::addr_of!(
                (*raw).pages_free_direct[bin.get() as usize]
            )))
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
        crate::internal::alloc_debug_assert!(start <= end);
        let page = page.as_ptr();
        // SAFETY: typed bins bound the inclusive initialized cache range; the
        // caller exclusively owns every projected slot and supplies a non-null value.
        unsafe {
            let pages = ptr::addr_of_mut!((*raw).pages_free_direct).cast::<*mut Page>();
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
}
define_ptr_wrapper!(TldPtr, Tld, "Non-null thread-local data", new);

impl TldPtr {
    /// # Safety
    /// The TLD pointer must refer to initialized thread-local metadata.
    #[inline(always)]
    pub(crate) unsafe fn subproc(self) -> Option<SubprocPtr> {
        let raw = self.as_ptr();
        // SAFETY: the caller keeps the initialized TLD live and stabilizes its
        // subprocess association while this raw pointer value is copied.
        SubprocPtr::new(unsafe { ptr::read(ptr::addr_of!((*raw).subproc)) })
    }

    /// # Safety
    /// The TLD pointer must refer to initialized thread-local metadata.
    #[inline(always)]
    pub(crate) unsafe fn thread_heaps(self) -> Option<ThreadHeapPtr> {
        let raw = self.as_ptr();
        // SAFETY: the caller keeps the initialized TLD live and stabilizes its
        // thread-heap list head while this raw pointer value is copied.
        ThreadHeapPtr::new(unsafe { ptr::read(ptr::addr_of!((*raw).theaps)) })
    }

    /// # Safety
    /// The TLD pointer must refer to live thread-local metadata whose lock
    /// field stays valid for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn thread_heaps_lock<'a>(self) -> &'a AllocLock {
        let raw = self.as_ptr();
        unsafe { &(*raw).theaps_lock }
    }
}
define_ptr_wrapper!(ArenaPtr, Arena, "Non-null raw arena metadata", new);

impl ArenaPtr {
    /// # Safety
    /// The arena pointer must refer to live initialized `Arena` storage with a
    /// stable `index` field.
    #[inline(always)]
    pub(crate) unsafe fn index(self) -> ArenaIndex {
        // SAFETY: reads only the immutable `index` field without creating `&Arena`.
        let index = unsafe { ptr::read(ptr::addr_of!((*self.as_ptr()).index)) };
        crate::internal::alloc_debug_assert!(index < MAX_ARENAS);
        // SAFETY: `index < MAX_ARENAS` is asserted above and enforced at registration.
        unsafe { ArenaIndex::new_unchecked(index as u16) }
    }

    /// # Safety
    /// The arena pointer must refer to writable arena metadata.
    #[inline(always)]
    pub(crate) unsafe fn set_index(self, index: ArenaIndex) {
        let raw = self.as_ptr();
        // SAFETY: the caller exclusively owns initialization of this live
        // arena's identity and supplies the typed published arena index.
        unsafe { ptr::write(ptr::addr_of_mut!((*raw).index), index.get() as usize) };
    }

    /// # Safety
    /// The arena pointer must refer to initialized arena metadata with non-zero
    /// slice count. The count must remain stable and be representable as the
    /// allocator's `u32`-backed `SliceCount` for the duration of the read.
    #[inline(always)]
    pub(crate) unsafe fn slice_count(self) -> SliceCount {
        let raw = self.as_ptr();
        // SAFETY: the caller keeps the initialized arena live and its non-zero
        // slice count stable and readable for this snapshot.
        let count = unsafe { ptr::read(ptr::addr_of!((*raw).slice_count)) };
        crate::internal::alloc_debug_assert!(count != 0);
        SliceCount::from_usize(count).unwrap_or_else(|| {
            crate::internal::alloc_debug_assert!(false);
            // SAFETY: the caller guarantees a representable non-zero slice
            // count; one only preserves release behavior after impossible failure.
            unsafe { SliceCount::new_unchecked(1) }
        })
    }
}
define_ptr_wrapper!(SubprocPtr, Subproc, "Non-null raw subproc metadata", new);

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
    /// The subproc pointer must refer to subproc metadata whose stats field is valid.
    #[inline(always)]
    pub(crate) unsafe fn stats(self) -> *const AtomicStats {
        let raw = self.as_ptr();
        // SAFETY: the caller keeps the subprocess live and in bounds; projecting
        // its initialized stats field creates only a raw pointer.
        unsafe { ptr::addr_of!((*raw).stats) }
    }
}
define_ptr_wrapper!(PageQueuePtr, PageQueue, "Non-null page queue");

impl PageQueuePtr {
    /// # Safety
    /// The page-queue pointer must refer to initialized page-queue metadata.
    #[inline(always)]
    pub(crate) unsafe fn first(self) -> Option<PagePtr> {
        let raw = self.as_ptr();
        // SAFETY: the caller keeps the initialized queue live and its first-page
        // link stable under queue ownership while the pointer value is copied.
        PagePtr::new(unsafe { ptr::read(ptr::addr_of!((*raw).first)) })
    }

    /// # Safety
    /// The page-queue pointer must remain live and the caller must exclusively
    /// own its head transition. A non-null `first` must be suitable for that
    /// caller-owned queue transition.
    #[inline(always)]
    pub(crate) unsafe fn set_first(self, first: Option<PagePtr>) {
        let raw = self.as_ptr();
        let first = first.map(PagePtr::as_ptr).unwrap_or(ptr::null_mut());
        // SAFETY: the live queue participates in the caller-owned transition;
        // its head field is exclusive and `first` is not dereferenced here.
        unsafe { ptr::write(ptr::addr_of_mut!((*raw).first), first) };
    }

    /// # Safety
    /// The page-queue pointer must refer to initialized page-queue metadata.
    #[inline(always)]
    pub(crate) unsafe fn last(self) -> Option<PagePtr> {
        let raw = self.as_ptr();
        // SAFETY: the caller keeps the initialized queue live and its last-page
        // link stable under queue ownership while the pointer value is copied.
        PagePtr::new(unsafe { ptr::read(ptr::addr_of!((*raw).last)) })
    }

    /// # Safety
    /// The page-queue pointer must remain live and the caller must exclusively
    /// own its tail transition. A non-null `last` must be suitable for that
    /// caller-owned queue transition.
    #[inline(always)]
    pub(crate) unsafe fn set_last(self, last: Option<PagePtr>) {
        let raw = self.as_ptr();
        let last = last.map(PagePtr::as_ptr).unwrap_or(ptr::null_mut());
        // SAFETY: the live queue participates in the caller-owned transition;
        // its tail field is exclusive and `last` is not dereferenced here.
        unsafe { ptr::write(ptr::addr_of_mut!((*raw).last), last) };
    }

    /// Iterate over all pages currently linked in this queue.
    ///
    /// Captures each page's `next` link before yielding so callers may safely
    /// unlink or release the yielded page without invalidating traversal.
    ///
    /// # Safety
    /// The queue and every reachable page's forward link must remain live and
    /// initialized until the iterator advances past that page.
    #[inline(always)]
    pub(crate) unsafe fn iter(self) -> PageQueueIter {
        PageQueueIter {
            next: unsafe { self.first() },
        }
    }

    /// Walk this queue and return true if `page` is currently linked in it.
    ///
    /// # Safety
    /// The queue and every reachable page's forward/backward links must remain
    /// live, initialized, and stable throughout traversal.
    #[inline]
    pub(crate) unsafe fn contains(self, page: PagePtr) -> bool {
        for list_ptr in unsafe { self.iter() } {
            crate::internal::alloc_debug_assert!(unsafe {
                list_ptr
                    .queue_next()
                    .is_none_or(|next| next.queue_prev() == Some(list_ptr))
            });
            crate::internal::alloc_debug_assert!(unsafe {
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

    #[cfg(test)]
    /// # Safety
    /// The page-queue pointer must refer to initialized page-queue metadata.
    #[inline(always)]
    pub(crate) unsafe fn count(self) -> usize {
        let raw = self.as_ptr();
        unsafe { ptr::read(ptr::addr_of!((*raw).count)) }
    }

    #[cfg(test)]
    /// # Safety
    /// The page-queue pointer must refer to writable page-queue metadata.
    #[inline(always)]
    pub(crate) unsafe fn set_count(self, count: usize) {
        let raw = self.as_ptr();
        unsafe { ptr::write(ptr::addr_of_mut!((*raw).count), count) };
    }

    /// # Safety
    /// The page-queue pointer must refer to initialized page-queue metadata.
    #[inline(always)]
    pub(crate) unsafe fn kind(self) -> PageQueueKind {
        let raw = self.as_ptr();
        // SAFETY: the caller keeps the initialized queue live and its kind
        // classification stable and readable.
        unsafe { ptr::read(ptr::addr_of!((*raw).kind)) }
    }

    /// # Safety
    /// The page-queue pointer must refer to initialized page-queue metadata.
    #[inline(always)]
    pub(crate) unsafe fn block_size(self) -> Option<BlockSize> {
        unsafe { self.kind() }.block_size()
    }
}

define_ptr_wrapper!(
    UserPtr,
    u8,
    "Non-null pointer returned to/from user",
    as_non_null
);
define_ptr_wrapper!(PageStart, u8, "Start of page block area");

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
define_ptr_wrapper!(SliceStart, u8, "Aligned arena slice start", as_non_null);
define_ptr_wrapper!(
    OsMemPtr,
    u8,
    "OS allocation base",
    new,
    from_non_null,
    as_non_null
);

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
        let block = self
            .area
            .start()
            .as_ptr()
            .with_addr(address)
            .cast::<Block>();
        // SAFETY: construction validated the full non-overflowing reserved
        // interval, and `index` is inside it.
        unsafe { BlockPtr::new_unchecked(block) }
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
mod tests;
