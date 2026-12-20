//! Safe page access: `PageRef` (a live page) and `HeldPage` (a page its
//! capability holds).
//!
//! `Page` fields follow three access rules, proved for the protocol in
//! `formal/Rimalloc/Proofs/Access.lean` and tabled in `formal/CORRESPONDENCE.md`
//! ("Page field access"). The field types in [`Page`] encode them:
//!
//! * fixed fields (`reserved`, `start`, `block_size`, `keys`, `heap`, `memid`)
//!   are plain. They are written only while a page is set up or released
//!   (`hdr_kept`), so any thread that keeps the page live may read them;
//! * atomic fields (`xthread_id`, `xthread_free`) may be read by any such thread;
//! * held fields (`free`, `used`, `capacity`, `retire_expire`, `free_is_zero`,
//!   `local_free`, `theap`, `slice_committed`) are `Cell`s. They are touched only
//!   by the page's holder (`held_by_holder`), and successive holders are ordered
//!   (`reachable_raceFree`). The queue links are `UnsafeCell` slots that only
//!   the queue and list kernels touch.
//!
//! A [`PageRef`] is borrowed from something that keeps its page live (a page
//! capability, or a live block of the page). It lends a [`SharedPage`], which
//! reads the fixed and atomic fields. A [`HeldPage`] is borrowed from a
//! capability that holds its page. It lends a [`Page`], which also reads the
//! held fields. Both are borrows, so they end before the capability is
//! consumed (for example by a release), and neither crosses threads.
//!
//! Both keep the page's raw handle and lend a reference for one use at a time.
//! The functions that set a page up or release it write its fixed fields and
//! free its memory through that handle; a reference held across either would
//! be invalid, so none is.
//!
//! Reads are safe. So is a write whose value nothing unsafe relies on (the
//! retirement countdown). Other writes are `unsafe` methods of [`Page`] with a
//! contract about the value alone: a free list must belong to its page, `used`
//! must count its blocks. Whether the page is live and held is part of none of
//! them.

use core::marker::PhantomData;
use core::ops::Deref;

use super::model::{Page, PagePtr, SharedPage};
use crate::allocator::config::PAGE_ALIGN;
use crate::allocator::heap::HeapRef;
use crate::allocator::ptr::ptr_align_down;

/// A page kept live for `'a`: its fixed and atomic fields read safely, through
/// [`SharedPage`].
///
/// It holds the page's raw handle, not a reference: the page may belong to
/// another thread, and what it is borrowed from (a remote-free capability, for
/// one) may give the page up while a reference would still be in scope.
#[derive(Clone, Copy, Debug)]
#[repr(transparent)]
pub(crate) struct PageRef<'a> {
    page: PagePtr,
    _live: PhantomData<&'a Page>,
}

/// A page held for `'a` by the capability it is borrowed from (its owner or
/// claimer): every field reads safely, through [`Page`].
///
/// It also holds the raw handle and lends a `&Page` for each use, so the code
/// that releases a page can keep using the handle after its last read.
#[derive(Clone, Copy, Debug)]
#[repr(transparent)]
pub(crate) struct HeldPage<'a> {
    page: PageRef<'a>,
}

impl<'a> PageRef<'a> {
    /// # Safety
    /// `page`'s geometry must be set up, and `page` must not be released or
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

    /// The page metadata's address, without escaping to a raw handle.
    #[inline(always)]
    pub(crate) fn addr(self) -> usize {
        self.page.as_ptr().addr()
    }

    /// The start of the page's slice range: the block area's aligned base in
    /// an arena, or the page metadata itself for an OS-backed page. It carries
    /// the provenance of the page's backing, which a reference to the metadata
    /// would not.
    #[inline(always)]
    pub(crate) fn slice_start(self) -> *mut u8 {
        if self.memid().is_arena() {
            ptr_align_down(self.start().as_ptr(), PAGE_ALIGN)
        } else {
            self.page.as_ptr().cast::<u8>()
        }
    }

    #[inline(always)]
    pub(crate) fn slice_offset_of(self, offset_relative_to_page_start: usize) -> usize {
        (self.start().as_ptr().addr() - self.slice_start().addr()) + offset_relative_to_page_start
    }
}

impl Deref for PageRef<'_> {
    type Target = SharedPage;

    #[inline(always)]
    fn deref(&self) -> &SharedPage {
        // SAFETY: the page is set up and live for `'a`, which outlives this
        // borrow; `SharedPage` reads only fields that no thread writes then,
        // and atomics.
        unsafe { &*self.page.as_ptr().cast::<SharedPage>() }
    }
}

impl<'a> HeldPage<'a> {
    /// # Safety
    /// `page`'s geometry must be set up. The caller must hold `page` (as its
    /// owner, claimer, or under an exclusive set-up or teardown) for `'a`, and
    /// must not let the result cross threads.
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

    /// This page as a thread that only keeps it live sees it.
    #[inline(always)]
    pub(crate) const fn live(self) -> PageRef<'a> {
        self.page
    }

    /// The page metadata's address, for model trace events.
    #[cfg(rimalloc_model_trace)]
    #[inline(always)]
    pub(crate) fn addr(self) -> usize {
        self.page.addr()
    }

    /// The page's heap, live while the page is held: a heap is destroyed only
    /// when none of its pages is in use.
    #[inline(always)]
    pub(crate) fn heap(self) -> HeapRef<'a> {
        // SAFETY: above.
        unsafe { HeapRef::new_unchecked(self.page.heap()) }
    }

    #[inline(always)]
    pub(crate) fn slice_start(self) -> *mut u8 {
        self.page.slice_start()
    }
}

impl Deref for HeldPage<'_> {
    type Target = Page;

    #[inline(always)]
    fn deref(&self) -> &Page {
        // SAFETY: the page is set up and held by this thread for `'a`, which
        // outlives this borrow, so no other thread touches its cells.
        unsafe { &*self.page.ptr().as_ptr() }
    }
}
