use core::alloc::{GlobalAlloc, Layout};
use core::ptr;

use super::{AllocError, Config, Heap, Rimalloc, Stats};
use crate::pal::ActivePal as P;
use rimalloc_core::{Memory as _, Pal};

#[test]
fn rimalloc_allocate_grow_shrink_and_zeroed() {
    let alloc = Rimalloc;
    let zst = Layout::from_size_align(0, 16).unwrap();
    let empty = alloc.allocate(zst).unwrap();
    assert_eq!(empty.len(), 0);
    assert_eq!(empty.as_ptr().cast::<u8>() as usize % 16, 0);
    unsafe { alloc.deallocate(empty.cast(), zst) };

    let l1 = Layout::from_size_align(64, 16).unwrap();
    let b1 = alloc.allocate_zeroed(l1).unwrap();
    assert!(b1.len() >= 64);
    assert!(alloc.owns(b1.as_ptr().cast()));
    assert_eq!(unsafe { alloc.usable_size(b1.cast()) }, b1.len());
    unsafe {
        let s = core::slice::from_raw_parts_mut(b1.as_ptr().cast::<u8>(), 64);
        assert!(s.iter().all(|&b| b == 0));
        s.fill(0x5A);
    }

    let l2 = Layout::from_size_align(256, 64).unwrap();
    let b2 = unsafe { alloc.grow_zeroed(b1.cast(), l1, l2).unwrap() };
    assert!(b2.len() >= 256);
    assert_eq!(b2.as_ptr().cast::<u8>() as usize % 64, 0);
    unsafe {
        let s = core::slice::from_raw_parts(b2.as_ptr().cast::<u8>(), b2.len());
        assert!(s[..64].iter().all(|&b| b == 0x5A));
        assert!(s[64..].iter().all(|&b| b == 0));
    }

    let l3 = Layout::from_size_align(32, 8).unwrap();
    let b3 = unsafe { alloc.shrink(b2.cast(), l2, l3).unwrap() };
    assert!(b3.len() >= 32);
    unsafe {
        let s = core::slice::from_raw_parts(b3.as_ptr().cast::<u8>(), 32);
        assert!(s.iter().all(|&b| b == 0x5A));
        alloc.deallocate(b3.cast(), l3);
    }

    assert!(!alloc.owns(ptr::null()));
    let stack = 0usize;
    assert!(!alloc.owns((&raw const stack).cast()));
}

#[test]
fn rimalloc_global_alloc_and_atomic_fast_path() {
    let alloc = Rimalloc;
    let layout = Layout::from_size_align(64, 16).unwrap();
    let p = unsafe { alloc.alloc_zeroed(layout) };
    assert!(!p.is_null());
    unsafe { alloc.dealloc(p, layout) };

    let fast = unsafe { alloc.try_alloc_zeroed_atomic(layout) }.expect("warmed local page");
    assert_eq!(fast.as_ptr() as usize % 16, 0);
    unsafe {
        let bytes = core::slice::from_raw_parts(fast.as_ptr(), 64);
        assert!(bytes.iter().all(|&b| b == 0));
        alloc.dealloc(fast.as_ptr(), layout);
    }

    let huge = Layout::from_size_align(8192, 16).unwrap();
    assert!(unsafe { alloc.try_alloc_atomic(huge) }.is_none());
}

#[test]
fn isolated_heap_bulk_destroy() {
    let heap = Heap::new().unwrap();
    let l1 = Layout::from_size_align(128, 32).unwrap();
    let b1 = heap.allocate_zeroed(l1).unwrap();
    assert!(heap.owns(b1.as_ptr().cast()));
    assert_eq!(b1.as_ptr().cast::<u8>() as usize % 32, 0);

    let l2 = Layout::from_size_align(512, 32).unwrap();
    let b2 = unsafe { heap.grow_zeroed(b1.cast(), l1, l2).unwrap() };
    assert!(heap.owns(b2.as_ptr().cast()));
    heap.collect(false);
    // Drop bulk-frees `b2` safely.
    drop(heap);
}

