//! Dynamic thread-local key management.

use core::marker::PhantomData;
use core::mem::{align_of, size_of};
use core::ptr;
use core::slice;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};

use crate::allocator::alloc::aligned::zalloc_aligned;
use crate::allocator::alloc::zalloc;
use crate::allocator::free::free;
use crate::allocator::scalar::ThreadLocalKey;
use crate::allocator::thread_heap::ThreadHeapPtr;
use crate::internal::alloc_debug_assert;
use crate::internal::atomic::{AllocLock, SyncSentinel};
use crate::internal::bitmap::{BCHUNK_SIZE, Bitmap, ClaimDecision};
use crate::pal::{Pal, ThreadSlot, Tls as _};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TlsSlot {
    version: usize,
    value: Option<ThreadHeapPtr>,
}

/// Fixed header for a thread's dynamic TLS table; `count` [`TlsSlot`] entries
/// immediately follow this header in memory whenever `count > 0`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ThreadLocals {
    count: usize,
}

const _: () = {
    assert!(size_of::<TlsSlot>() == 2 * size_of::<usize>());
    assert!(align_of::<ThreadLocals>() >= align_of::<TlsSlot>());
    assert!(size_of::<ThreadLocals>().is_multiple_of(align_of::<TlsSlot>()));
};

#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ThreadLocalSlotIndex(usize);

impl ThreadLocalSlotIndex {
    #[inline(always)]
    const fn new(raw: usize) -> Self {
        Self(raw)
    }

    #[inline(always)]
    const fn get(self) -> usize {
        self.0
    }
}

#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ThreadLocalKeyVersion(usize);

impl ThreadLocalKeyVersion {
    #[inline(always)]
    const fn new(version: usize) -> Self {
        Self(version)
    }

    #[inline(always)]
    const fn get(self) -> usize {
        self.0
    }
}

pub const TLS_IDX_BITS: usize = (usize::BITS as usize) / 4;
pub const TLS_IDX_MASK: usize = (1usize << TLS_IDX_BITS) - 1;
pub const TLS_IDX_MAX: usize = TLS_IDX_MASK;
pub const TLS_VERSION_MAX: usize = usize::MAX >> TLS_IDX_BITS;

/// The table every thread starts with: no slots. Never written.
pub static THREAD_LOCALS_EMPTY: SyncSentinel<ThreadLocals> =
    SyncSentinel::new(ThreadLocals { count: 0 });

#[inline]
fn thread_locals_empty_ptr() -> *mut ThreadLocals {
    THREAD_LOCALS_EMPTY.as_ptr()
}

static THREAD_LOCALS_LOCK: AllocLock = AllocLock::new();
static THREAD_LOCALS_FREE: AtomicPtr<Bitmap> = AtomicPtr::new(ptr::null_mut());
static THREAD_LOCALS_VERSION: AtomicUsize = AtomicUsize::new(0);
static THREAD_LOCALS_EVER_USED: AtomicBool = AtomicBool::new(false);

#[inline]
fn thread_locals_ptr<P: Pal>() -> *mut ThreadLocals {
    let tls = P::Tls::get::<{ ThreadSlot::THREAD_LOCALS }>().cast::<ThreadLocals>();
    if P::Tls::INIT_AS_NULL && tls.is_null() {
        thread_locals_empty_ptr()
    } else {
        tls
    }
}

#[inline]
fn set_thread_locals_ptr<P: Pal>(tls: *mut ThreadLocals) {
    // A slot that starts null stands for the empty table as null.
    let stored = if P::Tls::INIT_AS_NULL && ptr::eq(tls, thread_locals_empty_ptr()) {
        ptr::null_mut()
    } else {
        tls
    };
    P::Tls::set::<{ ThreadSlot::THREAD_LOCALS }>(stored.cast());
}

struct CurrentThreadLocals {
    ptr: ptr::NonNull<ThreadLocals>,
    _current_thread: PhantomData<*mut ()>,
}

