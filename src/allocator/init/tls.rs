//! Thread identity and the calling thread's heap slots, on the PAL `Tls`
//! contract.

use core::ptr;

use crate::allocator::heap::{_mi_heap_theap_get_or_init, _mi_heap_theap_get_peek};
use crate::allocator::thread_heap::{_mi_theap_incref_typed, mi_theap_decref_inline};
use crate::pal::{self, ThreadSlot};
use crate::types::{MI_THREADID_ABANDONED_MAPPED, HeapMeta, ThreadHeap};
use crate::types::{PagePtr, ThreadHeapPtr};

/// Returns the stable address of the statically initialized empty thread-heap
/// sentinel. The raw pointer is non-owning and grants no dereference rights.
#[inline]
pub(crate) fn __mi_theap_empty() -> *mut ThreadHeap {
    pal::static_addr!(crate::allocator::init::THEAP_EMPTY).cast()
}

/// True if the thread-heap slots start null instead of at the empty-heap
/// sentinel, so readers of the raw slots must handle null.
pub const MI_THEAP_INITASNULL: bool = pal::TLS_INIT_AS_NULL;

/// # Safety
///
/// Reads the current thread's raw default thread heap slot. The caller must
/// tolerate a null result. A nonnull value is allocator-published live
/// current-thread metadata or the static empty sentinel; both have a readable,
/// initialized TLD pointer/header while published. Reading fields that require
/// an initialized heap still requires validating that the value is not the
/// empty sentinel, and the raw result does not extend any metadata lifetime.
#[inline(always)]
unsafe fn _mi_theap_default_raw() -> *mut ThreadHeap {
    pal::tls_get::<{ ThreadSlot::THEAP_DEFAULT }>().cast()
}

/// # Safety
///
/// Returns the current thread's default thread heap or the empty sentinel. The
/// caller must treat the returned pointer as allocator-owned thread-local state.
#[inline]
pub(crate) unsafe fn _mi_theap_default() -> *mut ThreadHeap {
    let theap = unsafe { _mi_theap_default_raw() };
    if MI_THEAP_INITASNULL && theap.is_null() {
        __mi_theap_empty()
    } else {
        theap
    }
}

/// # Safety
///
/// Returns the current thread's cached thread heap: null or a heap when
/// `MI_THEAP_INITASNULL`, otherwise a heap or the empty sentinel. The caller
/// must treat the returned pointer as allocator-owned thread-local state.
#[inline]
pub(crate) unsafe fn _mi_theap_cached() -> *mut ThreadHeap {
    pal::tls_get::<{ ThreadSlot::THEAP_CACHED }>().cast()
}

/// # Safety
///
/// Must be called only after primitive TLS access is valid for the current
/// thread.
#[inline]
pub(crate) unsafe fn _mi_thread_is_initialized() -> bool {
    unsafe { crate::allocator::thread_heap::mi_theap_is_initialized(_mi_theap_default_raw()) }
}

/// # Safety
///
/// `heap` must be null or point to a heap object managed by this allocator.
#[inline]
pub(crate) unsafe fn _mi_heap_theap(heap: *const HeapMeta) -> Option<ThreadHeapPtr> {
    if !heap.is_null() {
        let theap = unsafe { _mi_theap_cached() };
        if !theap.is_null() && unsafe { crate::allocator::thread_heap::_mi_theap_heap(theap) } == heap.cast_mut() {
            return ThreadHeapPtr::new(theap);
        }
    }
    unsafe { _mi_heap_theap_get_or_init(heap) }
}

/// # Safety
///
/// `heap` must be null or point to a heap object managed by this allocator.
#[inline]
pub(crate) unsafe fn _mi_heap_theap_peek(heap: *const HeapMeta) -> *mut ThreadHeap {
    if !heap.is_null() {
        let theap = unsafe { _mi_theap_cached() };
        if !theap.is_null() && unsafe { crate::allocator::thread_heap::_mi_theap_heap(theap) } == heap.cast_mut() {
            return theap;
        }
    }
    unsafe { _mi_heap_theap_get_peek(heap) }
}

