//! Thread identity and the calling thread's heap slots, on the PAL `Tls`
//! contract.

use core::ptr;

use crate::allocator::heap::{heap_get_or_init_theap, heap_peek_theap};
use crate::allocator::thread_heap::{theap_decref, theap_incref};
use crate::pal::{self, ThreadSlot};
use crate::types::{HeapMeta, THREADID_ABANDONED_MAPPED, ThreadHeap};
use crate::types::{PagePtr, ThreadHeapPtr};

/// Returns the stable address of the statically initialized empty thread-heap
/// sentinel. The raw pointer is non-owning and grants no dereference rights.
#[inline]
pub(crate) fn empty_theap() -> *mut ThreadHeap {
    pal::static_addr!(crate::allocator::init::THEAP_EMPTY).cast()
}

/// True if the thread-heap slots start null instead of at the empty-heap
/// sentinel, so readers of the raw slots must handle null.
const THEAP_INIT_AS_NULL: bool = pal::TLS_INIT_AS_NULL;

/// # Safety
///
/// Reads the current thread's raw default thread heap slot. The caller must
/// tolerate a null result. A nonnull value is allocator-published live
/// current-thread metadata or the static empty sentinel; both have a readable,
/// initialized TLD pointer/header while published. Reading fields that require
/// an initialized heap still requires validating that the value is not the
/// empty sentinel, and the raw result does not extend any metadata lifetime.
#[inline(always)]
unsafe fn default_theap_raw() -> *mut ThreadHeap {
    pal::tls_get::<{ ThreadSlot::THEAP_DEFAULT }>().cast()
}

/// # Safety
///
/// Returns the current thread's default thread heap or the empty sentinel. The
/// caller must treat the returned pointer as allocator-owned thread-local state.
#[inline]
pub(crate) unsafe fn default_theap() -> *mut ThreadHeap {
    let theap = unsafe { default_theap_raw() };
    if THEAP_INIT_AS_NULL && theap.is_null() {
        empty_theap()
    } else {
        theap
    }
}

/// # Safety
///
/// Returns the current thread's cached thread heap: null or a heap when
/// `THEAP_INIT_AS_NULL`, otherwise a heap or the empty sentinel. The caller
/// must treat the returned pointer as allocator-owned thread-local state.
#[inline]
pub(crate) unsafe fn cached_theap() -> *mut ThreadHeap {
    pal::tls_get::<{ ThreadSlot::THEAP_CACHED }>().cast()
}

/// # Safety
///
/// Must be called only after primitive TLS access is valid for the current
/// thread.
#[inline]
pub(crate) unsafe fn thread_is_initialized() -> bool {
    unsafe { crate::allocator::thread_heap::theap_is_initialized(default_theap_raw()) }
}

#[inline(always)]
unsafe fn cached_theap_for(heap: *const HeapMeta) -> Option<ThreadHeapPtr> {
    if !heap.is_null() {
        let theap = unsafe { cached_theap() };
        if !theap.is_null()
            && unsafe { crate::allocator::thread_heap::theap_heap(theap) } == heap.cast_mut()
        {
            return ThreadHeapPtr::new(theap);
        }
    }
    None
}

/// # Safety
///
/// `heap` must be null or point to a heap object managed by this allocator.
#[inline]
pub(crate) unsafe fn heap_theap(heap: *const HeapMeta) -> Option<ThreadHeapPtr> {
    if let Some(theap) = unsafe { cached_theap_for(heap) } {
        return Some(theap);
    }
    unsafe { heap_get_or_init_theap(heap) }
}

/// # Safety
///
/// `heap` must be null or point to a heap object managed by this allocator.
#[inline]
pub(crate) unsafe fn heap_theap_peek(heap: *const HeapMeta) -> *mut ThreadHeap {
    if let Some(theap) = unsafe { cached_theap_for(heap) } {
        return theap.as_ptr();
    }
    unsafe { heap_peek_theap(heap) }
}