impl CurrentThreadLocals {
    /// # Safety
    /// The current TLS pointer must remain stable and no other
    /// `CurrentThreadLocals` token may remain live until this token is consumed.
    #[inline]
    unsafe fn current_unchecked<P: Pal>() -> Self {
        // SAFETY: every TLS backend returns either this thread's live allocated
        // block or the process-lifetime immutable empty sentinel, never null.
        let ptr = unsafe { ptr::NonNull::new_unchecked(thread_locals_ptr::<P>()) };
        Self {
            ptr,
            _current_thread: PhantomData,
        }
    }

    #[inline]
    fn count(&self) -> usize {
        // SAFETY: this token keeps the current thread's TLS block stable until
        // it is consumed by expansion or release.
        unsafe { (*self.ptr.as_ptr()).count }
    }

    #[inline]
    fn slots(&self) -> &[TlsSlot] {
        let count = self.count();
        if count == 0 {
            return &[];
        }
        // SAFETY: `count > 0` implies `count` initialized `TlsSlot` entries
        // immediately follow the `ThreadLocals` header in this allocation, and
        // `self` is the sole current-thread token.
        unsafe { slice::from_raw_parts(self.ptr.as_ptr().add(1).cast::<TlsSlot>(), count) }
    }

    #[inline]
    fn slots_mut(&mut self) -> &mut [TlsSlot] {
        let count = self.count();
        if count == 0 {
            return &mut [];
        }
        // SAFETY: `count > 0` implies `count` writable `TlsSlot` entries
        // immediately follow the `ThreadLocals` header in this allocation, and
        // `&mut self` grants exclusive current-thread access.
        unsafe { slice::from_raw_parts_mut(self.ptr.as_ptr().add(1).cast::<TlsSlot>(), count) }
    }

    #[inline]
    fn try_set(&mut self, key: ThreadLocalKey, value: ThreadHeapPtr) -> bool {
        let Some(slot) = self.slots_mut().get_mut(key.index().get()) else {
            return false;
        };
        slot.value = Some(value);
        slot.version = key.version().get();
        true
    }

    #[inline]
    fn get(&self, key: ThreadLocalKey) -> Option<ThreadHeapPtr> {
        let slot = self.slots().get(key.index().get())?;
        (key.version().get() == slot.version)
            .then_some(slot.value)
            .flatten()
    }

    #[inline]
    fn expand_to_include<P: Pal>(self, least_idx: ThreadLocalSlotIndex) -> Option<Self> {
        let count_old = self.count();
        // End the scoped view before entering the allocator, which may access
        // the current thread's TLS while resizing its backing storage.
        let Self { ptr: old, .. } = self;
        let mut count = if count_old == 0 {
            16
        } else if count_old >= 1024 {
            count_old.saturating_add(1024)
        } else {
            count_old.saturating_mul(2)
        };
        if count <= least_idx.get() {
            count = least_idx.get() + 1;
        }
        if count > TLS_IDX_MAX {
            return None;
        }

        let size_new =
            size_of::<ThreadLocals>().checked_add(count.checked_mul(size_of::<TlsSlot>())?)?;
        let ptr = ptr::NonNull::new(zalloc::<P>(size_new).cast::<ThreadLocals>())?;
        // SAFETY: `ptr` is freshly zeroed for `size_new` bytes, and when
        // `count_old > 0`, `old` holds `count_old < count` live `TlsSlot`s.
        unsafe {
            if count_old > 0 {
                let size_old = size_of::<ThreadLocals>() + count_old * size_of::<TlsSlot>();
                ptr::copy_nonoverlapping(
                    old.as_ptr().cast::<u8>(),
                    ptr.as_ptr().cast::<u8>(),
                    size_old,
                );
            }
            (*ptr.as_ptr()).count = count;
        }
        set_thread_locals_ptr::<P>(ptr.as_ptr());
        // Dynamic OS TLS backends (e.g. macOS/Android lazy pthread keys or
        // Windows expansion slots) may silently drop writes under slot
        // exhaustion. Roll back `ptr` and leave any prior table intact.
        if thread_locals_ptr::<P>() != ptr.as_ptr() {
            // SAFETY: `ptr` was allocated above and never retained in TLS.
            unsafe { free::<P>(ptr.as_ptr().cast()) };
            return None;
        }
        THREAD_LOCALS_EVER_USED.store(true, Ordering::Release);
        if count_old > 0 {
            // SAFETY: TLS now points to `ptr`, so the old table is unreferenced.
            unsafe { free::<P>(old.as_ptr().cast()) };
        }
        Some(Self {
            ptr,
            _current_thread: PhantomData,
        })
    }

