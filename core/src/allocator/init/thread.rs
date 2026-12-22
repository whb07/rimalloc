//! Per-thread heap initialization and teardown lifecycle.

use core::mem::size_of;
use core::ptr;
use core::sync::atomic::Ordering;

#[cfg(feature = "guarded")]
use crate::allocator::alloc::GuardedSampler;
use crate::allocator::arena::meta;
use crate::allocator::options::{self, error_message};
use crate::allocator::page::PROCESS_MULTI_THREADED;
use crate::allocator::scalar::DiagnosticError;
use crate::allocator::thread_heap::{ThreadHeap, ThreadHeapPtr, Tld, TldPtr, create_theap};
use crate::allocator::thread_local;
use crate::internal::alloc_debug_assert;
use crate::pal::{Pal, Threads as _, Tls as _};

use super::{
    MAIN_THREAD_ID, THEAP_MAIN, TLD_MAIN, default_theap, empty_theap, heap_main, heap_main_stats,
    init_main_heap, is_main_thread_fast, main_theap_tls_peek, main_theap_tls_set, theap_cached_set,
    thread_is_initialized,
};

/// # Safety
///
/// A nonnull `theap` must identify live initialized thread-heap metadata for
/// the current thread, with its TLD, subprocess, heap lists, pages, and backing
/// satisfying `done_typed` for the complete teardown. Null requests teardown of
/// the current thread's published default heap. No incompatible concurrent
/// attach, relink, teardown, or non-refcounted metadata access is permitted.
pub unsafe fn done<P: Pal>(theap: *mut ThreadHeap) {
    let default_theap = ThreadHeapPtr::new(theap)
        .or_else(main_theap_tls_peek::<P>)
        .unwrap_or_else(|| {
            let theap = unsafe { default_theap::<P>() };
            // A thread that is already released has the empty sentinel here.
            alloc_debug_assert!(
                !unsafe { theap.as_ref().is_initialized() } || unsafe { theap.is_main() }
            );
            theap
        });
    unsafe { done_typed::<P>(default_theap) };
}

/// # Safety
///
/// `default_theap` must remain live and initialized through state and locality
/// validation. If it belongs to the current thread, its TLD, subprocess, heap
/// lists, pages, and backing must remain live and satisfy `theaps_done`; this
/// call exclusively owns current-thread teardown. Registered collection,
/// arena, tracking, and diagnostic callbacks and opaque arguments must remain
/// valid for synchronous invocation, tolerate compatible allocator reentry,
/// preserve the teardown topology, and must not unwind.
unsafe fn done_typed<P: Pal>(default_theap: ThreadHeapPtr) {
    let scope = crate::allocator::thread_heap::ThreadScope::new();
    let current = super::tls::thread_id::<P>();
    let Ok(default_theap) = (unsafe { default_theap.try_local(&scope, current) }) else {
        return;
    };
    thread_local::thread_done::<P>();

    // The raw handle, not the proof's reference: this function frees the TLD.
    // SAFETY: a local thread heap's TLD is set until teardown, below.
    let tld_ptr = unsafe { default_theap.tld_local() };
    heap_main_stats::<P>().threads.decrease(1);

    // SAFETY: the TLD is live until this function frees it at the end.
    if unsafe { tld_ptr.as_ref() }.thread_id() != current.get() {
        return;
    }

    // SAFETY: the current-thread validation above establishes the complete TLD
    // teardown contract, including exclusive list mutation and callback rules.
    unsafe { tld_ptr.theaps_done::<P>() };
    tld_ptr.free::<P>();
}

