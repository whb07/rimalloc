//! Heap algorithms

mod subproc_heaps;

use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::Ordering;

use crate::allocator::alloc::heap_alloc_with_usable;
use crate::allocator::arena::destroy_heap_pages;
use crate::allocator::free::free;
use crate::allocator::init::is_heap_main;
use crate::allocator::init::{default_theap_safe, heap_main, theap_cached_set};
use crate::allocator::options::{error_message, warning_message};
use crate::allocator::page_map::lookup_registered_page;
use crate::allocator::thread_heap::{DetachLockPolicy, create_theap, free_theap_raw};
use crate::allocator::threadlocal::{
    thread_local_create, thread_local_free, thread_local_get, thread_local_reserve,
    thread_local_set,
};
use crate::internal::atomic::AllocLock;
use crate::pal;
#[cfg(rimalloc_os_process)]
use crate::types::MainHeap;
use crate::types::{DiagnosticError, HeapPtr, OwnedHeap, SubprocPtr};
use crate::types::{HeapMeta, ThreadHeap};

/// # Safety
///
/// The allocator runtime must be initialized or safe to initialize on this
/// thread. The returned heap, when non-null, owns initialized metadata linked
/// into its subprocess and must later be released through heap destruction.
pub(crate) unsafe fn heap_create() -> *mut HeapMeta {
    crate::allocator::init::thread_init();
    let heap_main = heap_main();
    // SAFETY: `heap_main` is the initialized allocation owner. The construction
    // contract keeps allocator callbacks and state valid; a nonnull result is
    // uniquely owned zeroed storage for one complete `HeapMeta`.
    let Some(block) =
        (unsafe { heap_alloc_with_usable(heap_main, core::mem::size_of::<HeapMeta>(), true) })
    else {
        return ptr::null_mut();
    };
    let heap = block.as_c_void().cast::<HeapMeta>();

    let Some(theap_slot) = thread_local_create() else {
        error_message(
            DiagnosticError::Corruption,
            format_args!("unable to dynamically create a thread local for a heap\n"),
        );
        // SAFETY: the zeroed heap metadata remains uniquely owned and
        // unpublished, so TLS-slot failure rollback releases it exactly once.
        unsafe { free(heap.cast::<c_void>()) };
        return ptr::null_mut();
    };

    // SAFETY: `heap` is uniquely owned, writable, zeroed backing for a complete
    // heap and remains unpublished. `heap_main` and its initialized subprocess
    // stay live and stable. The arena-ID contract permits the top-level arena
    // projection. Initialize identity, counter, policy, stats, and lock fields
    // in their original order before publication.
    unsafe {
        (*heap).theap = Some(theap_slot);
        (*heap).subproc = (*heap_main).subproc;
        (*heap).heap_seq = (*(*heap_main).subproc)
            .heap_total_count
            .fetch_add(1, Ordering::Relaxed);
        ptr::addr_of_mut!((*heap).theaps_lock).write(AllocLock::new());
        ptr::addr_of_mut!((*heap).os_abandoned_pages_lock).write(AllocLock::new());
        ptr::addr_of_mut!((*heap).arena_pages_lock).write(AllocLock::new());
    }

    // SAFETY: initialization above produced a fully initialized, still-unlinked
    // heap associated with this live subprocess. The subprocess-list lock
    // serializes terminal intrusive publication and its count/stat updates.
    unsafe {
        let subproc = SubprocPtr::new_unchecked((*heap).subproc);
        subproc_heaps::push_front(subproc, HeapPtr::new_unchecked(heap));
    }
    heap
}

