//! Atomic helpers for the page `xthread_free` ownership word.
//!
//! This module owns the packed-word protocol for the remote free-list head plus
//! owner bit. Callers get typed operations for push, collect, claim, and release
//! instead of spelling bit manipulation or CAS ordering at each use site.

use core::ptr;
use core::sync::atomic::{AtomicPtr, Ordering};

use super::BlockPtr;
use crate::types::Block;
use crate::types::{
    BatchValidationError, OwnedAbandonedPage, PageFreeListOwner, RemoteFreeBatch, ThreadFreeOwner,
    ThreadFreeWord,
};

#[must_use = "remote push outcomes must be consumed to preserve publication ownership"]
pub(crate) enum RemotePushResult {
    Published {
        previous: ThreadFreeWord,
        head: PublishedRemoteHead,
    },
    Retry {
        observed: ThreadFreeWord,
    },
}

/// A block head that remains published in the page's atomic thread-free word.
#[repr(transparent)]
#[derive(Debug)]
#[must_use = "published remote heads remain owned by the atomic thread-free word"]
pub(crate) struct PublishedRemoteHead(BlockPtr);

impl PublishedRemoteHead {
    /// # Safety
    /// `head` must be the head still published in a valid page's thread-free
    /// word at a documented raw compatibility ingress.
    #[cfg(any(test, mi_c_malloc_fast))]
    #[inline(always)]
    pub(crate) unsafe fn from_raw_compat(head: BlockPtr) -> Self {
        Self(head)
    }

    #[inline(always)]
    pub(crate) fn head(&self) -> BlockPtr {
        self.0
    }

    /// Consume the transient publication witness when another owner is
    /// responsible for collecting the still-published head.
    #[inline(always)]
    pub(crate) fn leave_published(self) {
        let Self(_head) = self;
    }

    /// Detach only the tail while leaving this head published atomically.
    ///
    /// # Safety
    /// `page` must own the abandoned-page thread-free protocol and `self`
    /// must be the head currently published for that page.
    #[inline(always)]
    pub(crate) unsafe fn detach_tail(
        self,
        page: &OwnedAbandonedPage,
    ) -> (PublishedRemoteHead, Option<DetachedRemoteList>) {
        let page_ptr = page.page();
        let next = unsafe {
            crate::types::freelist_wrappers::mi_block_next(page_ptr.as_ptr(), self.0.as_ptr())
        };
        let Some(tail) = BlockPtr::new(next) else {
            return (self, None);
        };
        unsafe { self.0.set_next(page_ptr, None) };
        (self, Some(DetachedRemoteList(Some(tail))))
    }
}

/// A remote chain no longer owned by the atomic thread-free word.
#[repr(transparent)]
#[derive(Debug)]
#[must_use = "detached remote lists must be collected or explicitly republished"]
pub(crate) struct DetachedRemoteList(Option<BlockPtr>);

impl DetachedRemoteList {
    #[cfg(test)]
    #[inline(always)]
    pub(crate) fn head(&self) -> Option<BlockPtr> {
        self.0
    }

    #[inline(always)]
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    /// # Safety
    /// The detached chain must belong to `page` and remain uniquely owned.
    #[inline]
    pub(crate) unsafe fn into_batch<O: PageFreeListOwner>(
        self,
        page: &O,
    ) -> Result<Option<RemoteFreeBatch>, BatchValidationError> {
        let page = page.page();
        let Some(head) = self.0 else {
            return Ok(None);
        };
        let (capacity, used) = unsafe { (page.capacity(), page.used()) };
        unsafe { RemoteFreeBatch::from_detached(page, head, capacity, used) }.map(Some)
    }
}

#[repr(transparent)]
pub(crate) struct AtomicThreadFree(AtomicPtr<Block>);

impl AtomicThreadFree {
    #[inline(always)]
    pub(crate) const fn empty() -> Self {
        Self(AtomicPtr::new(ptr::null_mut()))
    }

    #[cfg(test)]
    #[inline(always)]
    pub(crate) const fn new(word: ThreadFreeWord) -> Self {
        Self(AtomicPtr::new(word.raw()))
    }