impl ThreadHeapPtr {
    /// Initialize guarded configuration for a current-thread heap.
    ///
    /// # Safety
    /// `self` must remain live initialized allocator metadata with stable heap/TLD
    /// ownership through the locality probe when `guarded` is enabled. A current-thread
    /// heap's guarded fields and random state must be exclusively mutable. Allocator option
    /// storage and any registered diagnostic callback plus opaque argument must remain valid;
    /// callback unwind and incompatible reentry, concurrent local allocation/configuration, and
    /// teardown are excluded. Concurrent atomic option updates and protocol
    /// remote-free publication remain permitted. Without `guarded`, the pointer is
    /// not accessed.
    #[inline(never)]
    pub(crate) unsafe fn init_guarded<P: Pal>(self) {
        #[cfg(feature = "guarded")]
        {
            let scope = crate::allocator::thread_heap::ThreadScope::new();
            // SAFETY: the caller keeps this heap and stable TLD ownership metadata
            // live through the probe; the primitive supplies the executing thread's
            // valid allocator thread ID.
            let theap = unsafe {
                let current = super::tls::thread_id::<P>();
                let Ok(theap) = self.try_local(&scope, current) else {
                    return;
                };
                theap
            };

            let sample_rate = options::guarded_sample_rate::<P>();
            let mut sample_count = sample_rate;
            if sample_rate > 1 {
                let seed =
                    options::guarded_sample_seed::<P>().unwrap_or_else(|| theap.random_next());
                sample_count = (seed % sample_rate) + 1;
            }
            let (size_min, size_max) = options::guarded_size_range::<P>();
            let sampler =
                GuardedSampler::from_clamped(size_min, size_max, sample_rate, sample_count);
            // SAFETY: the successful locality probe and caller contract keep the
            // heap live and its guarded sampler exclusively mutable.
            unsafe { *theap.guarded_ptr() = sampler };
        }
        #[cfg(not(feature = "guarded"))]
        {
            let _ = (self, core::marker::PhantomData::<P>);
        }
    }

    /// Initialize allocation policy fields for a current-thread heap.
    ///
    /// # Safety
    /// `self` must remain live initialized allocator metadata with stable heap/TLD
    /// ownership through the locality probe. If it belongs to the current thread,
    /// its policy fields must be exclusively mutable; allocator option storage and
    /// any registered diagnostic callback plus opaque argument must remain valid.
    /// Callback unwind and incompatible reentry, concurrent local
    /// allocation/configuration, and teardown are excluded. Concurrent atomic
    /// option updates and protocol remote-free publication remain permitted.
    #[inline(never)]
    pub(crate) unsafe fn init_options<P: Pal>(self) {
        let scope = crate::allocator::thread_heap::ThreadScope::new();
        // SAFETY: the caller keeps the heap and stable TLD ownership metadata live.
        // Successful locality classification grants exclusive policy-field mutation.
        unsafe {
            let current = super::tls::thread_id::<P>();
            let Ok(theap) = self.try_local(&scope, current) else {
                return;
            };
            let theap = theap.ptr();
            let policy = options::thread_heap_policy::<P>();
            theap
                .as_ref()
                .set_allow_page_abandon(policy.allow_page_abandon());
            theap
                .as_ref()
                .set_page_full_retain(policy.page_full_retain());
        }
    }
}

pub(super) fn tld_main_init<P: Pal>() {
    // SAFETY: called strictly once inside `HEAP_MAIN_INIT` before any reader
    // observes `MAIN_THREAD_ID != 0`.
    let tid = P::Tls::thread_id().get();
    unsafe { (*TLD_MAIN.as_ptr()).set_thread_id(tid) };
    MAIN_THREAD_ID.store(tid, Ordering::Release);
}

pub(super) fn theap_main_init<P: Pal>() {
    // SAFETY: called strictly once inside `HEAP_MAIN_INIT` before publication.
    unsafe {
        let theap_ptr = ThreadHeapPtr::new_unchecked(THEAP_MAIN.as_ptr());
        theap_ptr.init_random_fresh::<P>();
        theap_ptr.init_options::<P>();
        theap_ptr.init_guarded::<P>();
    }
}

#[inline(always)]
fn tld_alloc_non_main<P: Pal>() -> Option<TldPtr> {
    // SAFETY: `subproc_main` is the non-null process-lifetime static subprocess,
    // and `meta::zalloc` allocates a fresh zeroed TLD block.
    unsafe {
        let main_subproc = super::subproc::current();
        let Some(alloc) = meta::zalloc::<P>(size_of::<Tld>()) else {
            error_message::<P>(
                DiagnosticError::OutOfMemory,
                format_args!("unable to allocate memory for thread local data\n"),
            );
            return None;
        };
        let tld = alloc.ptr.as_ptr().cast::<Tld>();
        let thread_seq = main_subproc
            .thread_total_count_cell()
            .fetch_add(1, Ordering::Relaxed);
        ptr::write(
            tld,
            Tld::new_for_thread::<P>(thread_seq, main_subproc, alloc.memid),
        );
        PROCESS_MULTI_THREADED.store(true, Ordering::Relaxed);
        Some(TldPtr::new_unchecked(tld))
    }
}