/// Drain and free every thread heap currently attached to `heap`.
///
/// # Safety
/// `heap` must remain live with initialized thread-heap list, lock, statistics,
/// and list nodes. Every linked thread heap must belong to `heap` and remain
/// live with stable `hnext`, associated TLD and list lock, statistics,
/// refcount, MemId, and backing through its detach attempt. The caller must own
/// the heap delete/destroy epoch: no new thread heap may attach and no competing
/// teardown or list relink may occur. Existing users may finish only through
/// the thread-heap refcount protocol. Release, arena, tracking, and diagnostic
/// callbacks and opaque arguments must remain valid for synchronous use, must
/// not incompatibly reenter either protected list, and must not unwind. A
/// successfully detached node may be released and must not be accessed again.
unsafe fn heap_free_theaps(heap: HeapPtr) {
    let heap = heap.as_ptr();
    loop {
        // SAFETY: the exclusive teardown epoch keeps the heap list, lock, and
        // every linked node live for this complete lock-held pass. Snapshot
        // `hnext` before the free attempt: success may unlink and release the
        // current node, while failure leaves it live for a later pass. The
        // callee uses the already-held heap-list lock (`false`) and acquires the
        // matching TLD-list lock (`true`). No current-node access follows the
        // call, and the lock is released before any retry accounting or yield.
        let all_freed = unsafe {
            let mut all_freed = true;
            let _lock = (*heap).theaps_lock.lock();
            let mut theap = (*heap).theaps;
            while !theap.is_null() {
                let next = (*theap).hnext;
                if !free_theap_raw(theap, DetachLockPolicy::HeapLocked) {
                    all_freed = false;
                }
                theap = next;
            }
            all_freed
        };

        if all_freed {
            // SAFETY: no concurrent attach/relink is permitted by the
            // teardown contract, and the successful pass emptied the list.
            let empty = unsafe { (*heap).theaps.is_null() };
            crate::internal::alloc_debug_assert!(empty);
            break;
        }

        // SAFETY: the exclusive teardown epoch keeps the heap's atomic wait
        // counter live; this update occurs after releasing the list lock.
        unsafe {
            (*heap).stats.heaps_delete_wait.increase(1);
        }
        // SAFETY: allocator process initialization is complete; the primitive
        // yield retains and dereferences none of the heap/list pointers.
        pal::thread_yield();
    }
}

/// Release an already-unlinked, already-drained owned heap.
///
/// # Safety
/// `heap` must be live, non-main, already removed from `subproc.heaps`, and
/// exclusively owned for final teardown. Its thread heaps must already be
/// drained and its pages moved or destroyed. The arena-page table and each
/// nonnull table allocation, statistics, TLS slot, locks, and heap backing must
/// remain initialized and valid. The main heap and subprocess must remain live.
/// No concurrent source-stat update/reset, heap relink, teardown, arena-table
/// access, TLS use, lock use, or other metadata access may occur; concurrent
/// main-heap destination updates may continue through the allocator's atomic
/// stats protocol. Platform TLS/lock state and registered release, tracking,
/// and diagnostic callbacks and opaque arguments must remain valid for
/// synchronous use, must not incompatibly reenter this heap/subprocess
/// teardown, and must not unwind. No heap field may be accessed after the
/// final backing release.
unsafe fn free_heap_meta(heap: OwnedHeap) {
    let heap = heap.ptr();
    let heap_raw = heap.as_ptr();
    // SAFETY: the final-teardown contract keeps the heap and subprocess
    // association live for the assertion-only main classification. It also
    // keeps the arena-page cells and lock live. Each atomic swap detaches one
    // owned page-table allocation before its terminal free; no cell is accessed
    // afterward.
    unsafe {
        crate::internal::alloc_debug_assert!(!heap_raw.is_null() && !is_heap_main(heap_raw));
        let _lock = (*heap_raw).arena_pages_lock.lock();
        for arena_pages in &mut (*heap_raw).arena_pages {
            let pages = arena_pages.swap(ptr::null_mut(), Ordering::Relaxed);
            if !pages.is_null() {
                free(pages.cast());
            }
        }
    }

    // SAFETY: all heap pages/theaps are already drained and `heap` was already
    // unlinked from `subproc.heaps` at delete/destroy entry before any teardown
    // mutation began. The live main heap remains the destination for the
    // destructive source-stat merge.
    unsafe {
        (*heap_main()).stats.merge_atomic(&(*heap_raw).stats);
    }

    // SAFETY: the heap is now drained, merged, and unlinked. Its TLS key and
    // three unheld locks remain live and exclusively owned for ordered
    // destruction. Preserve TLS release before lock destruction and destroy
    // the locks in their original order. The final `free` consumes the heap
    // backing, so no access through `heap_raw` or `heap` follows this block.
    unsafe {
        if let Some(key) = (*heap_raw).theap {
            thread_local_free(key);
        }
        free(heap_raw.cast::<c_void>());
    }
}

