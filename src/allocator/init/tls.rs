//! Thread identity and the calling thread's heap slots, on the PAL `Tls`
//! contract.

use core::ptr;

use crate::allocator::config::THREADID_ABANDONED_MAPPED;
use crate::allocator::heap::{HeapPtr, HeapRef};
use crate::allocator::page::{PagePtr, ThreadId};
use crate::allocator::thread_heap::{ThreadHeap, ThreadHeapPtr};
use crate::internal::alloc_debug_assert;
use crate::pal::{self, Pal, ThreadSlot, Threads as _, Tls as _};

/// Returns the stable address of the statically initialized empty thread-heap
/// sentinel. The pointer is non-owning and grants no dereference rights.
#[inline]
pub(crate) fn empty_theap() -> ThreadHeapPtr {
    let ptr = pal::static_addr!(super::THEAP_EMPTY).cast();
    // SAFETY: `THEAP_EMPTY` is a live `'static` sentinel with a non-null address.
    unsafe { ThreadHeapPtr::new_unchecked(ptr) }
}

/// The calling thread's validated id; see [`Tls::thread_id`].
#[inline(always)]
pub(crate) fn thread_id<P: Pal>() -> ThreadId {
    // SAFETY: `Tls::thread_id` upholds `Pal` obligation 2 (> 1, low 2 bits 0).
    unsafe { ThreadId::new_unchecked(P::Tls::thread_id().get()) }
}

/// # Safety
///
/// Reads the current thread's raw default thread heap slot. The caller must
/// tolerate a null result. A nonnull value is allocator-published live
/// current-thread metadata or the static empty sentinel; both have a readable,
/// initialized TLD pointer/header while published. Reading fields that require
/// an initialized heap still requires validating that the value is not the
/// empty sentinel, and the raw result does not extend any metadata lifetime.
#[inline(always)]
unsafe fn default_theap_raw<P: Pal>() -> *mut ThreadHeap {
    P::Tls::get::<{ ThreadSlot::THEAP_DEFAULT }>().cast()
}

/// # Safety
///
/// Returns the current thread's default thread heap or the empty sentinel. The
/// caller must treat the returned pointer as allocator-owned thread-local state.
#[inline]
pub(crate) unsafe fn default_theap<P: Pal>() -> ThreadHeapPtr {
    let theap = unsafe { default_theap_raw::<P>() };
    if P::Tls::INIT_AS_NULL {
        ThreadHeapPtr::new(theap).unwrap_or_else(empty_theap)
    } else {
        // SAFETY: when `INIT_AS_NULL` is false, `THEAP_DEFAULT` starts at
        // `THEAP_EMPTY` and never holds null.
        unsafe { ThreadHeapPtr::new_unchecked(theap) }
    }
}

/// # Safety
///
/// Returns the current thread's cached thread heap: `None` or a heap when
/// `INIT_AS_NULL`, otherwise a heap or the empty sentinel. The caller
/// must treat the returned pointer as allocator-owned thread-local state.
#[inline]
unsafe fn cached_theap<P: Pal>() -> Option<ThreadHeapPtr> {
    ThreadHeapPtr::new(P::Tls::get::<{ ThreadSlot::THEAP_CACHED }>().cast())
}

/// # Safety
///
/// Must be called only after primitive TLS access is valid for the current
/// thread.
#[inline]
pub(crate) unsafe fn thread_is_initialized<P: Pal>() -> bool {
    ThreadHeapPtr::new(unsafe { default_theap_raw::<P>() })
        .is_some_and(|theap| unsafe { theap.as_ref().is_initialized() })
}

impl HeapRef<'_> {
    #[inline(always)]
    fn cached_theap<P: Pal>(self) -> Option<ThreadHeapPtr> {
        // SAFETY: the cached thread heap, if any, is the calling thread's and live.
        let theap = unsafe { cached_theap::<P>() }?;
        (unsafe { theap.as_ref().heap() } == Some(self.ptr())).then_some(theap)
    }

    /// The calling thread's thread heap for this heap, created on first use.
    #[inline]
    pub(crate) fn theap<P: Pal>(self) -> Option<ThreadHeapPtr> {
        if let Some(theap) = self.cached_theap::<P>() {
            return Some(theap);
        }
        self.get_or_init_theap::<P>()
    }

    /// The calling thread's thread heap for this heap, if it has one.
    #[inline]
    pub(crate) fn theap_peek<P: Pal>(self) -> Option<ThreadHeapPtr> {
        if let Some(theap) = self.cached_theap::<P>() {
            return Some(theap);
        }
        self.peek_theap::<P>()
    }
}