#[test]
fn stats_and_config_smoke() {
    let _options = rimalloc_core::__raw::testing::OptionOverrides::<P>::lock();
    let probe_layout = Layout::from_size_align(32, 8).unwrap();
    let probe = Rimalloc.allocate(probe_layout).unwrap();
    let stats = Stats::capture();
    assert!(stats.peak_reserved_bytes >= stats.reserved_bytes);
    assert!(stats.peak_committed_bytes >= stats.committed_bytes);
    assert!(stats.active_threads >= 1);
    unsafe { Rimalloc.deallocate(probe.cast(), probe_layout) };

    let prev = Config::show_errors();
    Config::set_show_errors(false);
    assert!(!Config::show_errors());
    Config::set_show_errors(prev);

    let _ = Config::purge_delay_ms();
    let _ = Config::eager_commit();
    let _ = Config::allow_large_os_pages();
    let _ = Config::allow_thp();
    let _ = Config::show_stats_on_exit();

    let err = AllocError;
    assert_eq!(err, AllocError);
}

#[cfg(all(feature = "std", not(miri)))]
#[test]
fn owns_is_safe_under_concurrent_os_page_teardown() {
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    let addr = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(AtomicBool::new(false));

    let addr_reader = Arc::clone(&addr);
    let done_reader = Arc::clone(&done);
    let reader = std::thread::spawn(move || {
        let local_heap = Heap::new().unwrap();
        let probe = local_heap
            .allocate(Layout::from_size_align(64, 16).unwrap())
            .unwrap();
        while !done_reader.load(Ordering::Acquire) {
            let p = addr_reader.load(Ordering::Acquire) as *const u8;
            let _ = Rimalloc.owns(p);
            assert!(!local_heap.owns(p));
            assert!(local_heap.owns(probe.as_ptr().cast()));
        }
        unsafe { local_heap.deallocate(probe.cast(), Layout::from_size_align(64, 16).unwrap()) };
    });

    let os_layout = Layout::from_size_align(64, 128 * 1024).unwrap();
    for _ in 0..64 {
        let heap = Heap::new().unwrap();
        let block = heap.allocate(os_layout).unwrap();
        addr.store(block.as_ptr().cast::<u8>() as usize, Ordering::Release);
        std::thread::yield_now();
        drop(heap);
    }
    done.store(true, Ordering::Release);
    reader.join().unwrap();
}

#[cfg(feature = "std")]
#[test]
fn stats_capture_does_not_initialize_fresh_thread() {
    std::thread::spawn(|| {
        // Under `--features interpose`, `std::thread::spawn` itself may
        // allocate through rimalloc before the closure runs; explicitly
        // tear down the thread's allocator state so we always test the
        // uninitialized -> `Stats::capture()` -> still uninitialized path.
        unsafe { rimalloc_core::Allocator::<P>::new().thread_exit() };
        assert!(!unsafe { rimalloc_core::__raw::testing::thread_is_initialized::<P>() });
        let stats = Stats::capture();
        assert!(stats.peak_reserved_bytes >= stats.reserved_bytes);
        assert!(stats.peak_committed_bytes >= stats.committed_bytes);
        assert!(!unsafe { rimalloc_core::__raw::testing::thread_is_initialized::<P>() });
    })
    .join()
    .unwrap();
}