/// Drain all thread heaps attached to the main heap during process teardown.
///
/// # Safety
///
/// `heap` must be null or the live main heap during quiescent, exclusive
/// process teardown: all prior operations and block reads/writes on the main
/// heap must happen-before this call, and no allocation, attachment, claim,
/// local or remote free, queue/list relink, block read/write, or competing
/// destroy may overlap it.
#[cfg(rimalloc_os_process)]
#[inline(never)]
pub(crate) unsafe fn heap_force_destroy(heap: *mut HeapMeta) {
    let Some(heap) = HeapPtr::new(heap) else {
        return;
    };
    // SAFETY: exclusive process teardown drains the main heap's thread heaps
    // while its static heap metadata remains live.
    unsafe {
        if let Some(heap) = MainHeap::new(heap) {
            heap_free_theaps(heap.ptr());
        }
    }
}

/// # Safety
///
/// `heap` may be null. A non-null heap must be live, must not be the main heap,
/// and must be quiescent for exclusive destruction:
/// - All prior allocations, frees, claims, and reads/writes to blocks in `heap`
///   must happen-before this call.
/// - No allocation, claim, local or remote free, or read/write of any block
///   from `heap` may overlap this call, and neither `heap` nor any block
///   allocated from it may be used again after this call returns.
pub(crate) unsafe fn heap_destroy(heap: *mut HeapMeta) {
    let Some(heap) = HeapPtr::new(heap) else {
        return;
    };
    let Some(heap) = (unsafe { OwnedHeap::new(heap) }) else {
        warning_message(format_args!("cannot destroy the main heap\n"));
        return;
    };
    let heap_ptr = heap.ptr();
    let heap_raw = heap_ptr.as_ptr();
    // SAFETY: unlink from `subproc.heaps` first under `heaps_lock` so
    // concurrent `Stats::capture()` / `visit_heaps` callers never
    // observe half-drained heap state or race `AtomicStats::merge_atomic`'s zeroing.
    unsafe {
        let subproc = SubprocPtr::new_unchecked((*heap_raw).subproc);
        subproc_heaps::remove(subproc, heap_ptr);
        heap_free_theaps(heap_ptr);
        destroy_heap_pages(&heap);
        free_heap_meta(heap);
    }
}

/// # Safety
///
/// `heap` must remain live for this call, and any active thread heap for
/// `heap` must be exclusively owned by the calling thread. `p` may be null or
/// arbitrary.
pub(crate) unsafe fn heap_contains(heap: *const HeapMeta, p: *const c_void) -> bool {
    let Some(target_page) = (unsafe { lookup_registered_page(p) }) else {
        return false;
    };
    let Some(heap_ptr) = HeapPtr::new(heap.cast_mut()) else {
        return false;
    };
    // SAFETY: `heap_ptr` is live and `heap_contains_page_local` never
    // dereferences `target_page`.
    unsafe { crate::allocator::arena::heap_contains_page_local(heap_ptr, target_page) }
}

/// # Safety
///
/// `p` may be null. A non-null pointer must be suitable for mimalloc's safe
/// page lookup, such as an allocation pointer or supported interior pointer.
pub(crate) unsafe fn check_owned(p: *const c_void) -> bool {
    // Only read the immortal atomic page map; never dereference the returned
    // page metadata pointer, which could be unmapped concurrently by another
    // thread.
    unsafe { lookup_registered_page(p) }.is_some()
}

