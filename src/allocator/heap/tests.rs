use core::mem::MaybeUninit;

use super::*;
use crate::allocator::heap::{HeapMeta, create, destroy};
use crate::allocator::init::heap_main;
use crate::allocator::thread_heap::{ThreadHeap, Tld, TldPtr};
use crate::pal::ActivePal as P;

fn with_heap_ptr(f: impl FnOnce(HeapPtr)) {
    let mut heap = MaybeUninit::<HeapMeta>::uninit();
    let ptr = unsafe { HeapPtr::new_unchecked(heap.as_mut_ptr()) };
    f(ptr);
}

fn with_thread_heap_ptr(heap: Option<HeapPtr>, tld: Option<TldPtr>, f: impl FnOnce(ThreadHeapPtr)) {
    let mut theap = MaybeUninit::<ThreadHeap>::zeroed();
    let raw = theap.as_mut_ptr();
    unsafe {
        let theap = ThreadHeapPtr::new_unchecked(raw);
        theap.as_ref().set_heap(heap);
        theap.as_ref().set_tld(tld);
        f(theap);
    }
}

#[test]
fn heap_witnesses_preserve_heap_pointer() {
    with_heap_ptr(|ptr| {
        let main = unsafe { MainHeap::new_unchecked(ptr) };
        let owned = unsafe { OwnedHeap::new_unchecked(ptr) };

        assert_eq!(main.ptr().as_ptr(), ptr.as_ptr());
        assert_eq!(owned.ptr().as_ptr(), ptr.as_ptr());
    });
}

#[test]
fn main_heap_checked_constructor_accepts_only_main_heap() {
    let main_ptr = heap_main::<P>().ptr();
    let main = unsafe { MainHeap::new(main_ptr) }.expect("main heap should be accepted");
    assert_eq!(main.ptr(), main_ptr);

    let owned_raw = unsafe { create::<P>() };
    assert!(!owned_raw.is_null());
    let owned_ptr = unsafe { HeapPtr::new_unchecked(owned_raw) };
    assert!(
        unsafe { MainHeap::new(owned_ptr) }.is_none(),
        "non-main heaps must not produce MainHeap witnesses"
    );
    unsafe { destroy::<P>(owned_raw) };
}

#[test]
fn owned_heap_checked_constructor_rejects_main_heap() {
    let main_ptr = heap_main::<P>().ptr();
    assert!(
        unsafe { OwnedHeap::new(main_ptr) }.is_none(),
        "main heap must not produce an OwnedHeap witness"
    );

    let owned_raw = unsafe { create::<P>() };
    assert!(!owned_raw.is_null());
    let owned_ptr = unsafe { HeapPtr::new_unchecked(owned_raw) };
    let owned = unsafe { OwnedHeap::new(owned_ptr) }.expect("non-main heap should be accepted");
    assert_eq!(owned.ptr().as_ptr(), owned_raw);
    unsafe { destroy::<P>(owned_raw) };
}

#[test]
fn main_heap_cannot_create_owned_delete_witness() {
    let main_ptr = heap_main::<P>().ptr();

    assert!(unsafe { MainHeap::new(main_ptr) }.is_some());
    assert!(
        unsafe { OwnedHeap::new(main_ptr) }.is_none(),
        "main heap must remain unable to enter OwnedHeap deletion helpers"
    );
}

#[test]
fn thread_heap_converts_to_local_only_for_matching_thread() {
    let scope = crate::allocator::thread_heap::ThreadScope::new();
    let owned_raw = unsafe { create::<P>() };
    assert!(!owned_raw.is_null());
    let mut tld = MaybeUninit::<Tld>::zeroed();
    let tld_raw = tld.as_mut_ptr();
    unsafe { (*tld_raw).set_thread_id(16) };

    let owned_ptr = unsafe { HeapPtr::new_unchecked(owned_raw) };
    let tld_ptr = unsafe { TldPtr::new_unchecked(tld_raw) };
    with_thread_heap_ptr(Some(owned_ptr), Some(tld_ptr), |theap| {
        let current = crate::allocator::page::ThreadId::new(16).expect("valid thread id");
        let local = match unsafe { theap.try_local(&scope, current) } {
            Ok(local) => local,
            Err(_) => panic!("matching thread id should produce ThreadHeapLocal"),
        };
        assert_eq!(local.ptr().as_ptr(), theap.as_ptr());

        let other = crate::allocator::page::ThreadId::new(24).expect("valid thread id");
        assert!(
            unsafe { theap.try_local(&scope, other) }.is_err(),
            "different thread id should not produce ThreadHeapLocal"
        );
    });
    unsafe { destroy::<P>(owned_raw) };
}

#[test]
fn deleted_thread_heap_cannot_be_promoted_to_local() {
    let scope = crate::allocator::thread_heap::ThreadScope::new();
    let current = crate::allocator::page::ThreadId::new(16).expect("valid thread id");
    with_thread_heap_ptr(None, None, |theap| {
        assert!(
            unsafe { theap.try_local(&scope, current) }.is_err(),
            "deleted thread heaps should be rejected before ThreadHeapLocal construction"
        );
    });
}

#[cfg(all(test, feature = "std", rimalloc_os_process))]
mod regression_tests {
    use std::sync::{Arc, Barrier};
    use std::thread;