/// # Safety
///
/// `page` must point to a valid page object managed by this allocator.
#[inline]
pub(crate) unsafe fn page_associated_theap_peek(page: PagePtr) -> Option<ThreadHeapPtr> {
    let page = page.as_ptr();
    let heap = unsafe { (*page).heap };
    let theap = if heap.is_null() {
        main_theap_tls_peek()
    } else {
        unsafe { heap_theap_peek(heap) }
    };
    crate::internal::alloc_debug_assert!(
        theap.is_null()
            || crate::allocator::init::current_thread_id()
                == unsafe { (*ThreadHeap::tld_local(theap)).thread_id }
    );
    ThreadHeapPtr::new(theap)
}

#[inline]
pub(crate) fn main_theap_tls_peek() -> *mut ThreadHeap {
    if pal::TLS_LAZY_COLD_SLOTS {
        // The default slot is cheaper than a lazy cold slot and usually holds
        // the main heap's thread heap already.
        // SAFETY: reads the current thread's default-heap slot.
        let default = unsafe { default_theap_raw() };
        if !default.is_null() {
            // SAFETY: the slot holds null, the static empty sentinel, or a live
            // current-thread heap whose header and heap pointer are valid.
            let heap = unsafe { crate::allocator::thread_heap::theap_heap(default) };
            if crate::allocator::init::is_heap_main(heap) {
                return default;
            }
        }
    }
    pal::tls_get::<{ ThreadSlot::THEAP_MAIN }>().cast()
}

#[inline]
pub(crate) fn main_theap_tls_set(theap: Option<ThreadHeapPtr>) {
    let theap = theap.map_or(ptr::null_mut(), ThreadHeapPtr::as_ptr);
    if pal::TLS_LAZY_COLD_SLOTS
        && !pal::tls_slot_exists::<{ ThreadSlot::THEAP_MAIN }>()
        // Nothing to clear, or `main_theap_tls_peek` finds it in the
        // default slot: leave the cold slot uncreated.
        // SAFETY: reads the current thread's default-heap slot.
        && (theap.is_null() || ptr::eq(unsafe { default_theap_raw() }, theap))
    {
        return;
    }
    pal::tls_set::<{ ThreadSlot::THEAP_MAIN }>(theap.cast());
}

#[inline]
pub(super) fn current_thread_id() -> usize {
    let tid = pal::thread_id().get();
    crate::internal::alloc_debug_assert!(tid > 1);
    crate::internal::alloc_debug_assert!(tid != THREADID_ABANDONED_MAPPED);
    crate::internal::alloc_debug_assert!(tid.trailing_zeros() >= 2);
    tid
}

pub(crate) unsafe fn theap_default_set(theap: *mut ThreadHeap) {
    let theap_old = ThreadHeapPtr::new(unsafe { default_theap_raw() });
    crate::internal::alloc_debug_assert!(!theap.is_null());
    crate::internal::alloc_debug_assert!(
        unsafe { (*ThreadHeap::tld_local(theap)).thread_id } == 0
            || unsafe { (*ThreadHeap::tld_local(theap)).thread_id }
                == crate::allocator::init::current_thread_id()
    );
    let theap_ptr = unsafe { ThreadHeapPtr::new_unchecked(theap) };
    let new_heap = unsafe { crate::allocator::thread_heap::theap_heap(theap) };
    pal::tls_set::<{ ThreadSlot::THEAP_DEFAULT }>(theap.cast());

    if !new_heap.is_null() {
        // SAFETY: default thread-heap publication writes the validated local heap pointer into the selected TLS backend.
        unsafe {
            crate::pal::thread_exit_hook_arm(Some(theap_ptr.as_non_null()));
        };
        if crate::allocator::init::is_heap_main(new_heap) {
            main_theap_tls_set(Some(theap_ptr));
        } else if let Some(theap_old) = theap_old {
            // Switching away from the main thread heap to another live default
            // heap requires saving the main thread heap in `THEAP_MAIN`. Do not
            // do this when clearing `THEAP_DEFAULT` to the empty sentinel on
            // thread teardown, or lazy-key backends allocate `THEAP_MAIN`
            // inside the exit destructor right before `theaps_done` clears it.
            let old_heap = unsafe { crate::allocator::thread_heap::theap_heap(theap_old.as_ptr()) };
            if crate::allocator::init::is_heap_main(old_heap) {
                main_theap_tls_set(Some(theap_old));
            }
        }
    }
}