    #[inline]
    fn release<P: Pal>(self) {
        if self.count() == 0 {
            return;
        }
        // Clear the thread's TLS slot before entering the allocator free path,
        // which may itself consult current-thread TLS.
        let Self { ptr, .. } = self;
        set_thread_locals_ptr::<P>(thread_locals_empty_ptr());
        // SAFETY: a positive count distinguishes this thread's allocated block
        // from the immutable empty sentinel.
        unsafe { free::<P>(ptr.as_ptr().cast()) };
    }
}

fn claim_key() -> Option<ThreadLocalKey> {
    let slots = THREAD_LOCALS_FREE.load(Ordering::Acquire);
    if slots.is_null() {
        return None;
    }
    let bitmap = unsafe { Bitmap::from_raw(slots) };
    let idx = bitmap.try_find_and_claim(0, |_| ClaimDecision::Claimed)?;
    let mut version = THREAD_LOCALS_VERSION
        .load(Ordering::Relaxed)
        .wrapping_add(1);
    if version >= TLS_VERSION_MAX {
        version = 1;
    }
    THREAD_LOCALS_VERSION.store(version, Ordering::Relaxed);
    Some(ThreadLocalKey::from_parts(
        ThreadLocalSlotIndex::new(idx),
        ThreadLocalKeyVersion::new(version),
    ))
}

fn expand_free_bitmap<P: Pal>() -> bool {
    let slots = THREAD_LOCALS_FREE.load(Ordering::Acquire);
    let oldcount = if slots.is_null() {
        0
    } else {
        unsafe { Bitmap::from_raw(slots) }.max_bits()
    };
    let Some(newcount) = oldcount.checked_add(1024) else {
        return false;
    };
    if newcount > TLS_IDX_MAX {
        return false;
    }
    let newsize = Bitmap::layout(newcount).bytes;
    let newslots = unsafe { zalloc_aligned::<P>(newsize, BCHUNK_SIZE).cast::<Bitmap>() };
    if newslots.is_null() {
        return false;
    }

    if !slots.is_null() {
        let oldsize = Bitmap::layout(oldcount).bytes;
        unsafe {
            ptr::copy_nonoverlapping(slots.cast::<u8>(), newslots.cast::<u8>(), oldsize);
            free::<P>(slots.cast());
        }
    }

    unsafe {
        Bitmap::init_in_place(newslots, newcount);
        Bitmap::from_raw(newslots).init_set_range(oldcount, newcount - oldcount);
    }
    THREAD_LOCALS_FREE.store(newslots, Ordering::Release);
    true
}

#[inline(never)]
pub fn done<P: Pal>() {
    if THREAD_LOCALS_FREE.load(Ordering::Acquire).is_null() {
        return;
    }
    let _guard = THREAD_LOCALS_LOCK.lock::<P>();
    let slots = THREAD_LOCALS_FREE.swap(ptr::null_mut(), Ordering::AcqRel);
    if !slots.is_null() {
        unsafe {
            free::<P>(slots.cast());
        }
    }
}

impl ThreadLocalKey {
    #[inline]
    fn index(self) -> ThreadLocalSlotIndex {
        ThreadLocalSlotIndex::new(self.get() & TLS_IDX_MASK)
    }

    #[inline]
    fn version(self) -> ThreadLocalKeyVersion {
        ThreadLocalKeyVersion::new(self.get() >> TLS_IDX_BITS)
    }