impl PagePtr {
    /// # Safety
    ///
    /// `self` must point to a valid page object managed by this allocator.
    #[inline]
    pub(crate) unsafe fn associated_theap_peek<P: Pal>(self) -> Option<ThreadHeapPtr> {
        let theap = match unsafe { self.as_live().explicit_heap() } {
            None => main_theap_tls_peek::<P>(),
            // SAFETY: a valid page's heap is live.
            Some(heap) => unsafe { HeapRef::new_unchecked(heap) }.theap_peek::<P>(),
        };
        alloc_debug_assert!(theap.is_none_or(|theap| {
            current_thread_id::<P>() == unsafe { theap.as_ref().tld_local().as_ref() }.thread_id()
        }));
        theap
    }
}

#[inline]
pub(crate) fn main_theap_tls_peek<P: Pal>() -> Option<ThreadHeapPtr> {
    if P::Tls::LAZY_COLD_SLOTS {
        // The default slot is cheaper than a lazy cold slot and usually holds
        // the main heap's thread heap already.
        // SAFETY: reads the current thread's default-heap slot.
        if let Some(default) = ThreadHeapPtr::new(unsafe { default_theap_raw::<P>() }) {
            // SAFETY: the slot holds null, the static empty sentinel, or a live
            // current-thread heap whose header and heap pointer are valid.
            if unsafe { default.as_ref().heap() }.is_some_and(HeapPtr::is_main) {
                return Some(default);
            }
        }
    }
    ThreadHeapPtr::new(P::Tls::get::<{ ThreadSlot::THEAP_MAIN }>().cast())
}

#[inline]
pub(crate) fn main_theap_tls_set<P: Pal>(theap: Option<ThreadHeapPtr>) {
    let theap = theap.map_or(ptr::null_mut(), ThreadHeapPtr::as_ptr);
    if P::Tls::LAZY_COLD_SLOTS
        && !P::Tls::slot_exists::<{ ThreadSlot::THEAP_MAIN }>()
        // Nothing to clear, or `main_theap_tls_peek` finds it in the
        // default slot: leave the cold slot uncreated.
        // SAFETY: reads the current thread's default-heap slot.
        && (theap.is_null() || ptr::eq(unsafe { default_theap_raw::<P>() }, theap))
    {
        return;
    }
    P::Tls::set::<{ ThreadSlot::THEAP_MAIN }>(theap.cast());
}

#[inline]
pub(super) fn current_thread_id<P: Pal>() -> usize {
    let tid = P::Tls::thread_id().get();
    alloc_debug_assert!(tid > 1);
    alloc_debug_assert!(tid != THREADID_ABANDONED_MAPPED);
    alloc_debug_assert!(tid.trailing_zeros() >= 2);
    tid
}

impl ThreadHeapPtr {
    pub(crate) unsafe fn set_as_default<P: Pal>(self) {
        let theap_old = ThreadHeapPtr::new(unsafe { default_theap_raw::<P>() });
        alloc_debug_assert!(
            unsafe { self.as_ref().tld_local().as_ref() }.thread_id() == 0
                || unsafe { self.as_ref().tld_local().as_ref() }.thread_id()
                    == current_thread_id::<P>()
        );
        let new_heap = unsafe { self.as_ref().heap() };
        P::Tls::set::<{ ThreadSlot::THEAP_DEFAULT }>(self.as_ptr().cast());

        if let Some(new_heap) = new_heap {
            // SAFETY: default thread-heap publication writes the validated local heap pointer into the selected TLS backend.
            unsafe {
                P::Threads::exit_hook_arm(Some(self.as_non_null().cast()));
            };
            if new_heap.is_main() {
                main_theap_tls_set::<P>(Some(self));
            } else if let Some(theap_old) = theap_old {
                // Switching away from the main thread heap to another live default
                // heap requires saving the main thread heap in `THEAP_MAIN`. Do not
                // do this when clearing `THEAP_DEFAULT` to the empty sentinel on
                // thread teardown, or lazy-key backends allocate `THEAP_MAIN`
                // inside the exit destructor right before `theaps_done` clears it.
                if unsafe { theap_old.as_ref().heap() }.is_some_and(HeapPtr::is_main) {
                    main_theap_tls_set::<P>(Some(theap_old));
                }
            }
        }
    }
}

