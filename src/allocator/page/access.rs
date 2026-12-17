//! Safe page access: `PageRef` (a live page) and `HeldPage` (a page its
//! capability holds).
//!
//! `Page` fields follow three access rules, proved for the protocol in
//! `formal/Rimalloc/Proofs/Access.lean` and tabled in `formal/CORRESPONDENCE.md`
//! ("Page field access"):
//!
//! * fixed fields (`reserved`, `start`, `block_size`, `keys`, `heap`, `memid`)
//!   are written only while a page is set up or released (`hdr_kept`), so any
//!   thread that keeps the page live may read them;
//! * atomic fields (`xthread_id`, `xthread_free`) may be read by any such thread;
//! * held fields (`free`, `used`, `capacity`, `retire_expire`, `free_is_zero`,
//!   `local_free`, `theap`, queue links, `slice_committed`) are touched only by
//!   the page's holder (`held_by_holder`), and successive holders are ordered
//!   (`reachable_raceFree`).
//!
//! A [`PageRef`] is borrowed from something that keeps its page live (a page
//! capability, or a live block of the page) and reads fixed and atomic fields.
//! A [`HeldPage`] is borrowed from a capability that holds its page and also
//! reads held fields. Both are borrows, so they end before the capability is
//! consumed (for example by a release), and neither crosses threads.
//!
//! Only reads are safe here. Writes keep their `unsafe` contracts on
//! [`PagePtr`]: a held field's value carries invariants other code relies on
//! (a free list must belong to its page, `used` must count its blocks), so
//! changing one is an operation of the page kernel, not of its readers.

use core::marker::PhantomData;
use core::num::{NonZeroU8, NonZeroUsize};
use core::ops::Deref;

use super::model::{Page, PagePtr, PageStart};
use super::queues::PageQueuePtr;
use crate::allocator::block::{AvailableFreeList, Block, BlockPtr, LocalFreeList, PageKeys};
use crate::allocator::heap::{HeapPtr, HeapRef};
use crate::allocator::memid::MemId;
use crate::allocator::scalar::{BlockSize, PageCapacity, ReservedBlockCount, UsedBlockCount};
use crate::allocator::thread_heap::{ThreadHeap, ThreadHeapPtr};

/// A page kept live for `'a`: its fixed and atomic fields read safely.
#[derive(Clone, Copy, Debug)]
#[repr(transparent)]
pub(crate) struct PageRef<'a> {
    page: PagePtr,
    _live: PhantomData<&'a Page>,
}

/// A page held for `'a` by the capability it is borrowed from (its owner or
/// claimer): every field reads safely.
#[derive(Clone, Copy, Debug)]
#[repr(transparent)]
pub(crate) struct HeldPage<'a> {
    page: PageRef<'a>,
}

impl<'a> PageRef<'a> {
    /// # Safety
    /// `page` must be initialized and published, and must not be released or
    /// reused for `'a`.
    #[inline(always)]
    pub(crate) const unsafe fn new_unchecked(page: PagePtr) -> Self {
        Self {
            page,
            _live: PhantomData,
        }
    }

    /// The page's identity, for raw operations of the page kernel.
    #[inline(always)]
    pub(crate) const fn ptr(self) -> PagePtr {
        self.page
    }
}

impl<'a> HeldPage<'a> {
    /// # Safety
    /// The caller must hold `page` (as its owner, claimer, or under an
    /// exclusive teardown epoch) for `'a`, and must not let the result cross
    /// threads.
    #[inline(always)]
    pub(crate) const unsafe fn new_unchecked(page: PagePtr) -> Self {
        Self {
            // SAFETY: a held page is live while it is held.
            page: unsafe { PageRef::new_unchecked(page) },
        }
    }

    #[inline(always)]
    pub(crate) const fn ptr(self) -> PagePtr {
        self.page.ptr()
    }

    /// The page's heap, live while the page is held: a heap is destroyed only
    /// when none of its pages is in use.
    #[inline(always)]
    pub(crate) fn heap(self) -> HeapRef<'a> {
        // SAFETY: above.
        unsafe { HeapRef::new_unchecked(self.page.heap()) }
    }
}

impl<'a> Deref for HeldPage<'a> {
    type Target = PageRef<'a>;

    #[inline(always)]
    fn deref(&self) -> &PageRef<'a> {
        &self.page
    }
}

/// Safe forwarders to the `PagePtr` reads a page access level allows.
macro_rules! reads {
    ($ty:ident: $( fn $name:ident($($arg:ident: $t:ty),*) -> $ret:ty; )*) => {
        impl<'a> $ty<'a> {
            $(
                #[inline(always)]
                pub(crate) fn $name(self $(, $arg: $t)*) -> $ret {
                    // SAFETY: the access rules above allow this read for
                    // this access level, and the page is live for `'a`.
                    unsafe { self.ptr().$name($($arg),*) }
                }
            )*
        }
    };
}

// Fixed and atomic fields, and what derives from them.
reads!(PageRef:
    fn block_size() -> BlockSize;
    fn reserved() -> ReservedBlockCount;
    fn keys() -> PageKeys;
    fn heap() -> HeapPtr;
    fn start() -> PageStart;
    fn memid() -> MemId;
    fn is_singleton() -> bool;
    fn is_huge() -> bool;
    fn slice_start() -> *mut u8;
    fn is_in_full() -> bool;
    fn is_abandoned() -> bool;
    fn is_abandoned_mapped() -> bool;
    fn thread_free_head() -> Option<BlockPtr>;
    fn is_owned() -> bool;
    fn stats_bin() -> usize;
);

// Held fields, and what derives from them.
reads!(HeldPage:
    fn used() -> UsedBlockCount;
    fn capacity() -> PageCapacity;
    fn free() -> AvailableFreeList;
    fn free_raw() -> *mut Block;
    fn local_free() -> LocalFreeList;
    fn queue_prev() -> Option<PagePtr>;
    fn slice_committed() -> Option<NonZeroUsize>;
    fn retire_expire() -> Option<NonZeroU8>;
    fn theap() -> ThreadHeapPtr;
    fn theap_raw() -> *mut ThreadHeap;
    fn all_free() -> bool;
    fn has_immediate_free() -> bool;
    fn is_expandable() -> bool;
    fn is_full() -> bool;
    fn is_mostly_used() -> bool;
    fn queue() -> PageQueuePtr;
);

// The retire countdown only decides when an empty page is released, and a
// release still needs every block free, so its holder may set it to anything.
impl HeldPage<'_> {
    #[inline(always)]
    pub(crate) fn set_retire_expire(self, expire: Option<NonZeroU8>) {
        // SAFETY: a held page's countdown is this thread's to change; any
        // value is memory-safe (above).
        unsafe { self.ptr().set_retire_expire(expire) }
    }

    #[inline(always)]
    pub(crate) fn reset_retire_expire(self) {
        // SAFETY: as for `set_retire_expire`.
        unsafe { self.ptr().reset_retire_expire() }
    }

    #[inline(always)]
    pub(crate) fn decrement_retire_expire(self) -> Option<NonZeroU8> {
        // SAFETY: as for `set_retire_expire`.
        unsafe { self.ptr().decrement_retire_expire() }
    }
}