#[test]
fn config_setters_and_reserve_os_memory_bounds() {
    let _options = rimalloc_core::__raw::testing::OptionOverrides::<P>::lock();
    // Reserve rejects zero and overflow without panicking.
    assert_eq!(Config::reserve_os_memory(0, false, false), Err(AllocError));
    assert_eq!(
        Config::reserve_os_memory(usize::MAX, false, false),
        Err(AllocError)
    );
    assert_eq!(
        Config::reserve_os_memory(usize::MAX - 1024, false, false),
        Err(AllocError)
    );

    let prev_delay = Config::purge_delay_ms();
    Config::set_purge_delay_ms(50);
    assert_eq!(Config::purge_delay_ms(), 50);
    Config::set_purge_delay_ms(i64::MAX);
    assert!(Config::purge_delay_ms() > 0);
    Config::set_purge_delay_ms(i64::MIN);
    assert!(Config::purge_delay_ms() < 0);
    Config::set_purge_delay_ms(prev_delay);

    let prev_eager = Config::eager_commit();
    Config::set_eager_commit(!prev_eager);
    if rimalloc_core::__raw::testing::os::can_decommit() && <P as Pal>::Memory::SOURCE.can_reserve()
    {
        assert_eq!(Config::eager_commit(), !prev_eager);
    } else {
        assert!(Config::eager_commit());
        assert_eq!(
            rimalloc_core::__raw::testing::arena_eager_commit().is_enabled(|| false),
            !prev_eager
        );
    }
    Config::set_eager_commit(prev_eager);

    let prev_large = Config::allow_large_os_pages();
    Config::set_allow_large_os_pages(!prev_large);
    assert_eq!(Config::allow_large_os_pages(), !prev_large);
    Config::set_allow_large_os_pages(prev_large);

    let prev_thp = Config::allow_thp();
    Config::set_allow_thp(!prev_thp);
    assert_eq!(Config::allow_thp(), !prev_thp);
    Config::set_allow_thp(prev_thp);

    let prev_stats = Config::show_stats_on_exit();
    Config::set_show_stats_on_exit(!prev_stats);
    assert_eq!(Config::show_stats_on_exit(), !prev_stats);
    Config::set_show_stats_on_exit(prev_stats);
}

#[test]
fn try_alloc_atomic_handles_zst_and_sub_align_layouts() {
    let alloc = Rimalloc;
    // Warm up the 16-byte / 32-byte and 64-byte bins.
    let warm16 = Layout::from_size_align(16, 16).unwrap();
    let w16 = alloc.allocate(warm16).unwrap();
    unsafe { alloc.deallocate(w16.cast(), warm16) };

    // Zero-sized layouts must return None rather than leaking a real block.
    for &align in &[1usize, 2, 4, 8, 16] {
        let zst = Layout::from_size_align(0, align).unwrap();
        assert!(unsafe { alloc.try_alloc_atomic(zst) }.is_none());
        assert!(unsafe { alloc.try_alloc_zeroed_atomic(zst) }.is_none());
    }

    // `0 < size < align <= 16` must succeed cleanly without tripping PADDING_ENABLED assertions.
    for &(size, align) in &[(1usize, 8usize), (4, 16), (12, 16)] {
        let layout = Layout::from_size_align(size, align).unwrap();
        if let Some(p) = unsafe { alloc.try_alloc_zeroed_atomic(layout) } {
            assert_eq!(p.as_ptr() as usize % align, 0);
            unsafe {
                assert!(
                    core::slice::from_raw_parts(p.as_ptr(), size)
                        .iter()
                        .all(|&b| b == 0)
                );
                alloc.deallocate(p, layout);
            }
        }
    }
}