/// # Safety
///
/// `page` must point to a valid page object managed by this allocator.
#[inline]
pub(crate) unsafe fn _mi_page_associated_theap_peek(page: PagePtr) -> Option<ThreadHeapPtr> {
    let page = page.as_ptr();
    let heap = unsafe { (*page).heap };
    let theap = if heap.is_null() {
        mi_theap_main_tls_peek()
    } else {
        unsafe { _mi_heap_theap_peek(heap) }
    };
    crate::internal::mi_assert_internal!(
        theap.is_null()
            || crate::allocator::init::_mi_thread_id()
                == unsafe { (*ThreadHeap::tld_local(theap)).thread_id }
    );
    ThreadHeapPtr::new(theap)
}

#[inline]
pub(crate) fn mi_theap_main_tls_peek() -> *mut ThreadHeap {
    if pal::TLS_LAZY_COLD_SLOTS {
        // The default slot is cheaper than a lazy cold slot and usually holds
        // the main heap's thread heap already.
        // SAFETY: reads the current thread's default-heap slot.
        let default = unsafe { _mi_theap_default_raw() };
        if !default.is_null() {
            // SAFETY: the slot holds null, the static empty sentinel, or a live
            // current-thread heap whose header and heap pointer are valid.
            let heap = unsafe { crate::allocator::thread_heap::_mi_theap_heap(default) };
            if !heap.is_null() && crate::allocator::init::_mi_is_heap_main(heap) {
                return default;
            }
        }
    }
    pal::tls_get::<{ ThreadSlot::THEAP_MAIN }>().cast()
}

#[inline]
pub(crate) fn mi_theap_main_tls_set(theap: Option<ThreadHeapPtr>) {
    let theap = theap.map_or(ptr::null_mut(), ThreadHeapPtr::as_ptr);
    if pal::TLS_LAZY_COLD_SLOTS
        && !pal::tls_slot_exists::<{ ThreadSlot::THEAP_MAIN }>()
        // Nothing to clear, or `mi_theap_main_tls_peek` finds it in the
        // default slot: leave the cold slot uncreated.
        // SAFETY: reads the current thread's default-heap slot.
        && (theap.is_null() || ptr::eq(unsafe { _mi_theap_default_raw() }, theap))
    {
        return;
    }
    pal::tls_set::<{ ThreadSlot::THEAP_MAIN }>(theap.cast());
}

#[inline]
pub(super) fn current_thread_id() -> usize {
    let tid = pal::thread_id().get();
    crate::internal::mi_debug_assert!(tid > 1);
    crate::internal::mi_debug_assert!(tid != MI_THREADID_ABANDONED_MAPPED);
    crate::internal::mi_debug_assert_eq!(tid & 0x03, 0);
    tid
}

pub(super) unsafe fn theap_default_set(theap: *mut ThreadHeap) {
    let theap_old = unsafe { _mi_theap_default_raw() };
    crate::internal::mi_assert_internal!(!theap.is_null());
    crate::internal::mi_assert_internal!(
        unsafe { (*ThreadHeap::tld_local(theap)).thread_id } == 0
            || unsafe { (*ThreadHeap::tld_local(theap)).thread_id }
                == crate::allocator::init::_mi_thread_id()
    );
    let theap = unsafe { ThreadHeapPtr::new_unchecked(theap) };
    unsafe { theap_default_set_typed(theap, ThreadHeapPtr::new(theap_old)) };
}

unsafe fn theap_default_set_typed(theap_ptr: ThreadHeapPtr, theap_old: Option<ThreadHeapPtr>) {
    let theap_raw = theap_ptr.as_ptr();
    let new_heap = unsafe { crate::allocator::thread_heap::_mi_theap_heap(theap_raw) };
    pal::tls_set::<{ ThreadSlot::THEAP_DEFAULT }>(theap_raw.cast());

    if !new_heap.is_null() {
        // SAFETY: default thread-heap publication writes the validated local heap pointer into the selected TLS backend.
        unsafe {
            crate::pal::thread_exit_hook_arm(core::ptr::NonNull::new(theap_raw));
        };
        if crate::allocator::init::_mi_is_heap_main(new_heap) {
            mi_theap_main_tls_set(Some(theap_ptr));
        } else if let Some(theap_old) = theap_old {
            // Switching away from the main thread heap to another live default
            // heap requires saving the main thread heap in `THEAP_MAIN`. Do not
            // do this when clearing `THEAP_DEFAULT` to the empty sentinel on
            // thread teardown, or lazy-key backends allocate `THEAP_MAIN`
            // inside the exit destructor right before `theaps_done` clears it.
            let old_heap = unsafe { crate::allocator::thread_heap::_mi_theap_heap(theap_old.as_ptr()) };
            if !old_heap.is_null() && crate::allocator::init::_mi_is_heap_main(old_heap) {
                mi_theap_main_tls_set(Some(theap_old));
            }
        }
    }
}