#[inline(never)]
pub(crate) unsafe fn theap_cached_set<P: Pal>(theap: Option<ThreadHeapPtr>) {
    let prev = unsafe { cached_theap::<P>() };
    // A slot that starts at the empty sentinel never holds null, so clearing
    // it stores the sentinel.
    let stored = theap.or_else(|| (!P::Tls::INIT_AS_NULL).then(empty_theap));
    if prev == stored {
        return;
    }
    P::Tls::set::<{ ThreadSlot::THEAP_CACHED }>(
        stored.map_or(ptr::null_mut(), ThreadHeapPtr::as_ptr).cast(),
    );

    // SAFETY: TLS now holds the new live thread-heap pointer before its AcqRel
    // increment. The caller retains the new heap's existing reference through
    // this point, and the old TLS reference remains live until decremented.
    // Preserve new incref before old decref; the latter is terminal, so `prev`
    // is not accessed afterward.
    unsafe {
        if let Some(theap) = theap {
            theap.incref();
        }
        if let Some(prev) = prev {
            prev.decref::<P>();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pal::ActivePal as P;

    /// Regression test: a cached empty sentinel (as on `INIT_AS_NULL = false`
    /// targets like Linux/FreeBSD) or a detached thread heap whose `.heap`
    /// pointer is null must never false-match `HeapPtr::peek_theap`.
    #[test]
    fn cached_empty_theap_does_not_match_heap_lookup() {
        let prev_cached = <P as Pal>::Tls::get::<{ ThreadSlot::THEAP_CACHED }>();
        let prev_default = <P as Pal>::Tls::get::<{ ThreadSlot::THEAP_DEFAULT }>();
        let prev_main = <P as Pal>::Tls::get::<{ ThreadSlot::THEAP_MAIN }>();
        let empty = empty_theap();
        let main_heap = unsafe { HeapPtr::new_unchecked(super::super::HEAP_MAIN.as_ptr()) };
        // Build a thread-private `ThreadHeap` pointing at `heap_main` directly
        // so `main_theap_safe`'s debug assertions pass without triggering
        // OS init (works on `hooks` and under Miri on every target).
        // SAFETY: `empty` is the static initialized sentinel.
        let mut local_main = unsafe { ptr::read(empty.as_ptr()) };
        let expected_main = unsafe { ThreadHeapPtr::new_unchecked(&raw mut local_main) };
        unsafe { expected_main.as_ref().set_heap(Some(main_heap)) };
        // Simulate `INIT_AS_NULL = false`: `THEAP_CACHED` holds `empty_theap`
        // (non-null, with `.heap == null`) while `THEAP_MAIN` holds the thread's
        // main-heap entry.
        <P as Pal>::Tls::set::<{ ThreadSlot::THEAP_CACHED }>(empty.as_ptr().cast());
        <P as Pal>::Tls::set::<{ ThreadSlot::THEAP_DEFAULT }>(ptr::null_mut());
        <P as Pal>::Tls::set::<{ ThreadSlot::THEAP_MAIN }>(expected_main.as_ptr().cast());

        // SAFETY: `main_heap` asks for the main heap's thread heap;
        // `THEAP_MAIN` holds `local_main` so `main_theap_safe` returns it
        // directly without running OS init.
        let got = unsafe { HeapRef::new_unchecked(main_heap) }.theap_peek::<P>();

        <P as Pal>::Tls::set::<{ ThreadSlot::THEAP_CACHED }>(prev_cached);
        <P as Pal>::Tls::set::<{ ThreadSlot::THEAP_DEFAULT }>(prev_default);
        <P as Pal>::Tls::set::<{ ThreadSlot::THEAP_MAIN }>(prev_main);

        assert_ne!(
            got,
            Some(empty),
            "HeapPtr::peek_theap(main_heap) must not return empty_theap from THEAP_CACHED"
        );
        assert_eq!(got, Some(expected_main));
    }
}