#[test]
fn try_free_atomic_frees_non_empty_local_and_fails_closed_on_last_block_or_abandoned() {
    let alloc = Rimalloc;
    let layout = Layout::from_size_align(64, 16).unwrap();

    // Allocate two blocks from a fresh isolated heap so both land on the same
    // local page with `used == 2`.
    let heap = Heap::new().expect("heap");
    let b1 = heap.allocate(layout).expect("b1").cast::<u8>();
    let b2 = heap.allocate(layout).expect("b2").cast::<u8>();

    // First atomic free: `used == 2 > 1` -> succeeds without emptying the page.
    let first_ok = unsafe { alloc.try_free_atomic(b1) };
    if cfg!(not(feature = "guarded")) {
        assert!(first_ok, "non-empty local page should free atomically");
    } else if !first_ok {
        unsafe { heap.deallocate(b1, layout) };
    }

    // Second atomic free: `used == 1` -> must fail closed so the page is not retired.
    assert!(
        !unsafe { alloc.try_free_atomic(b2) },
        "last block on a local page must not be freed atomically"
    );
    unsafe { heap.deallocate(b2, layout) };
    drop(heap);

    // Abandoned page: a block allocated from an isolated heap whose creating
    // thread tears down its thread heaps (keeping the heap itself alive so no
    // concurrent test thread on `Rimalloc` can reclaim the page) must cause
    // `try_free_atomic` to return `false` (never claims an abandoned page).
    let (abandoned_tx, abandoned_rx) = std::sync::mpsc::channel();
    let (abandoned_done_tx, abandoned_done_rx) = std::sync::mpsc::channel();
    let abandoned_worker = std::thread::spawn(move || {
        let worker_heap = Heap::new().expect("worker heap");
        let b = worker_heap.allocate(layout).expect("worker alloc");
        let addr = b.as_ptr().cast::<u8>() as usize;
        // Abandon `worker_heap`'s thread-local page while keeping `worker_heap`
        // alive until the main thread finishes testing `try_free_atomic`.
        unsafe { rimalloc_core::Allocator::<P>::new().thread_exit() };
        abandoned_tx.send(addr).unwrap();
        let _ = abandoned_done_rx.recv();
        drop(worker_heap);
    });
    let abandoned_ptr = core::ptr::NonNull::new(abandoned_rx.recv().unwrap() as *mut u8).unwrap();
    assert!(
        !unsafe { alloc.try_free_atomic(abandoned_ptr) },
        "abandoned page must fail closed in try_free_atomic"
    );
    unsafe { alloc.deallocate(abandoned_ptr, layout) };
    let _ = abandoned_done_tx.send(());
    abandoned_worker.join().unwrap();

    // Foreign owned page (live worker thread holds the page): succeeds via
    // single-shot CAS in release, debug, and secure builds (read-only padding
    // verification runs before the CAS), and fails closed under tracking shims.
    let (tx, rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let b = alloc.allocate(layout).expect("foreign owner alloc");
        tx.send(b.as_ptr().cast::<u8>() as usize).unwrap();
        let _ = done_rx.recv();
    });
    let foreign_ptr = core::ptr::NonNull::new(rx.recv().unwrap() as *mut u8).unwrap();
    let foreign_ok = unsafe { alloc.try_free_atomic(foreign_ptr) };
    if cfg!(any(feature = "track-valgrind", feature = "track-asan")) {
        assert!(
            !foreign_ok,
            "foreign atomic free must fail closed in tracked modes"
        );
        unsafe { alloc.deallocate(foreign_ptr, layout) };
    } else if cfg!(not(feature = "guarded")) {
        assert!(
            foreign_ok,
            "owned foreign page should free via single-shot CAS"
        );
    } else if !foreign_ok {
        unsafe { alloc.deallocate(foreign_ptr, layout) };
    }
    let _ = done_tx.send(());
    worker.join().unwrap();
}