    use crate::allocator::alloc::{malloc, realloc_with_usable};
    use crate::allocator::free::{free, usable_size};
    use crate::allocator::heap::{HeapMeta, HeapPtr, HeapRef, create, destroy};
    use crate::allocator::init::{process_init, thread_done, thread_init};
    use crate::pal::ActivePal as P;

    #[test]
    fn double_thread_done_and_realloc_succeeds() {
        const SIZES: [usize; 6] = [1, 24, 512, 8 << 10, 200 << 10, 3 << 20];
        let tagged = |size: usize, tag: u8| -> *mut u8 {
            unsafe {
                let p = malloc::<P>(size).cast::<u8>();
                assert!(!p.is_null(), "allocation of {size} bytes failed");
                assert!(usable_size::<P>(p.cast()) >= size);
                p.write_bytes(tag, size);
                p
            }
        };
        let release = |p: *mut u8, size: usize, tag: u8| unsafe {
            let intact = core::slice::from_raw_parts(p, size)
                .iter()
                .all(|&b| b == tag);
            assert!(intact, "block of {size} bytes was overwritten");
            free::<P>(p.cast());
        };

        thread::spawn(move || {
            unsafe { process_init::<P>() };
            let kept = tagged(4096, 0x11);
            for round in 0..4u8 {
                // Calling `thread_done` twice and continuing to allocate must
                // re-initialize cleanly without crashing or leaking.
                unsafe {
                    thread_done::<P>(core::ptr::null_mut());
                    thread_done::<P>(core::ptr::null_mut());
                }
                if round % 2 == 1 {
                    thread_init::<P>();
                }
                let blocks = SIZES.map(|size| (tagged(size, round), size));
                let grown = unsafe {
                    realloc_with_usable::<P>(
                        tagged(24, 0x77).cast(),
                        64 << 10,
                        crate::allocator::layout::Zeroed::No,
                        crate::allocator::layout::ShrinkPolicy::MayShrink,
                    )
                }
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
                    let heap = create::<P>();
                    let heap_ptr = HeapPtr::new(heap).expect("heap::create succeeded");
                    let p = HeapRef::new_unchecked(heap_ptr)
                        .alloc_with_usable::<P>(100, false)
                        .expect("heap alloc should succeed")
                        .as_ptr();
                    p.write_bytes(1, 100);
                    destroy::<P>(heap);
                }
            }
            release(kept, 4096, 0x11);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn concurrent_heap_destroy_and_thread_exit_no_deadlock() {
        unsafe { process_init::<P>() };
        for _ in 0..32 {
            let heap = unsafe { create::<P>() };
            assert!(!heap.is_null());
            let heap_addr = heap as usize;
            let ready = Arc::new(Barrier::new(5));
            let workers: Vec<_> = (0..4)
                .map(|_| {
                    let ready = Arc::clone(&ready);
                    thread::spawn(move || {
                        let heap = HeapPtr::new(heap_addr as *mut HeapMeta).unwrap();
                        unsafe {
                            let heap = HeapRef::new_unchecked(heap);
                            let p = heap
                                .alloc_with_usable::<P>(64, false)
                                .expect("heap alloc should succeed")
                                .as_c_void();
                            free::<P>(p);
                        }
                        ready.wait();
                    })
                })
                .collect();
            ready.wait();
            unsafe { destroy::<P>(heap) };
            for worker in workers {
                worker.join().unwrap();
            }
        }
    }

    #[test]
    fn short_lived_threads_do_not_abandon_pages() {
        unsafe { process_init::<P>() };
        // Measure on a private heap so parallel tests in the same binary cannot
        // perturb `pages_abandoned`.
        let heap = unsafe { create::<P>() };
        assert!(!heap.is_null());
        let heap_addr = heap as usize;
        for round in 0..32usize {
            thread::spawn(move || unsafe {
                let heap =
                    HeapRef::new_unchecked(HeapPtr::new(heap_addr as *mut HeapMeta).unwrap());
                let mut live = Vec::with_capacity(16);
                for i in 0..16usize {
                    let size = 16 + ((round * 37 + i * 131) % 2048);
                    let p = heap
                        .alloc_with_usable::<P>(size, false)
                        .expect("heap alloc should succeed")
                        .as_ptr();
                    p.write_bytes(0x77, size);
                    live.push(p);
                }
                for p in live {
                    free::<P>(p.cast());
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
                .flat_map(|bucket| bucket.iter())
                .map(|c| c.load(core::sync::atomic::Ordering::Relaxed) as usize)
                .sum();
            destroy::<P>(heap);
            (stats_abandoned, bin_abandoned_sum)
        };
        assert_eq!(
            stats_abandoned, 0,
            "short-lived threads that free all blocks must not accumulate abandoned pages"
        );
        assert_eq!(bin_abandoned_sum, 0);
    }
}

/// Each list lives in one `AllocMutex` with its lock, so lock and head share
/// a cache line by construction; the heap's three locks stay on distinct
/// cache lines.
#[test]
fn shared_metadata_keeps_heap_locks_on_distinct_cache_lines() {
    use core::mem::offset_of;
    assert_ne!(
        offset_of!(HeapMeta, theaps) / 64,
        offset_of!(HeapMeta, os_abandoned_pages) / 64
    );
    assert_ne!(
        offset_of!(HeapMeta, os_abandoned_pages) / 64,
        offset_of!(HeapMeta, arena_pages_lock) / 64
    );
    // Abandon and reclaim write the counts; arena walks read line 0.
    assert!(offset_of!(HeapMeta, abandoned_count) >= 64);
}
