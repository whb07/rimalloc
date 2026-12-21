//! Packed `xthread_free` word (`ThreadFreeWord`) and atomic remote-free protocol (`AtomicThreadFree`).

use core::ptr;
use core::sync::atomic::{AtomicPtr, Ordering};

use super::block_next;
use super::{Block, BlockPtr};
#[cfg(feature = "bench-diagnostics")]
use crate::allocator::bench_diagnostics;
use crate::allocator::page::{
    BatchValidationError, OwnedAbandonedPage, PageFreeListOwner, RemoteFreeBatch,
};
use crate::internal::alloc_debug_assert;

/// Represents ownership state of a thread-free word.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ThreadFreeOwner {
    Owned,
    Unowned,
}

/// Represents the `xthread_free` atomic field.
/// Packs an aligned block pointer and an ownership bit while preserving strict
/// pointer provenance through `map_addr`.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct ThreadFreeWord(*mut Block);

impl ThreadFreeWord {
    pub(crate) const OWNED_BIT: usize = 1;

    /// Rebuild a packed thread-free word from raw atomic pointer storage.
    #[inline(always)]
    pub(crate) const fn from_raw(raw: *mut Block) -> Self {
        Self(raw)
    }

    #[cfg(all(test, not(miri)))]
    #[inline(always)]
    pub(crate) const fn from_raw_addr(raw: usize) -> Self {
        Self(ptr::without_provenance_mut(raw))
    }

    #[inline(always)]
    pub(crate) const fn raw(self) -> *mut Block {
        self.0
    }

    #[cfg(test)]
    #[inline(always)]
    pub(crate) fn raw_addr(self) -> usize {
        self.0.addr()
    }

    /// Return the nullable raw block head stored in the thread-free word,
    /// preserving the head's original provenance.
    #[inline(always)]
    pub(crate) fn head_raw(self) -> *mut Block {
        self.0.map_addr(|a| a & !Self::OWNED_BIT)
    }

    #[inline(always)]
    pub(crate) fn head(self) -> Option<BlockPtr> {
        BlockPtr::new(self.head_raw())
    }

    #[inline(always)]
    pub(crate) fn is_owned(self) -> bool {
        (self.0.addr() & Self::OWNED_BIT) != 0
    }

    #[inline(always)]
    pub(crate) fn with_owner(self, owned: ThreadFreeOwner) -> Self {
        let bit = match owned {
            ThreadFreeOwner::Owned => Self::OWNED_BIT,
            ThreadFreeOwner::Unowned => 0,
        };
        Self(self.0.map_addr(|a| (a & !Self::OWNED_BIT) | bit))
    }

    #[inline(always)]
    pub(crate) const fn owned_empty() -> Self {
        Self(ptr::without_provenance_mut(Self::OWNED_BIT))
    }