#[test]
fn grow_zeroed_clears_old_slack_and_preserves_prefix() {
    let alloc = Rimalloc;
    let l1 = Layout::from_size_align(20, 8).unwrap();
    let b1 = alloc.allocate(l1).unwrap();
    let b1_len = b1.len();
    unsafe {
        // Fill the ENTIRE usable span (including slack beyond 20 bytes) with 0xDD.
        b1.as_ptr().cast::<u8>().write_bytes(0xDD, b1_len);
    }
    // Grow within same or larger class via grow_zeroed; bytes 20..new_len MUST be zero.
    let l2 = Layout::from_size_align(28, 8).unwrap();
    let b2 = unsafe { alloc.grow_zeroed(b1.cast(), l1, l2).unwrap() };
    unsafe {
        let s = core::slice::from_raw_parts(b2.as_ptr().cast::<u8>(), b2.len());
        assert!(s[..20].iter().all(|&b| b == 0xDD));
        assert!(s[20..].iter().all(|&b| b == 0));
        // Fill again and force a move across size classes with alignment relaxation.
        b2.as_ptr().cast::<u8>().write_bytes(0xEE, b2.len());
    }
    let l3 = Layout::from_size_align(512, 4).unwrap();
    let b3 = unsafe { alloc.grow_zeroed(b2.cast(), l2, l3).unwrap() };
    unsafe {
        let s = core::slice::from_raw_parts(b3.as_ptr().cast::<u8>(), b3.len());
        assert!(s[..28].iter().all(|&b| b == 0xEE));
        assert!(s[28..].iter().all(|&b| b == 0));
        alloc.deallocate(b3.cast(), l3);
    }
}

#[test]
fn grow_zeroed_into_a_recycled_dirty_block_zeroes_everything_past_the_old_size() {
    let alloc = Rimalloc;
    // The last pair moves a prefix shorter than a word; alignment 64 takes
    // the aligned reallocation path.
    for &(from, to) in &[
        (48usize, 96usize),
        (512, 1024),
        (8 << 10, 16 << 10),
        (4, 64),
    ] {
        for &align in &[1usize, 16, 64] {
            let old = Layout::from_size_align(from, align).unwrap();
            let new = Layout::from_size_align(to, align).unwrap();
            for _ in 0..4 {
                let p = alloc.allocate(old).unwrap();
                unsafe { p.as_ptr().cast::<u8>().write_bytes(0xAA, p.len()) };
                // Leave a dirty block of the new size at the head of its free list.
                let dirty = alloc.allocate(new).unwrap();
                unsafe {
                    dirty.as_ptr().cast::<u8>().write_bytes(0xBB, dirty.len());
                    alloc.deallocate(dirty.cast(), new);
                }
                let grown = unsafe { alloc.grow_zeroed(p.cast(), old, new) }.unwrap();
                assert_eq!(grown.as_ptr().cast::<u8>() as usize % align, 0);
                unsafe {
                    let bytes =
                        core::slice::from_raw_parts(grown.as_ptr().cast::<u8>(), grown.len());
                    assert!(
                        bytes[..from].iter().all(|&b| b == 0xAA),
                        "{from}->{to}@{align}"
                    );
                    assert!(
                        bytes[from..].iter().all(|&b| b == 0),
                        "{from}->{to}@{align}"
                    );
                    alloc.deallocate(grown.cast(), new);
                }
            }
        }
    }
}