impl TldPtr {
    #[inline(never)]
    fn free<P: Pal>(self) {
        // SAFETY: `self` must point to a valid local `Tld`.
        unsafe {
            if !ptr::eq(self.as_ptr(), TLD_MAIN.as_ptr()) {
                let memid = self.as_ref().memid();
                meta::free::<P>(self.as_ptr().cast::<u8>(), size_of::<Tld>(), memid);
            }
        }
    }

    /// # Safety
    ///
    /// `self` must identify live, initialized TLD metadata owned by the current
    /// thread, and the caller must exclusively own its teardown. Its initialized
    /// thread-heap lock and list must remain valid; every linked heap must belong to
    /// this TLD and remain live with stable list links, pages, page backing, heap
    /// association, refcount, and MemId until its terminal free attempt. No
    /// concurrent heap attach, list relink, teardown, or non-refcounted metadata
    /// access is permitted; allocator-protocol remote publication and existing
    /// refcount holders may delay deletion. The TLD's subprocess and atomic stats
    /// must remain live through every retry. Registered collection, release, arena,
    /// tracking, and diagnostic callbacks and opaque arguments must remain valid
    /// for synchronous invocation, tolerate compatible allocator reentry without
    /// mutating this teardown topology, and must not unwind. A successfully freed
    /// heap must not be accessed again.
    unsafe fn theaps_done<P: Pal>(self) {
        let empty = empty_theap();
        // SAFETY: `empty` is the allocator's live uninitialized sentinel, and this
        // current-thread teardown exclusively owns these TLS publications. Clear
        // the destructor association before releasing metadata: publishing the
        // empty sentinel alone leaves the old pthread/FLS value registered.
        unsafe {
            P::Threads::exit_hook_arm(None);
            empty.set_as_default::<P>();
            theap_cached_set::<P>(None);
            main_theap_tls_set::<P>(None);
        }

        // SAFETY: the caller keeps the initialized TLD, its subprocess association,
        // and its linked thread heaps live for exclusive thread teardown.
        unsafe { self.abandon_and_drain_theaps::<P>() };

        // SAFETY: teardown published the empty sentinel before releasing heaps and
        // no later phase changes the current thread's default TLS entry.
        alloc_debug_assert!(unsafe { default_theap::<P>() } == empty);
        // SAFETY: `empty` is the allocator's live sentinel and its initialized-state
        // probe is valid after all thread heaps have been removed.
        alloc_debug_assert!(!unsafe { empty.as_ref().is_initialized() });
    }
}

/// Return the allocator-managed default thread heap for the current thread,
/// initializing its thread-local state when necessary. On initialization
/// failure, the static empty sentinel is returned.
#[inline(never)]
pub fn default_safe<P: Pal>() -> ThreadHeapPtr {
    // SAFETY: the bootstrap TLS lookup tolerates unset dynamic keys/slots and
    // normalizes a null current-thread value to the static empty sentinel; any
    // nonnull TLS value is allocator-owned current-thread metadata.
    let theap = unsafe { default_theap::<P>() };
    // SAFETY: the allocator-owned TLS value is a static sentinel or live
    // current-thread heap whose heap-pointer field is readable for this probe.
    if unsafe { theap.as_ref().is_initialized() } {
        return theap;
    }
    // Initialize this thread before repeating the allocator-owned TLS lookup.
    super::thread_init::<P>();
    // SAFETY: initialization either published this thread's live default heap
    // or left the static empty sentinel when no heap could be provided; the
    // lookup reads only that current-thread slot.
    let theap = unsafe { default_theap::<P>() };
    // SAFETY: the post-initialization TLS value is either the live current-thread
    // default heap or the static empty sentinel, and its heap-pointer field is
    // readable for this assertion.
    alloc_debug_assert!(
        unsafe { theap.as_ref().is_initialized() } || theap == super::empty_theap()
    );
    theap
}