    #[inline(always)]
    pub(crate) fn from_parts(head: Option<BlockPtr>, owned: ThreadFreeOwner) -> Self {
        let base = match head {
            Some(ptr) => {
                alloc_debug_assert!((ptr.as_ptr().addr() & Self::OWNED_BIT) == 0);
                ptr.as_ptr()
            }
            None => ptr::null_mut(),
        };
        // The bit is clear in `base`, so setting it is an add, which stays one
        // instruction whichever pointer `base` takes its provenance from.
        let packed = match owned {
            ThreadFreeOwner::Owned => base.wrapping_byte_add(Self::OWNED_BIT),
            ThreadFreeOwner::Unowned => base,
        };
        Self(packed)
    }
}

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
    #[cfg(any(test, rimalloc_c_malloc_fast))]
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
    pub(crate) unsafe fn detach_tail<P: crate::pal::Pal, S>(
        self,
        page: &OwnedAbandonedPage<S>,
    ) -> (PublishedRemoteHead, Option<DetachedRemoteList>) {
        let page_ptr = page.page();
        let next = unsafe { block_next::<P>(page_ptr, self.0) };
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
    pub(crate) unsafe fn into_batch<P: crate::pal::Pal, O: PageFreeListOwner>(
        self,
        page: &O,
    ) -> Result<Option<RemoteFreeBatch>, BatchValidationError> {
        let page = page.page();
        let Some(head) = self.0 else {
            return Ok(None);
        };
        let (capacity, used) = unsafe { (page.as_held().capacity(), page.as_held().used()) };
        unsafe { RemoteFreeBatch::from_detached::<P>(page, head, capacity, used) }.map(Some)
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
    pub(crate) fn load_acquire(&self) -> ThreadFreeWord {
        ThreadFreeWord::from_raw(self.0.load(Ordering::Acquire))
    }

    #[inline(always)]
    pub(crate) fn store_relaxed(&self, word: ThreadFreeWord) {
        self.0.store(word.raw(), Ordering::Relaxed);
    }

    /// Try to publish `block` as the new head of the remote free list.
    ///
    /// This takes the word's address, not `&self`: the moment the exchange
    /// succeeds the page's owner may free the page, word included, and a
    /// reference argument would have to stay valid until this returns. The
    /// reference made here lives only for the exchange itself.
    ///
    /// # Safety
    /// `this` must point to a live thread-free word until the exchange
    /// succeeds.
    #[inline(always)]
    pub(crate) unsafe fn try_push(
        this: *const Self,
        expected: ThreadFreeWord,
        block: BlockPtr,
    ) -> RemotePushResult {
        let new_tf = ThreadFreeWord::from_parts(Some(block), ThreadFreeOwner::Owned);
        // Success requires `AcqRel`: `Release` publishes `block->next` to the
        // owner's `detach_head`, and `Acquire` consumes prior owner mutations
        // when the push claims an unowned abandoned page. Failure only reloads
        // the head to retry without dereferencing it, so `Relaxed` suffices.
        // SAFETY: the word is live until the exchange succeeds.
        match unsafe { &(*this).0 }.compare_exchange_weak(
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
                bench_diagnostics::remote_free_cas_retry();
                RemotePushResult::Retry {
                    observed: ThreadFreeWord::from_raw(observed),
                }
            }
        }
    }

    /// Single-shot strong compare-exchange variant of [`Self::try_push`] used
    /// by lock-free `try_free_atomic` so LL/SC targets do not fail spuriously.
    ///
    /// # Safety
    /// `this` must point to a live thread-free word until the exchange
    /// succeeds.
    #[inline(always)]
    pub(crate) unsafe fn try_push_strong(
        this: *const Self,
        expected: ThreadFreeWord,
        block: BlockPtr,
    ) -> RemotePushResult {
        let new_tf = ThreadFreeWord::from_parts(Some(block), ThreadFreeOwner::Owned);
        // SAFETY: the word is live until the exchange succeeds.
        match unsafe { &(*this).0 }.compare_exchange(
            expected.raw(),
            new_tf.raw(),
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => RemotePushResult::Published {
                previous: expected,
                head: PublishedRemoteHead(block),
            },
            Err(observed) => RemotePushResult::Retry {
                observed: ThreadFreeWord::from_raw(observed),
            },
        }
    }

    /// Clear the owned bit if `expected` still matches the live thread-free
    /// word, preserving the expected remote-list head (`Site.unown`: `Release`
    /// publishes the owner's plain page-field mutations to the next thread that
    /// claims ownership; failure only signals the caller to collect via
    /// `detach_head` (`Acquire`), so `Relaxed` suffices on failure).
    ///
    /// Like [`Self::try_push`] this takes the word's address: once the owned
    /// bit is clear another thread may claim the page and free it.
    ///
    /// # Safety
    /// `this` must point to a live thread-free word until the exchange
    /// succeeds.
    #[inline]
    pub(crate) unsafe fn release_ownership(
        this: *const Self,
        expected: ThreadFreeWord,
    ) -> Result<(), ThreadFreeWord> {
        if !expected.is_owned() {
            return Err(expected);
        }
        let new = expected.with_owner(ThreadFreeOwner::Unowned);
        // SAFETY: the word is live until the exchange succeeds.
        unsafe { &(*this).0 }
            .compare_exchange_weak(
                expected.raw(),
                new.raw(),
                Ordering::Release,
                Ordering::Relaxed,
            )
            .map(|_| ())
            .map_err(ThreadFreeWord::from_raw)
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
        let old = self.load_relaxed();
        alloc_debug_assert!(old.is_owned());
        if old.head().is_none() {
            return DetachedRemoteList(None);
        }
        let prev = ThreadFreeWord::from_raw(
            self.0
                .swap(ThreadFreeWord::owned_empty().raw(), Ordering::Acquire),
        );
        alloc_debug_assert!(prev.is_owned());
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::allocator::page::{Page, PagePtr};
    use core::{mem::MaybeUninit, ptr};

    #[test]
    fn thread_free_word_round_trips_owner_without_head() {
        let owned = ThreadFreeWord::from_parts(None, ThreadFreeOwner::Owned);
        assert_eq!(owned.raw_addr(), ThreadFreeWord::OWNED_BIT);
        assert!(owned.is_owned());
        assert!(owned.head().is_none());
        assert!(owned.head_raw().is_null());

        let unowned = ThreadFreeWord::from_parts(None, ThreadFreeOwner::Unowned);
        assert_eq!(unowned.raw_addr(), 0);
        assert!(!unowned.is_owned());
        assert!(unowned.head().is_none());
        assert!(unowned.head_raw().is_null());
    }

    #[test]
    fn thread_free_word_preserves_aligned_head_pointer() {
        let mut block = Block::default();
        let head = unsafe { BlockPtr::new_unchecked(ptr::addr_of_mut!(block)) };

        let word = ThreadFreeWord::from_parts(Some(head), ThreadFreeOwner::Owned);
        assert!(word.is_owned());
        assert_eq!(word.head().map(BlockPtr::as_ptr), Some(head.as_ptr()));
        assert_eq!(word.head_raw(), head.as_ptr());
        assert_eq!(
            word.raw_addr() & !ThreadFreeWord::OWNED_BIT,
            head.as_ptr().addr()
        );
    }

    #[test]
    fn thread_free_word_updates_owner_without_decoding_head() {
        let mut block = Block::default();
        let head = unsafe { BlockPtr::new_unchecked(ptr::addr_of_mut!(block)) };
        let word = ThreadFreeWord::from_parts(Some(head), ThreadFreeOwner::Owned);

        let unowned = word.with_owner(ThreadFreeOwner::Unowned);
        assert!(!unowned.is_owned());
        assert_eq!(unowned.head().map(BlockPtr::as_ptr), Some(head.as_ptr()));

        let owned = unowned.with_owner(ThreadFreeOwner::Owned);
        assert_eq!(owned.raw(), word.raw());
    }

    #[test]
    fn default_freelist_links_are_raw_pointers() {
        if crate::allocator::config::ENCODE_FREELIST {
            return;
        }

        let mut page = MaybeUninit::<Page>::zeroed();
        let page_ptr = unsafe { PagePtr::new_unchecked(page.as_mut_ptr()) };
        let first_target = Block::default();
        let raw_next = ptr::addr_of!(first_target).cast_mut();
        let mut block = Block {
            next: raw_next as usize,
        };
        let block_ptr = unsafe { BlockPtr::new_unchecked(&raw mut block) };

        let decoded = unsafe { block_next::<crate::pal::ActivePal>(page_ptr, block_ptr) };
        assert_eq!(decoded, raw_next);

        let second_target = Block::default();
        let replacement =
            unsafe { BlockPtr::new_unchecked(ptr::addr_of!(second_target).cast_mut()) };
        unsafe { block_ptr.set_next(page_ptr, Some(replacement)) };
        assert_eq!(block.next, replacement.as_ptr() as usize);
    }

    #[test]
    fn atomic_thread_free_claims_and_releases_ownership_bit() {
        let field = AtomicThreadFree::empty();

        assert!(!field.load_relaxed().is_owned());
        assert!(field.claim_ownership());
        assert!(field.load_relaxed().is_owned());
        assert!(!field.claim_ownership());
        let mut expected = field.load_relaxed();
        while let Err(observed) = unsafe { AtomicThreadFree::release_ownership(&field, expected) } {
            assert!(observed.is_owned());
            expected = observed;
        }
        assert!(!field.load_relaxed().is_owned());
        let expected = field.load_relaxed();
        assert!(unsafe { AtomicThreadFree::release_ownership(&field, expected) }.is_err());
    }

    #[test]
    fn atomic_thread_free_take_head_preserves_owner_bit() {
        let mut block = Block::default();
        let head = unsafe { BlockPtr::new_unchecked(ptr::addr_of_mut!(block)) };
        let word = ThreadFreeWord::from_parts(Some(head), ThreadFreeOwner::Owned);
        let field = AtomicThreadFree::new(word);

        let list = field.detach_head();
        assert_eq!(list.head().map(BlockPtr::as_ptr), Some(head.as_ptr()));

        let remaining = field.load_relaxed();
        assert!(remaining.is_owned());
        assert!(remaining.head().is_none());
    }

    #[test]
    fn remote_push_publishes_head_and_atomic_detach_owns_it() {
        let mut block = Block::default();
        let block = unsafe { BlockPtr::new_unchecked(ptr::addr_of_mut!(block)) };
        let initial = ThreadFreeWord::from_parts(None, ThreadFreeOwner::Owned);
        let mut page = MaybeUninit::<Page>::zeroed();
        let raw_page = page.as_mut_ptr();
        let page = unsafe { PagePtr::new_unchecked(raw_page) };
        unsafe { page.init_thread_free(AtomicThreadFree::new(initial)) };
        let field = unsafe { page.thread_free_cell() };

        let published = loop {
            match unsafe { AtomicThreadFree::try_push(field, initial, block) } {
                RemotePushResult::Published { previous, head } => {
                    assert_eq!(previous.raw(), initial.raw());
                    assert_eq!(head.head().as_ptr(), block.as_ptr());
                    break head;
                }
                RemotePushResult::Retry { observed } => {
                    assert_eq!(
                        observed.raw(),
                        initial.raw(),
                        "only a weak-CAS retry is valid"
                    )
                }
            }
        };
        published.leave_published();

        let detached = field.detach_head();
        assert_eq!(detached.head().map(BlockPtr::as_ptr), Some(block.as_ptr()));
        assert!(field.load_relaxed().head().is_none());
    }

    #[test]
    fn remote_push_retry_returns_observation_without_consuming_block() {
        let mut raw_block = Block::default();
        let block = unsafe { BlockPtr::new_unchecked(ptr::addr_of_mut!(raw_block)) };
        let live = ThreadFreeWord::from_parts(None, ThreadFreeOwner::Owned);
        let stale = ThreadFreeWord::from_parts(None, ThreadFreeOwner::Unowned);
        let mut page = MaybeUninit::<Page>::zeroed();
        let raw_page = page.as_mut_ptr();
        let page = unsafe { PagePtr::new_unchecked(raw_page) };
        unsafe { page.init_thread_free(AtomicThreadFree::new(live)) };
        let field = unsafe { page.thread_free_cell() };

        match unsafe { AtomicThreadFree::try_push(field, stale, block) } {
            RemotePushResult::Retry { observed } => assert_eq!(observed.raw(), live.raw()),
            RemotePushResult::Published { .. } => panic!("stale CAS must retry"),
        }
        assert_eq!(block.as_ptr(), ptr::addr_of_mut!(raw_block));
        assert_eq!(field.load_relaxed().raw(), live.raw());
    }

    #[test]
    fn empty_remote_free_list_collects_through_detached_atomic_path() {
        let mut page = MaybeUninit::<Page>::zeroed();
        let mut local = Block::default();
        unsafe {
            let raw_page = page.as_mut_ptr();
            let page_ptr = PagePtr::new_unchecked(raw_page);
            page_ptr.init_thread_free(AtomicThreadFree::new(ThreadFreeWord::from_parts(
                None,
                ThreadFreeOwner::Owned,
            )));
            page_ptr
                .as_held()
                .set_local_free(crate::allocator::block::LocalFreeList::from_raw(
                    ptr::addr_of_mut!(local),
                ));
            let remote = page_ptr.thread_free_cell().detach_head();
            assert!(remote.head().is_none());

            let local_before = page_ptr.as_held().local_free();
            let owned = OwnedAbandonedPage::new_unchecked(page_ptr);
            use crate::allocator::page::PageFreeListOwner;
            owned.collect_remote::<crate::pal::ActivePal>(remote, local_before);
            assert_eq!(
                page_ptr.as_held().local_free().as_raw(),
                ptr::addr_of_mut!(local)
            );
        }
    }
}
