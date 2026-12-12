//! Thread identity and the calling thread's heap slots, on the PAL `Tls`
//! contract.

use core::ptr;

use crate::allocator::heap::{_mi_heap_theap_get_or_init, _mi_heap_theap_get_peek};
use crate::allocator::thread_heap::{_mi_theap_incref_typed, mi_theap_decref_inline};
use crate::pal::{self, ThreadSlot};
use crate::types::{MI_THREADID_ABANDONED_MAPPED, mi_heap_t, mi_theap_t, mi_threadid_t};
use crate::types::{PagePtr, ThreadHeapLocal, ThreadHeapPtr, ThreadId};

/// Returns the stable address of the statically initialized empty thread-heap
/// sentinel. The raw pointer is non-owning and grants no dereference rights.
#[inline]
pub fn __mi_theap_empty() -> *mut mi_theap_t {
    pal::static_addr!(crate::allocator::init::_mi_theap_empty).cast()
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
pub unsafe fn _mi_theap_default_raw() -> *mut mi_theap_t {
    pal::tls_get::<{ ThreadSlot::THEAP_DEFAULT }>().cast()
}

/// # Safety
///
/// Returns the current thread's default thread heap or the empty sentinel. The
/// caller must treat the returned pointer as allocator-owned thread-local state.
#[inline]
pub unsafe fn _mi_theap_default() -> *mut mi_theap_t {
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
pub unsafe fn _mi_theap_cached() -> *mut mi_theap_t {
    pal::tls_get::<{ ThreadSlot::THEAP_CACHED }>().cast()
}

/// # Safety
///
/// Must be called only after primitive TLS access is valid for the current
/// thread.
#[inline]
pub unsafe fn _mi_thread_is_initialized() -> bool {
    let theap = unsafe { _mi_theap_default() };
    !theap.is_null() && unsafe { crate::internal::mi_theap_is_initialized(theap) }
}

/// # Safety
///
/// `heap` must be null or point to a heap object managed by this allocator.
#[inline]
pub unsafe fn _mi_heap_theap(heap: *const mi_heap_t) -> *mut mi_theap_t {
    let theap = unsafe { _mi_theap_cached() };
    if !theap.is_null() && unsafe { crate::internal::_mi_theap_heap(theap) } == heap.cast_mut() {
        return theap;
    }
    unsafe { _mi_heap_theap_get_or_init(heap) }
}

/// # Safety
///
/// `heap` must be null or point to a heap object managed by this allocator.
#[inline]
pub unsafe fn _mi_heap_theap_peek(heap: *const mi_heap_t) -> *mut mi_theap_t {
    let theap = unsafe { _mi_theap_cached() };
    if !theap.is_null() && unsafe { crate::internal::_mi_theap_heap(theap) } == heap.cast_mut() {
        return theap;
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
            || crate::allocator::init::_mi_thread_id() == unsafe { (*(*theap).tld).thread_id }
    );
    ThreadHeapPtr::new(theap)
}

#[inline]
pub(crate) fn mi_theap_main_tls_peek() -> *mut mi_theap_t {
    if pal::TLS_LAZY_COLD_SLOTS {
        // The default slot is cheaper than a lazy cold slot and usually holds
        // the main heap's thread heap already.
        // SAFETY: reads the current thread's default-heap slot.
        let default = unsafe { _mi_theap_default_raw() };
        if !default.is_null()
            // SAFETY: the slot holds null, the static empty sentinel, or a live
            // current-thread heap whose header and heap pointer are valid.
            && unsafe { crate::internal::mi_theap_is_initialized(default) }
            && unsafe {
                crate::allocator::init::_mi_is_heap_main(crate::internal::_mi_theap_heap(default))
            }
        {
            return default;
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
pub(super) fn current_thread_id() -> mi_threadid_t {
    let tid = pal::_mi_prim_thread_id();
    crate::internal::mi_debug_assert!(tid > 1);
    crate::internal::mi_debug_assert!(tid != MI_THREADID_ABANDONED_MAPPED);
    crate::internal::mi_debug_assert_eq!(tid & 0x03, 0);
    tid
}

pub(super) unsafe fn theap_default_set(theap: *mut mi_theap_t) {
    let theap_old = unsafe { _mi_theap_default() };
    crate::internal::mi_assert_internal!(!theap.is_null());
    crate::internal::mi_assert_internal!(
        unsafe { (*(*theap).tld).thread_id } == 0
            || unsafe { (*(*theap).tld).thread_id } == crate::allocator::init::_mi_thread_id()
    );
    let theap = unsafe { ThreadHeapPtr::new_unchecked(theap) };
    let current = unsafe { ThreadId::new_unchecked(pal::_mi_prim_thread_id()) };
    let theap = match unsafe { theap.try_local(current) } {
        Ok(theap) => theap,
        Err(theap) => unsafe { ThreadHeapLocal::new_unchecked(theap) },
    };

    unsafe { theap_default_set_typed(theap, ThreadHeapPtr::new(theap_old)) };
}

unsafe fn theap_default_set_typed(theap: ThreadHeapLocal, theap_old: Option<ThreadHeapPtr>) {
    let theap_ptr = theap.ptr();
    let theap_raw = theap_ptr.as_ptr();
    pal::tls_set::<{ ThreadSlot::THEAP_DEFAULT }>(theap_raw.cast());

    if unsafe { crate::internal::mi_theap_is_initialized(theap_raw) } {
        // SAFETY: default thread-heap publication writes the validated local heap pointer into the selected TLS backend.
        unsafe { crate::prim::_mi_prim_thread_associate_default_theap(theap_raw) };
        if unsafe {
            crate::allocator::init::_mi_is_heap_main(crate::internal::_mi_theap_heap(theap_raw))
        } {
            mi_theap_main_tls_set(Some(theap_ptr));
        }
    }

    if let Some(theap_old) = theap_old {
        let theap_old = theap_old.as_ptr();
        if unsafe { crate::internal::mi_theap_is_initialized(theap_old) }
            && unsafe {
                crate::allocator::init::_mi_is_heap_main(crate::internal::_mi_theap_heap(theap_old))
            }
        {
            mi_theap_main_tls_set(ThreadHeapPtr::new(theap_old));
        }
    }
}

pub(super) unsafe fn theap_cached_set(theap: *mut mi_theap_t) {
    let prev = unsafe { _mi_theap_cached() };
    if ptr::eq(prev, theap) {
        return;
    }
    let theap = ThreadHeapPtr::new(theap).map(|theap| {
        let current = unsafe { ThreadId::new_unchecked(pal::_mi_prim_thread_id()) };
        match unsafe { theap.try_local(current) } {
            Ok(theap) => theap,
            Err(theap) => unsafe { ThreadHeapLocal::new_unchecked(theap) },
        }
    });

    unsafe { theap_cached_set_typed(theap, ThreadHeapPtr::new(prev)) };
}

unsafe fn theap_cached_set_typed(theap: Option<ThreadHeapLocal>, prev: Option<ThreadHeapPtr>) {
    let theap_ptr = theap.map(ThreadHeapLocal::ptr);
    // A slot that starts at the empty sentinel never holds null, so clearing
    // it stores the sentinel.
    let stored = match theap_ptr {
        Some(theap) => theap.as_ptr(),
        None if MI_THEAP_INITASNULL => ptr::null_mut(),
        None => __mi_theap_empty(),
    };
    pal::tls_set::<{ ThreadSlot::THEAP_CACHED }>(stored.cast());

    // SAFETY: TLS now holds the new live thread-heap pointer before its AcqRel
    // increment. The caller retains the new heap's existing reference through
    // this point, and the old TLS reference remains live until decremented.
    // Preserve new incref before old decref; the latter is terminal, so `prev`
    // is not accessed afterward.
    unsafe {
        if let Some(theap) = theap_ptr {
            _mi_theap_incref_typed(theap);
        }
        if let Some(prev) = prev {
            mi_theap_decref_inline(prev);
        }
    }
}