#[test]
fn overaligned_interior_grow_shrink_and_grow_zeroed_preserve_neighbors() {
    let alloc = Rimalloc;
    let small_overaligned = Layout::from_size_align(4, 64).unwrap();
    // Verify incremental small over-aligned grow stays in-place when usable
    // capacity already covers `new_layout.size()`.
    let init = alloc.allocate(small_overaligned).unwrap();
    let init_ptr = init.as_ptr().cast::<u8>();
    let init_cap = init.len();
    unsafe { init_ptr.write_bytes(0x3C, 4) };
    if init_cap >= 16 {
        let l8 = Layout::from_size_align(8, 64).unwrap();
        let g8 = unsafe { alloc.grow_zeroed(init.cast(), small_overaligned, l8) }.unwrap();
        assert_eq!(g8.as_ptr().cast::<u8>(), init_ptr);
        unsafe {
            let s = core::slice::from_raw_parts(g8.as_ptr().cast::<u8>(), g8.len());
            assert!(s[..4].iter().all(|&b| b == 0x3C));
            assert!(s[4..].iter().all(|&b| b == 0));
            alloc.deallocate(g8.cast(), l8);
        }
    } else {
        unsafe { alloc.deallocate(init.cast(), small_overaligned) };
    }

    // Regression for interior-pointer `usable_pre`/`usable_post`: ensure
    // growing or shrinking an interior over-aligned pointer never reports
    // raw block size past the block end or corrupts adjacent live blocks.
    let l16 = Layout::from_size_align(16, 64).unwrap();
    let mut slots = [None; 48];
    let mut target_idx = None;
    for (i, slot) in slots.iter_mut().enumerate() {
        let slice = alloc.allocate(l16).unwrap();
        let fill = 0x20u8.wrapping_add(i as u8);
        unsafe { slice.as_ptr().cast::<u8>().write_bytes(fill, slice.len()) };
        if target_idx.is_none() && !(slice.as_ptr().cast::<u8>() as usize).is_multiple_of(128) {
            target_idx = Some(i);
        }
        *slot = Some((slice, l16, fill));
    }

    if let Some(idx) = target_idx {
        let (orig, _, fill) = slots[idx].take().unwrap();
        let l32 = Layout::from_size_align(32, 64).unwrap();
        let grown = unsafe { alloc.grow_zeroed(orig.cast(), l16, l32) }.unwrap();
        let actual_usable = unsafe { alloc.usable_size(grown.cast()) };
        assert_eq!(grown.len(), actual_usable);
        unsafe {
            let bytes = core::slice::from_raw_parts(grown.as_ptr().cast::<u8>(), grown.len());
            assert!(bytes[..16].iter().all(|&b| b == fill));
            assert!(bytes[16..].iter().all(|&b| b == 0));
            grown.as_ptr().cast::<u8>().write_bytes(0x7E, grown.len());
        }

        let l24 = Layout::from_size_align(24, 64).unwrap();
        let shrunk = unsafe { alloc.shrink(grown.cast(), l32, l24) }.unwrap();
        assert_eq!(shrunk.len(), unsafe { alloc.usable_size(shrunk.cast()) });
        slots[idx] = Some((shrunk, l24, 0x7E));
    }

    for (slice, layout, expected) in slots.into_iter().flatten() {
        unsafe {
            let bytes = core::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), layout.size());
            assert!(
                bytes.iter().all(|&b| b == expected),
                "adjacent allocation corrupted during interior aligned resize"
            );
            alloc.deallocate(slice.cast(), layout);
        }
    }
}

#[cfg(feature = "std")]
#[test]
fn concurrent_stats_capture_during_heap_drop() {
    use core::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let stop = Arc::new(AtomicBool::new(false));
    let mut readers = std::vec::Vec::new();
    for _ in 0..2 {
        let stop_r = Arc::clone(&stop);
        readers.push(std::thread::spawn(move || {
            while !stop_r.load(Ordering::Acquire) {
                let s = Stats::capture();
                assert!(s.peak_reserved_bytes >= s.reserved_bytes);
                assert!(s.peak_committed_bytes >= s.committed_bytes);
            }
        }));
    }

    let mut workers = std::vec::Vec::new();
    for t in 0..2usize {
        workers.push(std::thread::spawn(move || {
            let small = Layout::from_size_align(128, 32).unwrap();
            let huge = Layout::from_size_align(5 << 20, 4096).unwrap();
            for i in 0..24usize {
                let heap = Heap::new().unwrap();
                let a = heap.allocate_zeroed(small).unwrap();
                let h = if i % 6 == 0 {
                    Some(heap.allocate(huge).unwrap())
                } else {
                    None
                };
                if (i + t).is_multiple_of(2) {
                    unsafe {
                        heap.deallocate(a.cast(), small);
                        if let Some(h) = h {
                            heap.deallocate(h.cast(), huge);
                        }
                    }
                }
                drop(heap);
            }
        }));
    }

    for w in workers {
        w.join().unwrap();
    }
    stop.store(true, Ordering::Release);
    for r in readers {
        r.join().unwrap();
    }
}