#[inline(never)]
pub(crate) unsafe fn theap_cached_set(theap: *mut ThreadHeap) {
    let prev = unsafe { cached_theap() };
    // A slot that starts at the empty sentinel never holds null, so clearing
    // it stores the sentinel.
    let stored = if !theap.is_null() {
        theap
    } else if THEAP_INIT_AS_NULL {
        ptr::null_mut()
    } else {
        empty_theap()
    };
    if ptr::eq(prev, stored) {
        return;
    }
    pal::tls_set::<{ ThreadSlot::THEAP_CACHED }>(stored.cast());

    // SAFETY: TLS now holds the new live thread-heap pointer before its AcqRel
    // increment. The caller retains the new heap's existing reference through
    // this point, and the old TLS reference remains live until decremented.
    // Preserve new incref before old decref; the latter is terminal, so `prev`
    // is not accessed afterward.
    unsafe {
        if let Some(theap) = ThreadHeapPtr::new(theap) {
            theap_incref(theap);
        }
        if let Some(prev) = ThreadHeapPtr::new(prev) {
            theap_decref(prev);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression test: a cached empty sentinel (as on `INIT_AS_NULL = false`
    /// targets like Linux/FreeBSD) or a detached thread heap whose `.heap`
    /// pointer is null must never false-match `heap_theap_peek(null)`.
    #[test]
    fn cached_empty_theap_does_not_match_null_heap_lookup() {
        let prev_cached = pal::tls_get::<{ ThreadSlot::THEAP_CACHED }>();
        let prev_default = pal::tls_get::<{ ThreadSlot::THEAP_DEFAULT }>();
        let prev_main = pal::tls_get::<{ ThreadSlot::THEAP_MAIN }>();
        let empty = empty_theap();
        // Build a thread-private `ThreadHeap` pointing at `heap_main` directly
        // so `main_theap_safe`'s debug assertions pass without triggering
        // OS init (works on `hooks` and under Miri on every target).
        // SAFETY: `empty` is the static initialized sentinel.
        let local_main = unsafe { ptr::read(empty) };
        local_main.heap.store(
            crate::allocator::init::HEAP_MAIN.as_ptr(),
            core::sync::atomic::Ordering::Relaxed,
        );
        let expected_main = (&raw const local_main).cast_mut();
        // Simulate `INIT_AS_NULL = false`: `THEAP_CACHED` holds `empty_theap`
        // (non-null, with `.heap == null`) while `THEAP_MAIN` holds the thread's
        // main-heap entry.
        pal::tls_set::<{ ThreadSlot::THEAP_CACHED }>(empty.cast());
        pal::tls_set::<{ ThreadSlot::THEAP_DEFAULT }>(ptr::null_mut());
        pal::tls_set::<{ ThreadSlot::THEAP_MAIN }>(expected_main.cast());

        // SAFETY: `ptr::null()` asks for the main heap's thread heap;
        // `THEAP_MAIN` holds `local_main` so `main_theap_safe` returns it
        // directly without running OS init.
        let got = unsafe { heap_theap_peek(ptr::null()) };

        pal::tls_set::<{ ThreadSlot::THEAP_CACHED }>(prev_cached);
        pal::tls_set::<{ ThreadSlot::THEAP_DEFAULT }>(prev_default);
        pal::tls_set::<{ ThreadSlot::THEAP_MAIN }>(prev_main);

        assert_ne!(
            got, empty,
            "heap_theap_peek(null) must not return empty_theap from THEAP_CACHED"
        );
        assert_eq!(got, expected_main);
    }
}
