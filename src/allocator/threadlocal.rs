//! Dynamic thread-local key management.

use core::ffi::c_void;
use core::marker::PhantomData;
use core::mem::{align_of, size_of};
use core::ptr;
use core::slice;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};

use crate::allocator::aligned::zalloc_aligned;
use crate::allocator::alloc::rezalloc;
use crate::allocator::free::free;
use crate::internal::atomic::{AllocLock, SyncSentinel};
use crate::internal::bitmap::{BCHUNK_SIZE, Bitmap, ClaimDecision};
use crate::pal::{self, ThreadSlot};
use crate::types::ThreadLocalKey;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TlsSlot {
    version: usize,
    value: *mut c_void,
}

/// Fixed header for a thread's dynamic TLS table; `count` [`TlsSlot`] entries
/// immediately follow this header in memory whenever `count > 0`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ThreadLocals {
    count: usize,
}

const _: () = {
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
pub(crate) static THREAD_LOCALS_EMPTY: SyncSentinel<ThreadLocals> =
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
fn thread_locals_ptr() -> *mut ThreadLocals {
    let tls = pal::tls_get::<{ ThreadSlot::THREAD_LOCALS }>().cast::<ThreadLocals>();
    if pal::TLS_INIT_AS_NULL && tls.is_null() {
        thread_locals_empty_ptr()
    } else {
        tls
    }
}

#[inline]
fn set_thread_locals_ptr(tls: *mut ThreadLocals) {
    // A slot that starts null stands for the empty table as null.
    let stored = if pal::TLS_INIT_AS_NULL && ptr::eq(tls, thread_locals_empty_ptr()) {
        ptr::null_mut()
    } else {
        tls
    };
    pal::tls_set::<{ ThreadSlot::THREAD_LOCALS }>(stored.cast());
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
    unsafe fn current_unchecked() -> Self {
        // SAFETY: every TLS backend returns either this thread's live allocated
        // block or the process-lifetime immutable empty sentinel, never null.
        let ptr = unsafe { ptr::NonNull::new_unchecked(thread_locals_ptr()) };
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
    fn try_set(&mut self, key: ThreadLocalKey, value: *mut core::ffi::c_void) -> bool {
        let Some(slot) = self.slots_mut().get_mut(key_index(key).get()) else {
            return false;
        };
        slot.value = value;
        slot.version = key_version(key).get();
        true
    }

    #[inline]
    fn get(&self, key: ThreadLocalKey) -> *mut core::ffi::c_void {
        let Some(slot) = self.slots().get(key_index(key).get()) else {
            return ptr::null_mut();
        };
        if key_version(key).get() == slot.version {
            slot.value
        } else {
            ptr::null_mut()
        }
    }

    #[inline]
    fn expand_to_include(self, least_idx: ThreadLocalSlotIndex) -> Option<Self> {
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
        let old_ptr = if count_old == 0 {
            ptr::null_mut()
        } else {
            old.as_ptr().cast()
        };
        // SAFETY: a nonempty token owns this thread's allocation; the empty
        // sentinel maps to null. `size_new` covers the requested slot count.
        let tls = unsafe { rezalloc(old_ptr, size_new).cast::<ThreadLocals>() };
        let ptr = ptr::NonNull::new(tls)?;
        // SAFETY: the allocation is writable and sized for `count` slots.
        unsafe { (*ptr.as_ptr()).count = count };
        THREAD_LOCALS_EVER_USED.store(true, Ordering::Release);
        set_thread_locals_ptr(ptr.as_ptr());
        Some(Self {
            ptr,
            _current_thread: PhantomData,
        })
    }

    #[inline]
    fn release(self) {
        if self.count() == 0 {
            return;
        }
        // Clear the thread's TLS slot before entering the allocator free path,
        // which may itself consult current-thread TLS.
        let Self { ptr, .. } = self;
        set_thread_locals_ptr(thread_locals_empty_ptr());
        // SAFETY: a positive count distinguishes this thread's allocated block
        // from the immutable empty sentinel.
        unsafe { free(ptr.as_ptr().cast()) };
    }
}

#[inline]
fn key_index(key: ThreadLocalKey) -> ThreadLocalSlotIndex {
    ThreadLocalSlotIndex::new(key.get() & TLS_IDX_MASK)
}

#[inline]
fn key_version(key: ThreadLocalKey) -> ThreadLocalKeyVersion {
    ThreadLocalKeyVersion::new(key.get() >> TLS_IDX_BITS)
}

#[inline]
fn make_key(slot_index: ThreadLocalSlotIndex, version: ThreadLocalKeyVersion) -> ThreadLocalKey {
    crate::internal::alloc_debug_assert!(version.get() != 0 && version.get() <= TLS_VERSION_MAX);
    crate::internal::alloc_debug_assert!(slot_index.get() <= TLS_IDX_MAX);
    let key = (version.get() << TLS_IDX_BITS) | slot_index.get();
    crate::internal::alloc_debug_assert!(key != 0);
    // SAFETY: `version >= 1`, so shifting it into the upper bits is always non-zero.
    unsafe { ThreadLocalKey::new_unchecked(key) }
}

#[inline(never)]
fn thread_local_set_expand(key: ThreadLocalKey, val: *mut core::ffi::c_void) -> bool {
    if val.is_null() {
        return true;
    }
    let idx = key_index(key);
    // SAFETY: this slow entry holds the only current-thread view and consumes
    // it through expansion before the TLS pointer can change.
    let mut tls = match unsafe { CurrentThreadLocals::current_unchecked() }.expand_to_include(idx) {
        Some(tls) => tls,
        None => return false,
    };
    crate::internal::alloc_debug_assert!(tls.ptr.as_ptr() == thread_locals_ptr());
    crate::internal::alloc_debug_assert!(idx.get() < tls.count());
    let was_set = tls.try_set(key, val);
    crate::internal::alloc_debug_assert!(was_set);
    true
}

fn thread_local_claim() -> Option<ThreadLocalKey> {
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
    Some(make_key(
        ThreadLocalSlotIndex::new(idx),
        ThreadLocalKeyVersion::new(version),
    ))
}

fn thread_local_create_expand() -> bool {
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
    let newslots = unsafe { zalloc_aligned(newsize, BCHUNK_SIZE).cast::<Bitmap>() };
    if newslots.is_null() {
        return false;
    }

    if !slots.is_null() {
        let oldsize = Bitmap::layout(oldcount).bytes;
        unsafe {
            ptr::copy_nonoverlapping(slots.cast::<u8>(), newslots.cast::<u8>(), oldsize);
            free(slots.cast());
        }
    }

    unsafe {
        Bitmap::init_in_place(newslots, newcount);
        Bitmap::from_raw(newslots).init_set_range(oldcount, newcount - oldcount);
    }
    THREAD_LOCALS_FREE.store(newslots, Ordering::Release);
    true
}

#[cfg(rimalloc_os_process)]
#[inline(never)]
pub(crate) fn thread_locals_done() {
    if THREAD_LOCALS_FREE.load(Ordering::Acquire).is_null() {
        return;
    }
    let _guard = THREAD_LOCALS_LOCK.lock();
    let slots = THREAD_LOCALS_FREE.swap(ptr::null_mut(), Ordering::AcqRel);
    if !slots.is_null() {
        unsafe {
            free(slots.cast());
        }
    }
}

/// Ensures this thread's slot array can store `key` without writing a value.
#[inline(never)]
pub(crate) fn thread_local_reserve(key: ThreadLocalKey) -> bool {
    let idx = key_index(key);
    // SAFETY: this entry creates the sole operation-scoped view of the
    // current thread's stable TLS pointer and consumes it on expansion.
    let tls = unsafe { CurrentThreadLocals::current_unchecked() };
    if idx.get() < tls.count() {
        return true;
    }
    tls.expand_to_include(idx).is_some()
}

#[inline(never)]
pub(crate) fn thread_local_set(key: ThreadLocalKey, val: *mut core::ffi::c_void) -> bool {
    let was_set = {
        // SAFETY: this entry creates the sole operation-scoped view of the
        // current thread's stable TLS pointer.
        let mut tls = unsafe { CurrentThreadLocals::current_unchecked() };
        tls.try_set(key, val)
    };
    if was_set {
        true
    } else {
        thread_local_set_expand(key, val)
    }
}

#[inline(never)]
pub(crate) fn thread_local_get(key: ThreadLocalKey) -> *mut core::ffi::c_void {
    // SAFETY: this entry creates the sole operation-scoped view of the current
    // thread's stable TLS pointer and performs no reallocating call.
    unsafe { CurrentThreadLocals::current_unchecked() }.get(key)
}

#[inline(never)]
pub(crate) fn thread_locals_thread_done() {
    if !THREAD_LOCALS_EVER_USED.load(Ordering::Acquire) {
        return;
    }
    // SAFETY: thread teardown creates the sole current-thread view and consumes
    // it while releasing any allocated block.
    unsafe { CurrentThreadLocals::current_unchecked() }.release();
}

pub(crate) fn thread_local_create() -> Option<ThreadLocalKey> {
    let _guard = THREAD_LOCALS_LOCK.lock();
    if let Some(key) = thread_local_claim() {
        return Some(key);
    }
    if thread_local_create_expand() {
        thread_local_claim()
    } else {
        None
    }
}

#[inline(never)]
pub(crate) fn thread_local_free(key: ThreadLocalKey) {
    let idx = key_index(key);
    let _guard = THREAD_LOCALS_LOCK.lock();
    let slots = THREAD_LOCALS_FREE.load(Ordering::Acquire);
    if !slots.is_null() {
        let bitmap = unsafe { Bitmap::from_raw(slots) };
        if idx.get() < bitmap.max_bits() {
            bitmap.set_bit(idx.get());
        }
    }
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
        let key = make_key(ThreadLocalSlotIndex::new(17), ThreadLocalKeyVersion::new(3));
        assert_eq!(key_index(key).get(), 17);
        assert_eq!(key_version(key).get(), 3);
    }

    #[test]
    fn current_thread_locals_bounds_and_versions_slot_access() {
        let mut fixture = ThreadLocalsFixture {
            header: ThreadLocals { count: 3 },
            slots: [TlsSlot::default(); 3],
        };
        let value = ptr::without_provenance_mut::<core::ffi::c_void>(0x1000);
        let key = make_key(ThreadLocalSlotIndex::new(1), ThreadLocalKeyVersion::new(2));
        let stale = make_key(ThreadLocalSlotIndex::new(1), ThreadLocalKeyVersion::new(3));
        let out_of_bounds = make_key(ThreadLocalSlotIndex::new(3), ThreadLocalKeyVersion::new(2));

        // SAFETY: this is the sole token for `fixture` and it is dropped before
        // the fixture fields are inspected directly.
        {
            let mut tls = unsafe { fixture.token() };
            assert!(tls.try_set(key, value));
            assert_eq!(tls.get(key), value);
            assert!(tls.get(stale).is_null());
            assert!(!tls.try_set(out_of_bounds, value));
            assert!(tls.get(out_of_bounds).is_null());
        }
        assert_eq!(fixture.slots[1].version, 2);
        assert_eq!(fixture.slots[1].value, value);

        fixture.header.count = 0;
        // SAFETY: the prior token is out of scope and this is the sole token
        // for the fixture during the empty-block checks.
        let mut empty = unsafe { fixture.token() };
        assert!(!empty.try_set(key, value));
        assert!(empty.get(key).is_null());
    }

    #[test]
    fn null_out_of_range_set_does_not_expand_current_tls() {
        let before = thread_locals_ptr();
        let key = make_key(ThreadLocalSlotIndex::new(17), ThreadLocalKeyVersion::new(2));
        assert!(thread_local_set_expand(key, ptr::null_mut()));
        assert_eq!(thread_locals_ptr(), before);
    }

    #[test]
    #[cfg(not(miri))]
    fn current_thread_locals_expansion_preserves_slots_and_release_restores_sentinel() {
        std::thread::spawn(|| {
            assert_eq!(thread_locals_ptr(), thread_locals_empty_ptr());

            let first_key = make_key(ThreadLocalSlotIndex::new(1), ThreadLocalKeyVersion::new(2));
            let last_key = make_key(ThreadLocalSlotIndex::new(17), ThreadLocalKeyVersion::new(3));
            let first_value = ptr::without_provenance_mut::<core::ffi::c_void>(0x1000);
            let last_value = ptr::without_provenance_mut::<core::ffi::c_void>(0x2000);

            assert!(thread_local_set(first_key, first_value));
            assert!(thread_local_set(last_key, last_value));
            assert_eq!(thread_local_get(first_key), first_value);
            assert_eq!(thread_local_get(last_key), last_value);
            // SAFETY: no other current-thread token is live and these operations do
            // not change the TLS pointer.
            {
                let tls = unsafe { CurrentThreadLocals::current_unchecked() };
                assert!(tls.count() > 17);
            }

            thread_locals_thread_done();
            assert_eq!(thread_locals_ptr(), thread_locals_empty_ptr());
        })
        .join()
        .expect("isolated TLS test thread completes");
    }
}