    #[inline(always)]
    pub(crate) fn load_relaxed(&self) -> ThreadFreeWord {
        ThreadFreeWord::from_raw(self.0.load(Ordering::Relaxed))
    }

    #[inline(always)]
    pub(crate) fn store_relaxed(&self, word: ThreadFreeWord) {
        self.0.store(word.raw(), Ordering::Relaxed);
    }

    #[inline(always)]
    pub(crate) fn try_push(&self, expected: ThreadFreeWord, block: BlockPtr) -> RemotePushResult {
        let new_tf = ThreadFreeWord::from_parts(Some(block), ThreadFreeOwner::Owned);
        // Success requires `AcqRel`: `Release` publishes `block->next` to the
        // owner's `detach_head`, and `Acquire` consumes prior owner mutations
        // when the push claims an unowned abandoned page. Failure only reloads
        // the head to retry without dereferencing it, so `Relaxed` suffices.
        match self.0.compare_exchange_weak(
            expected.raw(),
            new_tf.raw(),
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => RemotePushResult::Published {
                previous: expected,
                head: PublishedRemoteHead(block),
            },
            Err(observed) => {
                #[cfg(feature = "bench-diagnostics")]
                crate::allocator::bench_diagnostics::remote_free_cas_retry();
                RemotePushResult::Retry {
                    observed: ThreadFreeWord::from_raw(observed),
                }
            }
        }
    }

    /// Clear the owned bit if `expected` still matches the live thread-free
    /// word, preserving the expected remote-list head (`Site.unown`: `Release`
    /// publishes the owner's plain page-field mutations to the next thread that
    /// claims ownership; failure only signals the caller to collect via
    /// `detach_head` (`Acquire`), so `Relaxed` suffices on failure).
    #[inline]
    pub(crate) fn release_ownership(&self, expected: &mut ThreadFreeWord) -> bool {
        if !expected.is_owned() {
            return false;
        }
        let new = expected.with_owner(ThreadFreeOwner::Unowned);
        match self.0.compare_exchange_weak(
            expected.raw(),
            new.raw(),
            Ordering::Release,
            Ordering::Relaxed,
        ) {
            Ok(_) => true,
            Err(observed) => {
                *expected = ThreadFreeWord::from_raw(observed);
                false
            }
        }
    }

    /// Atomically detach the current remote free-list head while preserving the
    /// ownership bit in `xthread_free`.
    ///
    /// Only the page's current owner may call `detach_head` (`OWNED_BIT` is
    /// already set and concurrent remote pushes preserve it), so a single
    /// wait-free `Acquire` swap with `(None, Owned)` detaches the entire chain
    /// without a CAS retry loop (`Site.collect`: `Acquire` suffices).
    ///
    /// Returning a `DetachedRemoteList` makes subsequent collection consume a
    /// uniquely owned chain instead of a raw `Block*`.
    #[inline]
    pub(crate) fn detach_head(&self) -> DetachedRemoteList {
        let old = ThreadFreeWord::from_raw(self.0.load(Ordering::Relaxed));
        crate::internal::mi_debug_assert!(old.is_owned());
        if old.head().is_none() {
            return DetachedRemoteList(None);
        }
        let owned_empty = ThreadFreeWord::from_parts(None, ThreadFreeOwner::Owned);
        let prev = ThreadFreeWord::from_raw(self.0.swap(owned_empty.raw(), Ordering::Acquire));
        crate::internal::mi_debug_assert!(prev.is_owned());
        DetachedRemoteList(prev.head())
    }

    /// Claim ownership of the page's thread-free list by setting the owned bit
    /// (bit 0 of `xthread_free`) in one `Acquire` read-modify-write
    /// (`Site.claim`: `Acquire` pairs with `release_ownership`'s `Release` to
    /// observe prior owner mutations; `AtomicPtr::fetch_or` preserves any
    /// published head's pointer provenance). Returns `true` if the bit was
    /// previously clear (i.e. this thread successfully claimed ownership).
    #[inline]
    pub(crate) fn claim_ownership(&self) -> bool {
        let old = self
            .0
            .fetch_or(ThreadFreeWord::OWNED_BIT, Ordering::Acquire);
        !ThreadFreeWord::from_raw(old).is_owned()
    }
}