/// # Safety
///
/// `heap` must be a nonnull live initialized non-main heap whose reserved TLS
/// key `key` is currently unset for this thread. Its subprocess association,
/// locks, and list metadata must remain live and stable through the call.
#[inline(never)]
unsafe fn heap_init_theap_slot(
    heap: *mut HeapMeta,
    key: crate::types::ThreadLocalKey,
) -> *mut ThreadHeap {
    // Reserve this current-thread slot before allocating the thread heap
    // so final publication cannot fail due to slot-table growth.
    if !thread_local_reserve(key) {
        error_message(
            DiagnosticError::Corruption,
            format_args!("unable to allocate memory for thread local storage\n"),
        );
        return ptr::null_mut();
    }
    let default_theap = default_theap_safe();
    if !unsafe { crate::allocator::thread_heap::theap_is_initialized(default_theap) } {
        return ptr::null_mut();
    }
    let theap = unsafe { create_theap(heap, ThreadHeap::tld_local(default_theap)) };
    if theap.is_null() {
        error_message(
            DiagnosticError::Corruption,
            format_args!("unable to allocate memory for a thread local heap\n"),
        );
        return ptr::null_mut();
    }
    let published = thread_local_set(key, theap.cast::<c_void>());
    crate::internal::alloc_debug_assert!(published);
    theap
}

/// # Safety
///
/// `heap` may be null or point to a live heap. Non-main heaps must have a valid
/// thread-local slot and must not be concurrently destroyed.
#[inline(never)]
pub(crate) unsafe fn heap_peek_theap(heap: *const HeapMeta) -> *mut ThreadHeap {
    unsafe {
        if heap.is_null() || is_heap_main(heap) {
            crate::allocator::init::main_theap_safe()
        } else {
            (*heap).theap.map_or(ptr::null_mut(), |key| {
                thread_local_get(key).cast::<ThreadHeap>()
            })
        }
    }
}

/// # Safety
///
/// `heap` may be null or point to a live heap. Non-main heaps must have a valid
/// thread-local slot and must not be concurrently destroyed.
#[inline(never)]
pub(crate) unsafe fn heap_get_or_init_theap(
    heap: *const HeapMeta,
) -> Option<crate::types::ThreadHeapPtr> {
    let theap = if heap.is_null() || is_heap_main(heap) {
        crate::allocator::init::main_theap_safe()
    } else {
        let Some(key) = (unsafe { (*heap).theap }) else {
            crate::internal::alloc_debug_assert!(false);
            error_message(
                DiagnosticError::Corruption,
                format_args!("no thread-local reserved for heap ({:p})\n", heap),
            );
            return None;
        };
        let existing = thread_local_get(key).cast::<ThreadHeap>();
        if existing.is_null() {
            unsafe { heap_init_theap_slot(heap.cast_mut(), key) }
        } else {
            existing
        }
    };
    let theap_ptr = crate::types::ThreadHeapPtr::new(theap)?;
    unsafe { theap_cached_set(theap_ptr.as_ptr()) };
    Some(theap_ptr)
}

#[cfg(all(test, feature = "std", rimalloc_os_process))]
mod regression_tests {
    use std::sync::{Arc, Barrier};
    use std::thread;

    use crate::allocator::alloc::{heap_alloc_with_usable, malloc, realloc_with_usable};
    use crate::allocator::free::{free, usable_size};
    use crate::allocator::heap::{heap_create, heap_destroy};
    use crate::allocator::init::{process_init, thread_done, thread_init};
    use crate::types::HeapMeta;