#[test]
fn usable_size_dangling_zst_returns_zero_safely() {
    // Ensure page map is initialized, then verify `usable_size` returns 0
    // rather than crashing on dangling ZST addresses.
    let warm_layout = Layout::from_size_align(32, 16).unwrap();
    let warm = Rimalloc.allocate(warm_layout).unwrap();
    unsafe { Rimalloc.deallocate(warm.cast(), warm_layout) };
    for align in [1usize, 8, 16, 4096] {
        let dangling =
            core::ptr::NonNull::new(core::ptr::without_provenance_mut::<u8>(align)).unwrap();
        assert_eq!(
            unsafe { rimalloc_core::__raw::free::usable_size::<P>(dangling.as_ptr().cast()) },
            0
        );
    }
}

#[cfg(all(feature = "std", not(miri)))]
#[test]
fn committed_bytes_and_purge_delay_regressions_isolated() {
    crate::host_tests::run_in_child(
        "RIMALLOC_TEST_SAFE_COMMITTED_DRIFT_CHILD",
        "safe::tests::committed_bytes_and_purge_delay_regressions_isolated",
        committed_bytes_and_purge_delay_regressions,
    );
}

#[cfg(all(feature = "std", not(miri)))]
fn committed_bytes_and_purge_delay_regressions() {
    let warm_layout = Layout::from_size_align(32, 16).unwrap();
    let warm = Rimalloc.allocate(warm_layout).unwrap();
    unsafe { Rimalloc.deallocate(warm.cast(), warm_layout) };

    // 1. Sub-arena `Config::reserve_os_memory` must fail without polluting
    // `committed_bytes` or `peak_committed_bytes`.
    let before = Stats::capture();
    assert_eq!(
        Config::reserve_os_memory(4096, false, false),
        Err(AllocError)
    );
    let after_failed = Stats::capture();
    assert_eq!(after_failed.committed_bytes, before.committed_bytes);
    assert_eq!(
        after_failed.peak_committed_bytes,
        before.peak_committed_bytes
    );

    // 2. Direct over-aligned OS alloc + free (`align > 64 KiB` slice size)
    // and offset-aligned OS alloc + free must leave zero committed drift.
    if <P as Pal>::Memory::SOURCE.has_os_alloc() {
        let over_os = Layout::from_size_align(512 * 1024, 256 * 1024).unwrap();
        // Warm any immortal page-map submap and purge the initial small
        // warmup page before capturing the steady-state baseline.
        let warm_os = Rimalloc.allocate_zeroed(over_os).unwrap();
        unsafe { Rimalloc.deallocate(warm_os.cast(), over_os) };
        Rimalloc.collect(true);

        let baseline = Stats::capture().committed_bytes;
        let page_map_baseline = rimalloc_core::__raw::testing::committed_bytes();
        for _ in 0..4 {
            let block = Rimalloc.allocate_zeroed(over_os).unwrap();
            assert_eq!((block.as_ptr().cast::<u8>() as usize) % (256 * 1024), 0);
            unsafe { Rimalloc.deallocate(block.cast(), over_os) };
        }
        unsafe {
            let alloc = rimalloc_core::__raw::testing::os::alloc_aligned_at_offset::<P>(
                256 * 1024,
                128 * 1024,
                64 * 1024,
                true,
                false,
                rimalloc_core::__raw::testing::NumaNode::Any,
            )
            .expect("offset OS allocation should succeed");
            rimalloc_core::__raw::testing::os::free::<P>(
                alloc.ptr.as_ptr(),
                256 * 1024,
                alloc.memid,
            );
        }
        Rimalloc.collect(true);
        // A fresh OS mapping in a 512 MiB region the page map has not covered
        // yet adds page-map metadata, which is kept.
        let page_map_growth =
            (rimalloc_core::__raw::testing::committed_bytes() - page_map_baseline) as u64;
        assert_eq!(Stats::capture().committed_bytes, baseline + page_map_growth);
    }

    // 3. Extreme `purge_delay_ms` values with `collect(true)` must never
    // overflow `purge_delay()` or wedge `purge_expire`.
    let prev = Config::purge_delay_ms();
    Config::set_purge_delay_ms(i64::MAX);
    Rimalloc.collect(true);
    Config::set_purge_delay_ms(i64::MIN);
    Rimalloc.collect(false);
    Config::set_purge_delay_ms(10);
    Rimalloc.collect(true);

    // 4. Memory queued for purging under a positive delay stays counted as
    // committed, drains on `collect(false)` once switched to immediate (`0`),
    // and tightens its deadline when `purge_delay_ms` is lowered.
    // The block's range mixes a slice purged above with slices never used
    // before, which are counted on first use.
    if rimalloc_core::__raw::testing::os::can_decommit() {
        let purged_bytes = || {
            rimalloc_core::__raw::testing::subproc_snapshot::<P>()
                .purged
                .total
        };
        Rimalloc.collect(true);
        let idle = Stats::capture().committed_bytes;
        let page_map_idle = rimalloc_core::__raw::testing::committed_bytes();
        Config::set_purge_delay_ms(60_000);
        let big = Layout::from_size_align(8 << 20, 4096).unwrap();
        let block = Rimalloc.allocate(big).unwrap();
        unsafe {
            block.as_ptr().cast::<u8>().write_bytes(0x5a, 8 << 20);
            Rimalloc.deallocate(block.cast(), big);
        }
        // The range may reuse a few slices that were already committed
        // and idle, which add nothing.
        let queued = Stats::capture().committed_bytes;
        assert!(queued >= idle + (7 << 20), "{idle} -> {queued}");
        let purged_before = purged_bytes();
        // Switching from a long delay to `0` (`Immediate`) tightens deadlines and
        // drains previously queued slices without requiring `collect(true)`.
        Config::set_purge_delay_ms(0);
        Rimalloc.collect(false);
        assert!(purged_bytes() - purged_before >= 8 << 20);
        // A decommit lowers the committed count only where the memory then
        // has to be committed again before use: debug and `secure` builds.
        // When the block is the first use of a 512 MiB region, the page map
        // commits a submap for it, which stays committed.
        let committed = Stats::capture().committed_bytes;
        let page_map_growth =
            (rimalloc_core::__raw::testing::committed_bytes() - page_map_idle) as u64;
        if rimalloc_core::__raw::internal::DEBUG_MODE || rimalloc_core::__raw::internal::SECURE_MODE
        {
            assert!(
                committed <= idle + page_map_growth,
                "{idle} -> {queued} -> {committed} (page map grew {page_map_growth})"
            );
        } else {
            assert_eq!(committed, queued);
        }

        // Lowering a long positive delay to a short positive delay tightens
        // already-scheduled arena deadlines so `collect(false)` drains once
        // the shorter delay elapses.
        use rimalloc_core::Services as _;
        if <P as Pal>::Services::clock_now_ms().is_some() {
            Config::set_purge_delay_ms(60_000);
            let block2 = Rimalloc.allocate(big).unwrap();
            unsafe {
                block2.as_ptr().cast::<u8>().write_bytes(0x5b, 8 << 20);
                Rimalloc.deallocate(block2.cast(), big);
            }
            let purged_before = purged_bytes();
            Rimalloc.collect(false);
            assert_eq!(
                purged_bytes(),
                purged_before,
                "60s purge delay must not drain immediately"
            );
            Config::set_purge_delay_ms(1);
            let tightened_at = <P as Pal>::Services::clock_now_ms().unwrap();
            while <P as Pal>::Services::clock_now_ms().is_some_and(|now| now <= tightened_at + 2) {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            Rimalloc.collect(false);
            assert!(
                purged_bytes() - purged_before >= 8 << 20,
                "tightening purge delay from 60s to 1ms must drain on collect(false)"
            );
        }
    }
    Config::set_purge_delay_ms(prev);
}