pub(super) unsafe fn theap_cached_set(theap: *mut ThreadHeap) {
    let prev = unsafe { _mi_theap_cached() };
    // A slot that starts at the empty sentinel never holds null, so clearing
    // it stores the sentinel.
    let stored = if !theap.is_null() {
        theap
    } else if MI_THEAP_INITASNULL {
        ptr::null_mut()
    } else {
        __mi_theap_empty()
    };
    if ptr::eq(prev, stored) {
        return;
    }
    unsafe { theap_cached_set_typed(stored, ThreadHeapPtr::new(theap), ThreadHeapPtr::new(prev)) };
}

unsafe fn theap_cached_set_typed(
    stored: *mut ThreadHeap,
    theap: Option<ThreadHeapPtr>,
    prev: Option<ThreadHeapPtr>,
) {
    pal::tls_set::<{ ThreadSlot::THEAP_CACHED }>(stored.cast());

    // SAFETY: TLS now holds the new live thread-heap pointer before its AcqRel
    // increment. The caller retains the new heap's existing reference through
    // this point, and the old TLS reference remains live until decremented.
    // Preserve new incref before old decref; the latter is terminal, so `prev`
    // is not accessed afterward.
    unsafe {
        if let Some(theap) = theap {
            _mi_theap_incref_typed(theap);
        }
        if let Some(prev) = prev {
            mi_theap_decref_inline(prev);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression test: a cached empty sentinel (as on `INIT_AS_NULL = false`
    /// targets like Linux/FreeBSD) or a detached thread heap whose `.heap`
    /// pointer is null must never false-match `_mi_heap_theap_peek(null)`.
    #[test]
    fn cached_empty_theap_does_not_match_null_heap_lookup() {
        let prev_cached = pal::tls_get::<{ ThreadSlot::THEAP_CACHED }>();
        let prev_default = pal::tls_get::<{ ThreadSlot::THEAP_DEFAULT }>();
        let prev_main = pal::tls_get::<{ ThreadSlot::THEAP_MAIN }>();
        let empty = __mi_theap_empty();
        // Build a thread-private `ThreadHeap` pointing at `heap_main` directly
        // so `_mi_theap_main_safe`'s debug assertions pass without triggering
        // OS init (works on `hooks` and under Miri on every target).
        // SAFETY: `empty` is the static initialized sentinel.
        let local_main = unsafe { ptr::read(empty) };
        local_main.heap.store(
            crate::allocator::init::HEAP_MAIN.as_ptr(),
            core::sync::atomic::Ordering::Relaxed,
        );
        let expected_main = (&raw const local_main).cast_mut();
        // Simulate `INIT_AS_NULL = false`: `THEAP_CACHED` holds `_mi_theap_empty`
        // (non-null, with `.heap == null`) while `THEAP_MAIN` holds the thread's
        // main-heap entry.
        pal::tls_set::<{ ThreadSlot::THEAP_CACHED }>(empty.cast());
        pal::tls_set::<{ ThreadSlot::THEAP_DEFAULT }>(ptr::null_mut());
        pal::tls_set::<{ ThreadSlot::THEAP_MAIN }>(expected_main.cast());

        // SAFETY: `ptr::null()` asks for the main heap's thread heap;
        // `THEAP_MAIN` holds `local_main` so `_mi_theap_main_safe` returns it
        // directly without running OS init.
        let got = unsafe { _mi_heap_theap_peek(ptr::null()) };

        pal::tls_set::<{ ThreadSlot::THEAP_CACHED }>(prev_cached);
        pal::tls_set::<{ ThreadSlot::THEAP_DEFAULT }>(prev_default);
        pal::tls_set::<{ ThreadSlot::THEAP_MAIN }>(prev_main);

        assert_ne!(
            got, empty,
            "_mi_heap_theap_peek(null) must not return _mi_theap_empty from THEAP_CACHED"
        );
        assert_eq!(got, expected_main);
    }
}