    #[test]
    fn double_thread_done_and_realloc_succeeds() {
        const SIZES: [usize; 6] = [1, 24, 512, 8 << 10, 200 << 10, 3 << 20];
        let tagged = |size: usize, tag: u8| -> *mut u8 {
            unsafe {
                let p = malloc(size).cast::<u8>();
                assert!(!p.is_null(), "allocation of {size} bytes failed");
                assert!(usable_size(p.cast()) >= size);
                p.write_bytes(tag, size);
                p
            }
        };
        let release = |p: *mut u8, size: usize, tag: u8| unsafe {
            let intact = core::slice::from_raw_parts(p, size)
                .iter()
                .all(|&b| b == tag);
            assert!(intact, "block of {size} bytes was overwritten");
            free(p.cast());
        };

        thread::spawn(move || {
            unsafe { process_init() };
            let kept = tagged(4096, 0x11);
            for round in 0..4u8 {
                // Calling `thread_done` twice and continuing to allocate must
                // re-initialize cleanly without crashing or leaking.
                unsafe {
                    thread_done(core::ptr::null_mut());
                    thread_done(core::ptr::null_mut());
                }
                if round % 2 == 1 {
                    thread_init();
                }
                let blocks = SIZES.map(|size| (tagged(size, round), size));
                let grown =
                    unsafe { realloc_with_usable(tagged(24, 0x77).cast(), 64 << 10, false, false) }
                        .expect("realloc should succeed")
                        .as_ptr();
                release(grown, 24, 0x77);

                let workers: Vec<_> = blocks
                    .map(|(p, size)| (p as usize, size))
                    .into_iter()
                    .map(|(p, size)| {
                        thread::spawn(move || {
                            let own = SIZES.map(|sz| (tagged(sz, 0xee), sz));
                            release(p as *mut u8, size, round);
                            for (q, sz) in own {
                                release(q, sz, 0xee);
                            }
                        })
                    })
                    .collect();
                let local = SIZES.map(|size| (tagged(size, 0x55), size));
                for w in workers {
                    w.join().unwrap();
                }
                for (p, size) in local {
                    release(p, size, 0x55);
                }

                unsafe {
                    let heap = heap_create();
                    assert!(!heap.is_null());
                    let p = heap_alloc_with_usable(heap, 100, false)
                        .expect("heap alloc should succeed")
                        .as_ptr();
                    p.write_bytes(1, 100);
                    heap_destroy(heap);
                }
            }
            release(kept, 4096, 0x11);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn concurrent_heap_destroy_and_thread_exit_no_deadlock() {
        unsafe { process_init() };
        for _ in 0..32 {
            let heap = unsafe { heap_create() };
            assert!(!heap.is_null());
            let heap_addr = heap as usize;
            let ready = Arc::new(Barrier::new(5));
            let workers: Vec<_> = (0..4)
                .map(|_| {
                    let ready = Arc::clone(&ready);
                    thread::spawn(move || {
                        let heap = heap_addr as *mut HeapMeta;
                        unsafe {
                            let p = heap_alloc_with_usable(heap, 64, false)
                                .expect("heap alloc should succeed")
                                .as_c_void();
                            free(p);
                        }
                        ready.wait();
                    })
                })
                .collect();
            ready.wait();
            unsafe { heap_destroy(heap) };
            for worker in workers {
                worker.join().unwrap();
            }
        }
    }

    #[test]
    fn short_lived_threads_do_not_abandon_pages() {
        unsafe { process_init() };
        // Measure on a private heap so parallel tests in the same binary cannot
        // perturb `pages_abandoned`.
        let heap = unsafe { heap_create() };
        assert!(!heap.is_null());
        let heap_addr = heap as usize;
        for round in 0..32usize {
            thread::spawn(move || unsafe {
                let heap = heap_addr as *mut HeapMeta;
                let mut live = Vec::with_capacity(16);
                for i in 0..16usize {
                    let size = 16 + ((round * 37 + i * 131) % 2048);
                    let p = heap_alloc_with_usable(heap, size, false)
                        .expect("heap alloc should succeed")
                        .as_ptr();
                    p.write_bytes(0x77, size);
                    live.push(p);
                }
                for p in live {
                    free(p.cast());
                }
            })
            .join()
            .unwrap();
        }
        let (stats_abandoned, bin_abandoned_sum) = unsafe {
            let stats_abandoned = (*heap).stats.pages_abandoned.current();
            let bin_abandoned_sum: usize = (*heap)
                .abandoned_count
                .iter()
                .map(|c| c.load(core::sync::atomic::Ordering::Relaxed))
                .sum();
            heap_destroy(heap);
            (stats_abandoned, bin_abandoned_sum)
        };
        assert_eq!(
            stats_abandoned, 0,
            "short-lived threads that free all blocks must not accumulate abandoned pages"
        );
        assert_eq!(bin_abandoned_sum, 0);
    }
}
