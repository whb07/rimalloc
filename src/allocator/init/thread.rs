//! Per-thread heap initialization and teardown lifecycle.

use core::mem::size_of;
use core::ptr;
use core::sync::atomic::Ordering;

#[cfg(feature = "guarded")]
use crate::allocator::alloc::GuardedSampler;
use crate::allocator::arena::meta::{meta_free, meta_zalloc};
use crate::allocator::heap::SubprocPtr;
use crate::allocator::options::error_message;
#[cfg(feature = "guarded")]
use crate::allocator::options::{OptionId, option_get, option_get_clamp};
use crate::allocator::scalar::DiagnosticError;
use crate::allocator::thread_heap::{ThreadHeap, Tld};
use crate::allocator::thread_heap::{ThreadHeapPtr, TldPtr};
use crate::allocator::thread_heap::{abandon_and_drain_tld_theaps, create_theap};
use crate::internal::alloc_debug_assert;
use crate::internal::atomic::AllocLock;

use super::{
    MAIN_THREAD_ID, THEAP_MAIN, TLD_MAIN, heap_main, heap_main_stats, init_main_heap,
    is_main_thread_fast, is_theap_main, main_theap_tls_peek, main_theap_tls_set, theap_cached_set,
    theap_default_set,
};

/// # Safety
///
/// A nonnull `theap` must identify live initialized thread-heap metadata for
/// the current thread, with its TLD, subprocess, heap lists, pages, and backing
/// satisfying `done_typed` for the complete teardown. Null requests teardown of
/// the current thread's published default heap. No incompatible concurrent
/// attach, relink, teardown, or non-refcounted metadata access is permitted.
pub(crate) unsafe fn done(theap: *mut ThreadHeap) {
    let default_theap = ThreadHeapPtr::new(theap)
        .or_else(main_theap_tls_peek)
        .unwrap_or_else(|| {
            let theap = unsafe { crate::allocator::init::default_theap() };
            // A thread that is already released has the empty sentinel here.
            alloc_debug_assert!(
                !unsafe { theap.is_initialized() } || unsafe { is_theap_main(theap) }
            );
            theap
        });
    unsafe { done_typed(default_theap) };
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
unsafe fn done_typed(default_theap: ThreadHeapPtr) {
    let current = crate::pal::thread_id();
    let Ok(default_theap) = (unsafe { default_theap.try_local(current) }) else {
        return;
    };
    crate::allocator::thread_local::thread_locals_thread_done();

    let tld_ptr = unsafe { default_theap.ptr().tld_local() };
    heap_main_stats().threads.decrease(1);

    if unsafe { (*tld_ptr.as_ptr()).thread_id } != current.get() {
        return;
    }

    // SAFETY: the current-thread validation above establishes the complete TLD
    // teardown contract, including exclusive list mutation and callback rules.
    unsafe { theaps_done(tld_ptr) };
    tld_free(tld_ptr);
}

/// Initialize guarded configuration for a current-thread heap.
///
/// # Safety
/// `theap` may be null. With `guarded` enabled, a nonnull value must remain live
/// initialized allocator metadata with stable heap/TLD ownership through the
/// locality probe. A current-thread heap's guarded fields and random state must
/// be exclusively mutable. Allocator option storage and any registered
/// diagnostic callback plus opaque argument must remain valid; callback unwind
/// and incompatible reentry, concurrent local allocation/configuration, and
/// teardown are excluded. Concurrent atomic option updates and protocol
/// remote-free publication remain permitted. Without `guarded`, the pointer is
/// not accessed.
#[inline(never)]
pub(crate) unsafe fn guarded_init(theap: ThreadHeapPtr) {
    #[cfg(feature = "guarded")]
    {
        // SAFETY: the caller keeps this heap and stable TLD ownership metadata
        // live through the probe; the primitive supplies the executing thread's
        // valid allocator thread ID.
        let theap = unsafe {
            let current = crate::pal::thread_id();
            let Ok(theap) = theap.try_local(current) else {
                return;
            };
            theap
        };

        let sample_rate = option_get_clamp(OptionId::GuardedSampleRate, 0, i64::MAX) as usize;
        let mut sample_count = sample_rate;
        if sample_rate > 1 {
            let seed = option_get(OptionId::GuardedSampleSeed) as usize;
            // SAFETY: locality classification above proves current-thread
            // ownership, and the contract grants exclusive access to the live
            // heap's random state when the configured seed requests one.
            let seed = if seed == 0 {
                unsafe { crate::allocator::thread_heap::theap_random_next(theap) }
            } else {
                seed
            };
            sample_count = (seed % sample_rate) + 1;
        }
        let size_min = option_get_clamp(OptionId::GuardedMin, 0, i64::MAX) as usize;
        let size_max = option_get_clamp(OptionId::GuardedMax, 0, i64::MAX) as usize;
        let sampler = GuardedSampler::from_clamped(size_min, size_max, sample_rate, sample_count);
        // SAFETY: the successful locality probe and caller contract keep the
        // heap live and its guarded sampler exclusively mutable.
        unsafe { (*theap.ptr().as_ptr()).guarded = sampler };
    }
    #[cfg(not(feature = "guarded"))]
    {
        let _ = theap;
    }
}

/// Initialize allocation policy fields for a current-thread heap.
///
/// # Safety
/// `theap` must remain live initialized allocator metadata with stable heap/TLD
/// ownership through the locality probe. If it belongs to the current thread,
/// its policy fields must be exclusively mutable; allocator option storage and
/// any registered diagnostic callback plus opaque argument must remain valid.
/// Callback unwind and incompatible reentry, concurrent local
/// allocation/configuration, and teardown are excluded. Concurrent atomic
/// option updates and protocol remote-free publication remain permitted.
#[inline(never)]
pub(crate) unsafe fn options_init(theap: ThreadHeapPtr) {
    // SAFETY: the caller keeps the heap and stable TLD ownership metadata live.
    // Successful locality classification grants exclusive policy-field mutation.
    unsafe {
        let current = crate::pal::thread_id();
        let Ok(theap) = theap.try_local(current) else {
            return;
        };
        let theap = theap.ptr().as_ptr();
        let policy = crate::allocator::policy::CompatPolicy::thread_heap_policy();
        (*theap).allow_page_reclaim = policy.allow_page_reclaim();
        (*theap).allow_page_abandon = policy.allow_page_abandon();
        (*theap).page_full_retain = policy.page_full_retain();
    }
}

pub(super) fn tld_main_init() {
    // SAFETY: called strictly once inside `HEAP_MAIN_INIT` before any reader
    // observes `MAIN_THREAD_ID != 0`.
    let tid = crate::pal::thread_id().get();
    unsafe {
        (*TLD_MAIN.as_ptr()).thread_id = tid;
    }
    MAIN_THREAD_ID.store(tid, Ordering::Release);
}

pub(super) fn theap_main_init() {
    // SAFETY: called strictly once inside `HEAP_MAIN_INIT` before publication.
    let theap = THEAP_MAIN.as_ptr();
    unsafe {
        if crate::pal::RANDOM_BUF_DURING_HEAP_INIT {
            if !(*theap).random.init() {
                crate::allocator::options::warning_message(format_args!(
                    "unable to use secure randomness\n"
                ));
            }
        } else {
            (*theap).random.init_weak();
        }
        let theap_ptr = ThreadHeapPtr::new_unchecked(theap);
        super::theap_options_init(theap_ptr);
        super::theap_guarded_init(theap_ptr);
    }
}

#[inline(always)]
fn tld_alloc_non_main() -> Option<TldPtr> {
    // SAFETY: `subproc_main` is the non-null process-lifetime static subprocess,
    // and `meta_zalloc` allocates a fresh zeroed TLD block.
    unsafe {
        let main_subproc = SubprocPtr::new_unchecked(super::subproc::main_addr());
        let Some(alloc) = meta_zalloc(size_of::<Tld>()) else {
            error_message(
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
            Tld {
                thread_id: crate::pal::thread_id().get(),
                thread_seq,
                numa_node: crate::allocator::os::os_current_numa_node(),
                subproc: main_subproc.as_ptr(),
                theaps: ptr::null_mut(),
                theaps_lock: AllocLock::new(),
                is_in_threadpool: crate::pal::thread_is_in_threadpool(),
                memid: alloc.memid,
            },
        );
        crate::allocator::page::PROCESS_MULTI_THREADED.store(true, Ordering::Relaxed);
        Some(TldPtr::new_unchecked(tld))
    }
}

#[inline(never)]
fn tld_free(tld: TldPtr) {
    let tld = tld.as_ptr();
    // SAFETY: `tld` must point to a valid local `Tld`.
    unsafe {
        if !ptr::eq(tld, TLD_MAIN.as_ptr()) {
            meta_free(tld.cast::<u8>(), size_of::<Tld>(), (*tld).memid);
        }
    }
}

/// Return the allocator-managed default thread heap for the current thread,
/// initializing its thread-local state when necessary. On initialization
/// failure, the static empty sentinel is returned.
#[inline(never)]
pub(crate) fn default_safe() -> ThreadHeapPtr {
    // SAFETY: the bootstrap TLS lookup tolerates unset dynamic keys/slots and
    // normalizes a null current-thread value to the static empty sentinel; any
    // nonnull TLS value is allocator-owned current-thread metadata.
    let theap = unsafe { crate::allocator::init::default_theap() };
    // SAFETY: the allocator-owned TLS value is a static sentinel or live
    // current-thread heap whose heap-pointer field is readable for this probe.
    if unsafe { theap.is_initialized() } {
        return theap;
    }
    // Initialize this thread before repeating the allocator-owned TLS lookup.
    super::thread_init();
    // SAFETY: initialization either published this thread's live default heap
    // or left the static empty sentinel when no heap could be provided; the
    // lookup reads only that current-thread slot.
    let theap = unsafe { crate::allocator::init::default_theap() };
    // SAFETY: the post-initialization TLS value is either the live current-thread
    // default heap or the static empty sentinel, and its heap-pointer field is
    // readable for this assertion.
    alloc_debug_assert!(unsafe { theap.is_initialized() });
    theap
}

/// Return the current thread's theap associated with the main heap, initializing
/// and caching its TLS association when necessary. On initialization failure,
/// the static empty sentinel is returned.
#[inline(never)]
pub(crate) fn main_safe() -> ThreadHeapPtr {
    if let Some(theap) = main_theap_tls_peek() {
        alloc_debug_assert!(unsafe { super::subproc::is_theap_main(theap) });
        return theap;
    }
    // Initialize this thread before reading and caching its main-heap TLS
    // association.
    super::thread_init();
    // SAFETY: initialization published a static sentinel or live current-
    // thread default heap through the allocator-owned TLS slot.
    let theap = unsafe { crate::allocator::init::default_theap() };
    // SAFETY: the allocator-owned TLS value remains live while its
    // initialized heap pointer and process-main identity are inspected.
    if unsafe { super::subproc::is_theap_main(theap) } {
        main_theap_tls_set(Some(theap));
    }
    alloc_debug_assert!(unsafe { super::subproc::is_theap_main(theap) });
    theap
}

#[inline(always)]
pub(super) fn init_default() -> Option<ThreadHeapPtr> {
    // SAFETY: `process_init_inner` reaches this point after establishing the
    // primitive and allocator TLS scaffolding, while `init` first completes
    // process initialization. Both are the current thread's initialization
    // epoch; the lookup returns live local metadata or the static empty sentinel.
    let theap = unsafe { crate::allocator::init::default_theap() };
    // SAFETY: the TLS lookup returns live allocator metadata or the static
    // sentinel, whose initialized heap-pointer field is readable for this probe.
    if unsafe { theap.is_initialized() } {
        return Some(theap);
    }
    // The statically allocated thread heap serves one thread lifetime: the
    // first one of the thread that initialized the process. Releasing it
    // detaches it for good (`free_theap` clears its heap), so its own
    // state, not the thread's identity, says whether it can be handed out.
    // After that the main thread, or a later thread the platform gives the
    // same id, gets an ordinary heap like any other thread.
    let static_theap = if is_main_thread_fast() {
        init_main_heap();
        // SAFETY: `THEAP_MAIN` is a live `'static` `SyncCell`.
        Some(unsafe { ThreadHeapPtr::new_unchecked(THEAP_MAIN.as_ptr()) })
    } else {
        None
    };
    // SAFETY: `None`, or the static, which is always readable and whose heap
    // pointer is only ever cleared, atomically.
    let theap = if let Some(static_theap) = static_theap
        && unsafe { static_theap.is_initialized() }
    {
        static_theap
    } else {
        let tld = tld_alloc_non_main()?;
        // SAFETY: `tld_alloc_non_main` returned a fresh current-thread TLD
        // associated with the initialized main subproc, and `heap_main`
        // returns its live main heap. Process initialization keeps their policy,
        // list, option, random, guarded, stats, and callback state stable; this
        // current-thread initialization epoch excludes teardown, relink, and
        // incompatible callback reentry or unwind. Failure publishes nothing
        // and leaves the fresh TLD exclusively owned here; success transfers
        // that TLD into the newly linked thread heap.
        let Some(new_theap) = (unsafe { create_theap(heap_main(), tld) }) else {
            // `create_theap` published nothing, so the fresh TLD still has
            // no heap-list consumers. Roll back its initialized lock, subproc
            // thread count, and metadata backing exactly once.
            tld_free(tld);
            return None;
        };
        new_theap
    };
    // SAFETY: `theap` is the live static main thread heap or the newly
    // created heap for this current thread. This lifecycle epoch exclusively
    // owns publication to the current thread's default TLS slot.
    unsafe { theap_default_set(theap) };
    Some(theap)
}

/// # Safety
///
/// `tld` must identify live, initialized TLD metadata owned by the current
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
unsafe fn theaps_done(tld: TldPtr) {
    let empty = crate::allocator::init::empty_theap();
    // SAFETY: `empty` is the allocator's live uninitialized sentinel, and this
    // current-thread teardown exclusively owns these TLS publications. Clear
    // the destructor association before releasing metadata: publishing the
    // empty sentinel alone leaves the old pthread/FLS value registered.
    unsafe {
        crate::pal::thread_exit_hook_arm(None);
        theap_default_set(empty);
        theap_cached_set(None);
        main_theap_tls_set(None);
    }

    // SAFETY: the caller keeps the initialized TLD, its subprocess association,
    // and its linked thread heaps live for exclusive thread teardown.
    unsafe { abandon_and_drain_tld_theaps(tld) };

    // SAFETY: teardown published the empty sentinel before releasing heaps and
    // no later phase changes the current thread's default TLS entry.
    alloc_debug_assert!(unsafe { crate::allocator::init::default_theap() } == empty);
    // SAFETY: `empty` is the allocator's live sentinel and its initialized-state
    // probe is valid after all thread heaps have been removed.
    alloc_debug_assert!(!unsafe { empty.is_initialized() });
}

/// Initialize allocator state for the current thread if necessary. Failure to
/// allocate thread-local metadata leaves the thread uninitialized.
pub(crate) fn init() {
    // SAFETY: process initialization owns its one-time global publication and
    // is valid to request from this current-thread initialization boundary.
    unsafe { super::process_init() };
    // SAFETY: process initialization completed (or another initializer
    // published it); the primitive/TLS query reads current-thread state.
    if unsafe { crate::allocator::init::thread_is_initialized() } {
        return;
    }
    if init_default().is_none() {
        return;
    }
    heap_main_stats().threads.increase(1);
}