    #[inline]
    fn from_parts(slot_index: ThreadLocalSlotIndex, version: ThreadLocalKeyVersion) -> Self {
        alloc_debug_assert!(version.get() != 0 && version.get() <= TLS_VERSION_MAX);
        alloc_debug_assert!(slot_index.get() <= TLS_IDX_MAX);
        let key = (version.get() << TLS_IDX_BITS) | slot_index.get();
        alloc_debug_assert!(key != 0);
        // SAFETY: `version >= 1`, so shifting it into the upper bits is always non-zero.
        unsafe { Self::new_unchecked(key) }
    }

    #[inline(never)]
    fn store_expand<P: Pal>(self, val: ThreadHeapPtr) -> bool {
        let idx = self.index();
        // SAFETY: this slow entry holds the only current-thread view and consumes
        // it through expansion before the TLS pointer can change.
        let mut tls = match unsafe { CurrentThreadLocals::current_unchecked::<P>() }
            .expand_to_include::<P>(idx)
        {
            Some(tls) => tls,
            None => return false,
        };
        alloc_debug_assert!(tls.ptr.as_ptr() == thread_locals_ptr::<P>());
        alloc_debug_assert!(idx.get() < tls.count());
        let was_set = tls.try_set(self, val);
        alloc_debug_assert!(was_set);
        true
    }

    /// Ensures this thread's slot array can store `self` without writing a value.
    #[inline(never)]
    pub(crate) fn reserve<P: Pal>(self) -> bool {
        let idx = self.index();
        // SAFETY: this entry creates the sole operation-scoped view of the
        // current thread's stable TLS pointer and consumes it on expansion.
        let tls = unsafe { CurrentThreadLocals::current_unchecked::<P>() };
        if idx.get() < tls.count() {
            return true;
        }
        tls.expand_to_include::<P>(idx).is_some()
    }

    #[inline(never)]
    pub(crate) fn store<P: Pal>(self, val: ThreadHeapPtr) -> bool {
        let was_set = {
            // SAFETY: this entry creates the sole operation-scoped view of the
            // current thread's stable TLS pointer.
            let mut tls = unsafe { CurrentThreadLocals::current_unchecked::<P>() };
            tls.try_set(self, val)
        };
        if was_set {
            true
        } else {
            self.store_expand::<P>(val)
        }
    }

    #[inline(never)]
    pub(crate) fn load<P: Pal>(self) -> Option<ThreadHeapPtr> {
        // SAFETY: this entry creates the sole operation-scoped view of the current
        // thread's stable TLS pointer and performs no reallocating call.
        unsafe { CurrentThreadLocals::current_unchecked::<P>() }.get(self)
    }

    pub fn create<P: Pal>() -> Option<Self> {
        let _guard = THREAD_LOCALS_LOCK.lock::<P>();
        if let Some(key) = claim_key() {
            return Some(key);
        }
        if expand_free_bitmap::<P>() {
            claim_key()
        } else {
            None
        }
    }

    #[inline(never)]
    pub fn free<P: Pal>(self) {
        let idx = self.index();
        let _guard = THREAD_LOCALS_LOCK.lock::<P>();
        let slots = THREAD_LOCALS_FREE.load(Ordering::Acquire);
        if !slots.is_null() {
            let bitmap = unsafe { Bitmap::from_raw(slots) };
            if idx.get() < bitmap.max_bits() {
                bitmap.set_bit(idx.get());
            }
        }
    }
}

#[inline(never)]
pub fn thread_done<P: Pal>() {
    if !THREAD_LOCALS_EVER_USED.load(Ordering::Acquire) {
        return;
    }
    // SAFETY: thread teardown creates the sole current-thread view and consumes
    // it while releasing any allocated block.
    unsafe { CurrentThreadLocals::current_unchecked::<P>() }.release::<P>();
}

#[cfg(test)]
mod tests {
    use super::*;
    use static_assertions::assert_not_impl_any;

    assert_not_impl_any!(CurrentThreadLocals: Copy, Clone, Send, Sync);