/// Return the current thread's theap associated with the main heap, initializing
/// and caching its TLS association when necessary. On initialization failure,
/// the static empty sentinel is returned.
#[inline(never)]
pub fn main_safe<P: Pal>() -> ThreadHeapPtr {
    if let Some(theap) = main_theap_tls_peek::<P>() {
        alloc_debug_assert!(unsafe { theap.is_main() });
        return theap;
    }
    // Initialize this thread before reading and caching its main-heap TLS
    // association.
    super::thread_init::<P>();
    // SAFETY: initialization published a static sentinel or live current-
    // thread default heap through the allocator-owned TLS slot.
    let theap = unsafe { default_theap::<P>() };
    // SAFETY: the allocator-owned TLS value remains live while its
    // initialized heap pointer and process-main identity are inspected.
    if unsafe { theap.is_main() } {
        main_theap_tls_set::<P>(Some(theap));
    }
    alloc_debug_assert!(unsafe { theap.is_main() } || theap == super::empty_theap());
    theap
}

#[inline(always)]
pub(super) fn init_default<P: Pal>() -> Option<ThreadHeapPtr> {
    // SAFETY: `process_init_inner` reaches this point after establishing the
    // primitive and allocator TLS scaffolding, while `init` first completes
    // process initialization. Both are the current thread's initialization
    // epoch; the lookup returns live local metadata or the static empty sentinel.
    let theap = unsafe { default_theap::<P>() };
    // SAFETY: the TLS lookup returns live allocator metadata or the static
    // sentinel, whose initialized heap-pointer field is readable for this probe.
    if unsafe { theap.as_ref().is_initialized() } {
        return Some(theap);
    }
    // The statically allocated thread heap serves one thread lifetime: the
    // first one of the thread that initialized the process. Releasing it
    // detaches it for good (`ThreadHeapPtr::free` clears its heap), so its own
    // state, not the thread's identity, says whether it can be handed out.
    // After that the main thread, or a later thread the platform gives the
    // same id, gets an ordinary heap like any other thread.
    let static_theap = if is_main_thread_fast::<P>() {
        init_main_heap::<P>();
        // SAFETY: `THEAP_MAIN` is a live `'static` `SyncCell`.
        Some(unsafe { ThreadHeapPtr::new_unchecked(THEAP_MAIN.as_ptr()) })
    } else {
        None
    };
    // SAFETY: `None`, or the static, which is always readable and whose heap
    // pointer is only ever cleared, atomically.
    let theap = if let Some(static_theap) = static_theap
        && unsafe { static_theap.as_ref().is_initialized() }
    {
        static_theap
    } else {
        let tld = tld_alloc_non_main::<P>()?;
        // SAFETY: `tld_alloc_non_main` returned a fresh current-thread TLD
        // associated with the initialized main subproc, and `heap_main`
        // returns its live main heap. Process initialization keeps their policy,
        // list, option, random, guarded, stats, and callback state stable; this
        // current-thread initialization epoch excludes teardown, relink, and
        // incompatible callback reentry or unwind. Failure publishes nothing
        // and leaves the fresh TLD exclusively owned here; success transfers
        // that TLD into the newly linked thread heap.
        let Some(new_theap) = (unsafe { create_theap::<P>(heap_main::<P>().ptr(), tld) }) else {
            // `create_theap` published nothing, so the fresh TLD still has
            // no heap-list consumers. Roll back its initialized lock, subproc
            // thread count, and metadata backing exactly once.
            tld.free::<P>();
            return None;
        };
        new_theap
    };
    // SAFETY: `theap` is the live static main thread heap or the newly
    // created heap for this current thread. This lifecycle epoch exclusively
    // owns publication to the current thread's default TLS slot.
    unsafe { theap.set_as_default::<P>() };
    Some(theap)
}

/// Initialize allocator state for the current thread if necessary. Failure to
/// allocate thread-local metadata leaves the thread uninitialized.
pub fn init<P: Pal>() {
    // SAFETY: process initialization owns its one-time global publication and
    // is valid to request from this current-thread initialization boundary.
    unsafe { super::process_init::<P>() };
    // SAFETY: process initialization completed (or another initializer
    // published it); the primitive/TLS query reads current-thread state.
    if unsafe { thread_is_initialized::<P>() } {
        return;
    }
    if init_default::<P>().is_none() {
        return;
    }
    heap_main_stats::<P>().threads.increase(1);
}