    #[repr(C)]
    struct ThreadLocalsFixture {
        header: ThreadLocals,
        slots: [TlsSlot; 3],
    }

    impl ThreadLocalsFixture {
        /// # Safety
        /// No other token or access to this fixture may overlap the returned token.
        unsafe fn token(&mut self) -> CurrentThreadLocals {
            CurrentThreadLocals {
                ptr: ptr::NonNull::from_mut(self).cast(),
                _current_thread: PhantomData,
            }
        }
    }

    #[test]
    fn key_helpers_split_index_and_version_domains() {
        let key = ThreadLocalKey::from_parts(
            ThreadLocalSlotIndex::new(17),
            ThreadLocalKeyVersion::new(3),
        );
        assert_eq!(key.index().get(), 17);
        assert_eq!(key.version().get(), 3);
    }

    #[test]
    fn current_thread_locals_bounds_and_versions_slot_access() {
        let mut fixture = ThreadLocalsFixture {
            header: ThreadLocals { count: 3 },
            slots: [TlsSlot::default(); 3],
        };
        let value = unsafe { ThreadHeapPtr::new_unchecked(ptr::without_provenance_mut(0x1000)) };
        let key =
            ThreadLocalKey::from_parts(ThreadLocalSlotIndex::new(1), ThreadLocalKeyVersion::new(2));
        let stale =
            ThreadLocalKey::from_parts(ThreadLocalSlotIndex::new(1), ThreadLocalKeyVersion::new(3));
        let out_of_bounds =
            ThreadLocalKey::from_parts(ThreadLocalSlotIndex::new(3), ThreadLocalKeyVersion::new(2));

        // SAFETY: this is the sole token for `fixture` and it is dropped before
        // the fixture fields are inspected directly.
        {
            let mut tls = unsafe { fixture.token() };
            assert!(tls.try_set(key, value));
            assert_eq!(tls.get(key), Some(value));
            assert!(tls.get(stale).is_none());
            assert!(!tls.try_set(out_of_bounds, value));
            assert!(tls.get(out_of_bounds).is_none());
        }
        assert_eq!(fixture.slots[1].version, 2);
        assert_eq!(fixture.slots[1].value, Some(value));

        fixture.header.count = 0;
        // SAFETY: the prior token is out of scope and this is the sole token
        // for the fixture during the empty-block checks.
        let mut empty = unsafe { fixture.token() };
        assert!(!empty.try_set(key, value));
        assert!(empty.get(key).is_none());
    }

    #[test]
    #[cfg(not(miri))]
    fn current_thread_locals_expansion_preserves_slots_and_release_restores_sentinel() {
        use crate::test_pal::TestPal as P;
        std::thread::spawn(|| {
            assert_eq!(thread_locals_ptr::<P>(), thread_locals_empty_ptr());

            let first_key = ThreadLocalKey::from_parts(
                ThreadLocalSlotIndex::new(1),
                ThreadLocalKeyVersion::new(2),
            );
            let last_key = ThreadLocalKey::from_parts(
                ThreadLocalSlotIndex::new(17),
                ThreadLocalKeyVersion::new(3),
            );
            let first_value =
                unsafe { ThreadHeapPtr::new_unchecked(ptr::without_provenance_mut(0x1000)) };
            let last_value =
                unsafe { ThreadHeapPtr::new_unchecked(ptr::without_provenance_mut(0x2000)) };

            assert!(first_key.store::<P>(first_value));
            assert!(last_key.store::<P>(last_value));
            assert_eq!(first_key.load::<P>(), Some(first_value));
            assert_eq!(last_key.load::<P>(), Some(last_value));
            // SAFETY: no other current-thread token is live and these operations do
            // not change the TLS pointer.
            {
                let tls = unsafe { CurrentThreadLocals::current_unchecked::<P>() };
                assert!(tls.count() > 17);
            }

            thread_done::<P>();
            assert_eq!(thread_locals_ptr::<P>(), thread_locals_empty_ptr());
        })
        .join()
        .expect("isolated TLS test thread completes");
    }
}
