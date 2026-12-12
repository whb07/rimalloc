//! Property-based regression tests for cross-platform (macOS ARM64 / Linux)
//! allocator, guard-page, alignment, concurrency, and lifecycle invariants.

use core::ffi::c_void;
use core::ptr;
use std::sync::{Arc, Barrier};
use std::thread;

use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use rand::{Rng, SeedableRng};
use rimalloc::raw::mimalloc::*;

fn host_os_page_size() -> usize {
    #[cfg(all(unix, not(miri)))]
    {
        // SAFETY: `sysconf(_SC_PAGESIZE)` returns the positive OS page size on Unix.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        assert!(page > 0);
        page as usize
    }
    #[cfg(not(all(unix, not(miri))))]
    {
        4096
    }
}

/// Regression property for `mi_good_size` using runtime `_mi_os_page_size()`
/// rather than a hardcoded 4096-byte page size on 16 KiB Apple Silicon hosts.
#[test]
fn prop_good_size_invariants_and_os_page_alignment() {
    let os_page = host_os_page_size();

    let mut rng = StdRng::seed_from_u64(0x5A17_0001);
    let mut samples = Vec::with_capacity(512);
    // Include boundary points around small, medium, large, and huge thresholds.
    for &boundary in &[
        0usize,
        1,
        7,
        8,
        16,
        os_page - 1,
        os_page,
        os_page + 1,
        65_536,
        524_288,
        1_048_576,
        2_097_152,
        16 * 1024 * 1024 - 1,
        16 * 1024 * 1024,
        16 * 1024 * 1024 + 1,
    ] {
        samples.push(boundary);
    }
    for _ in 0..400 {
        let req = match rng.gen_range(0..4) {
            0 => rng.gen_range(0..=1024),
            1 => rng.gen_range(1025..=65_536),
            2 => rng.gen_range(65_537..=4 * 1024 * 1024),
            _ => rng.gen_range(16 * 1024 * 1024..=64 * 1024 * 1024),
        };
        samples.push(req);
    }
    samples.sort_unstable();

    let mut prev_good = 0usize;
    for req in samples {
        // SAFETY: `mi_good_size` is a pure size-class query.
        let good = unsafe { mi_good_size(req) };
        if req == 0 {
            assert!(good >= core::mem::size_of::<usize>());
        } else {
            assert!(good >= req, "mi_good_size({req}) = {good} < {req}");
        }
        assert!(
            good >= prev_good,
            "mi_good_size not monotonic at {req}: {good} < {prev_good}"
        );
        // Idempotence holds when `MI_PADDING == 0` (with debug/secure padding,
        // `mi_good_size(req)` adds `MI_PADDING_SIZE` before rounding up to a bin).
        if !cfg!(any(debug_assertions, feature = "secure")) {
            let good_again = unsafe { mi_good_size(good) };
            assert_eq!(good_again, good, "mi_good_size not idempotent at {req}");
        }
        // Huge requests must align to the runtime OS page size (e.g. 16 KiB on Apple Silicon).
        if req >= 16 * 1024 * 1024 {
            assert_eq!(
                good % os_page,
                0,
                "huge mi_good_size({req}) = {good} not aligned to os_page={os_page}"
            );
        }
        prev_good = good;
    }
}

/// Regression property for natural OS-page alignment (`mi_malloc_is_naturally_aligned`)
/// and aligned allocation validation across randomized `(alignment, size)` pairs.
#[test]
fn prop_aligned_alloc_and_posix_memalign_contracts() {
    let os_page = host_os_page_size();

    let mut rng = StdRng::seed_from_u64(0x5A17_0002);
    for _ in 0..128 {
        let exp = rng.gen_range(3..=16);
        let alignment = 1usize << exp;
        let size = match rng.gen_range(0..4) {
            0 => alignment,
            1 => alignment * rng.gen_range(1..=4),
            2 => os_page * rng.gen_range(1..=3),
            _ => rng.gen_range(1..=32_768),
        };

        // SAFETY: valid power-of-two alignment and bounded request size.
        unsafe {
            let p = mi_malloc_aligned(size, alignment).cast::<u8>();
            assert!(!p.is_null());
            assert_eq!((p as usize) % alignment, 0);
            let usable = mi_usable_size(p.cast());
            assert!(usable >= size);
            p.write_bytes(0x5a, size);
            assert_eq!(*p.add(size - 1), 0x5a);

            // On 16 KiB hosts (and 4 KiB hosts), a plain `os_page`-sized/aligned
            // allocation should not over-allocate by 2x when unguarded and unpadded.
            if !cfg!(any(
                debug_assertions,
                feature = "secure",
                feature = "guarded"
            )) && alignment == os_page
                && os_page <= 16_384
                && size == os_page
            {
                assert_eq!(
                    usable,
                    mi_good_size(size),
                    "expected natural alignment without 2x inflation for size={size} align={alignment}"
                );
            }
            mi_free(p.cast());

            // Valid `mi_posix_memalign` succeeds for any power-of-two >= sizeof(void*).
            let mut out = ptr::null_mut();
            assert_eq!(mi_posix_memalign(&mut out, alignment, size), 0);
            assert!(!out.is_null());
            assert_eq!((out as usize) % alignment, 0);
            assert!(mi_usable_size(out) >= size);
            mi_free(out);
        }
    }

    // Invalid alignments for `mi_posix_memalign` must return EINVAL and preserve `out`.
    for _ in 0..64 {
        let bad_align = match rng.gen_range(0..3) {
            0 => 0usize,
            1 => rng.gen_range(1..core::mem::size_of::<*mut c_void>()),
            _ => {
                let p2 = 1usize << rng.gen_range(3..=12);
                p2 + rng.gen_range(1..p2)
            }
        };
        let sentinel = ptr::without_provenance_mut::<c_void>(0x1234);
        let mut out = sentinel;
        // SAFETY: testing invalid alignment rejection; `out` is writable.
        let rc = unsafe { mi_posix_memalign(&mut out, bad_align, 64) };
        assert_eq!(rc, libc::EINVAL);
        assert_eq!(out, sentinel);
    }
}

/// Regression property for guarded-mode `mi_usable_size` (excluding the trailing
/// `PROT_NONE` guard page even in `--release --features guarded` without `secure`)
/// and 16 KiB OS-page alignment across randomized sizes and reallocations.
#[cfg(feature = "guarded")]
#[test]
fn prop_guarded_usable_size_and_realloc_safety() {
    for seed in 0..8u64 {
        thread::spawn(move || {
            let mut rng = StdRng::seed_from_u64(0x5A17_0003 ^ seed);
            // SAFETY: configures guarded sampling only for this worker thread's heap.
            unsafe {
                let theap = mi_theap_get_default();
                assert!(!theap.is_null());
                mi_theap_guarded_set_size_bound(theap, 0, 524_288);
                mi_theap_guarded_set_sample_rate(theap, 1, 1);

                for step in 0..48usize {
                    let size = match rng.gen_range(0..5) {
                        0 => 0,
                        1 => rng.gen_range(1..=64),
                        2 => rng.gen_range(65..=4096),
                        3 => rng.gen_range(4097..=32_768),
                        _ => rng.gen_range(32_769..=131_072),
                    };
                    let pattern = (step as u8).wrapping_mul(37).wrapping_add(1);
                    let p = if rng.gen_bool(0.35) {
                        let align = 1usize << rng.gen_range(3..=12);
                        let q = mi_malloc_aligned(size, align).cast::<u8>();
                        assert!(!q.is_null());
                        assert_eq!((q as usize) % align, 0);
                        q
                    } else {
                        let q = mi_zalloc(size).cast::<u8>();
                        assert!(!q.is_null());
                        if size > 0 {
                            assert!(core::slice::from_raw_parts(q, size).iter().all(|&b| b == 0));
                        }
                        q
                    };

                    let usable = mi_usable_size(p.cast());
                    assert!(
                        usable >= size,
                        "guarded usable={usable} < requested size={size}"
                    );
                    // Writing the ENTIRE usable span must never touch the trailing guard page.
                    if usable > 0 {
                        p.write_bytes(pattern, usable);
                        assert_eq!(*p, pattern);
                        assert_eq!(*p.add(usable - 1), pattern);
                    }

                    // Reallocating a guarded block must copy safely without faulting on its guard page.
                    let new_size = rng.gen_range(1..=16_384);
                    let q = mi_realloc(p.cast(), new_size).cast::<u8>();
                    assert!(!q.is_null());
                    let preserved = size.min(new_size);
                    if preserved > 0 && usable > 0 {
                        assert!(
                            core::slice::from_raw_parts(q, preserved)
                                .iter()
                                .all(|&b| b == pattern)
                        );
                    }
                    let new_usable = mi_usable_size(q.cast());
                    assert!(new_usable >= new_size);
                    if new_usable > 0 {
                        q.write_bytes(pattern ^ 0xFF, new_usable);
                    }
                    mi_free(q.cast());
                }
            }
        })
        .join()
        .unwrap();
    }
}

/// Regression property for `_mi_theap_free_typed` lock-ordering (no AB-BA deadlock),
/// `ThreadHeapPtr::tld` / `page_map` Acquire/Release ordering, and macOS `DarwinPthreadSlot`
/// (`THEAP_MAIN` / `mi_thread_locals`) under randomized multi-heap switching and teardown.
#[test]
fn prop_concurrent_heap_default_switching_and_destroy_no_deadlock() {
    unsafe { mi_process_init() };

    for seed in 0..8u64 {
        // SAFETY: `shared_heap` stays live until after all workers synchronize on `teardown`.
        let shared_heap = unsafe { mi_heap_new() };
        assert!(!shared_heap.is_null());
        let shared_addr = shared_heap as usize;
        let threads = 4usize;
        let teardown = Arc::new(Barrier::new(threads + 1));

        let workers: Vec<_> = (0..threads)
            .map(|tid| {
                let teardown = Arc::clone(&teardown);
                thread::spawn(move || {
                    let mut rng = StdRng::seed_from_u64(0x5A17_0004 ^ (seed << 8) ^ (tid as u64));
                    let shared = shared_addr as *mut mi_heap_t;
                    unsafe {
                        let main_theap = mi_theap_get_default();
                        let private_heap = mi_heap_new();
                        assert!(!private_heap.is_null());
                        let private_theap = mi_heap_theap(private_heap);
                        let shared_theap = mi_heap_theap(shared);
                        assert!(!private_theap.is_null() && !shared_theap.is_null());
                        unsafe fn verify_and_free_random(
                            live: &mut Vec<(*mut u8, usize, u8)>,
                            rng: &mut StdRng,
                        ) {
                            let idx = rng.gen_range(0..live.len());
                            let (p, sz, expected) = live.swap_remove(idx);
                            assert!(
                                unsafe { core::slice::from_raw_parts(p, sz) }
                                    .iter()
                                    .all(|&b| b == expected)
                            );
                            unsafe { mi_free(p.cast()) };
                        }

                        let mut live_private: Vec<(*mut u8, usize, u8)> = Vec::new();
                        let mut live_shared: Vec<(*mut u8, usize, u8)> = Vec::new();

                        for step in 0..64usize {
                            let tag = ((tid * 73 + step) & 0xFF) as u8;
                            match rng.gen_range(0..5) {
                                0 => {
                                    // Switch default theap between main, private, and shared.
                                    let target = match rng.gen_range(0..3) {
                                        0 => main_theap,
                                        1 => private_theap,
                                        _ => shared_theap,
                                    };
                                    let prev = mi_theap_set_default(target);
                                    assert!(!prev.is_null());
                                    assert_eq!(mi_theap_get_default(), target);
                                }
                                1 => {
                                    let sz = rng.gen_range(1..=4096);
                                    let p = mi_heap_malloc(private_heap, sz).cast::<u8>();
                                    assert!(!p.is_null());
                                    assert!(mi_heap_contains(private_heap, p.cast()));
                                    p.write_bytes(tag, sz);
                                    live_private.push((p, sz, tag));
                                }
                                2 => {
                                    let sz = rng.gen_range(1..=2048);
                                    let p = mi_heap_malloc(shared, sz).cast::<u8>();
                                    assert!(!p.is_null());
                                    p.write_bytes(tag, sz);
                                    live_shared.push((p, sz, tag));
                                }
                                3 if !live_private.is_empty() => {
                                    verify_and_free_random(&mut live_private, &mut rng);
                                }
                                _ if !live_shared.is_empty() => {
                                    verify_and_free_random(&mut live_shared, &mut rng);
                                }
                                _ => {}
                            }
                        }

                        // Restore default theap to main before destroying `private_heap`
                        // and racing exit against parent's `mi_heap_destroy(shared)`.
                        mi_theap_set_default(main_theap);
                        for (p, _, _) in live_private {
                            mi_free(p.cast());
                        }
                        for (p, _, _) in live_shared {
                            mi_free(p.cast());
                        }
                        mi_heap_destroy(private_heap);
                        teardown.wait();
                    }
                })
            })
            .collect();

        teardown.wait();
        // SAFETY: workers have freed all allocations from `shared_heap` and are exiting.
        unsafe { mi_heap_destroy(shared_heap) };
        for worker in workers {
            worker.join().unwrap();
        }
    }
}

/// Regression property for thread teardown: short-lived threads that allocate
/// from a heap, free everything, and exit must not abandon any of its pages.
#[test]
fn prop_short_lived_threads_do_not_abandon_pages() {
    unsafe { mi_process_init() };
    let mut rng = StdRng::seed_from_u64(0x5A17_0005);

    // Count on a private heap: abandoned pages are charged to the heap they
    // belong to, so neither parallel tests nor the process allocator (which is
    // this crate under `interpose`) can perturb the counter.
    let heap = unsafe { mi_heap_new() };
    assert!(!heap.is_null());
    let heap_addr = heap as usize;

    for _ in 0..32 {
        let count = rng.gen_range(1..=8usize);
        let sizes: Vec<usize> = (0..count).map(|_| rng.gen_range(1..=2048)).collect();
        thread::spawn(move || unsafe {
            // SAFETY: `heap` stays live until every worker has been joined.
            let heap = heap_addr as *mut mi_heap_t;
            let mut ptrs = Vec::with_capacity(sizes.len());
            for sz in sizes {
                let p = mi_heap_malloc(heap, sz).cast::<u8>();
                assert!(!p.is_null());
                p.write_bytes(0x77, sz);
                ptrs.push(p);
            }
            for p in ptrs {
                mi_free(p.cast());
            }
        })
        .join()
        .unwrap();
    }

    let mut stats = mi_stats_t::default();
    unsafe {
        mi_stats_init(&mut stats);
        assert!(mi_heap_stats_get(heap, &mut stats));
        mi_heap_destroy(heap);
    }

    assert_eq!(
        stats.pages_abandoned.total, 0,
        "short-lived threads abandoned {} pages during teardown",
        stats.pages_abandoned.total
    );
}

/// Regression property for concurrent `option_get`, `_mi_os_init`, and
/// `mi_process_info` / atomic stats reads across threads.
#[test]
fn prop_concurrent_option_and_process_info_reads() {
    const OPTIONS: [mi_option_t; 12] = [
        mi_option_t::mi_option_show_errors,
        mi_option_t::mi_option_show_stats,
        mi_option_t::mi_option_verbose,
        mi_option_t::mi_option_arena_eager_commit,
        mi_option_t::mi_option_purge_decommits,
        mi_option_t::mi_option_allow_large_os_pages,
        mi_option_t::mi_option_purge_delay,
        mi_option_t::mi_option_os_tag,
        mi_option_t::mi_option_arena_reserve,
        mi_option_t::mi_option_page_full_retain,
        mi_option_t::mi_option_generic_collect,
        mi_option_t::mi_option_minimal_purge_size,
    ];

    const THREADS: usize = 8;
    let start = Arc::new(Barrier::new(THREADS));
    let handles: [_; THREADS] = core::array::from_fn(|tid| {
        let start = Arc::clone(&start);
        thread::spawn(move || {
            let mut rng = StdRng::seed_from_u64(0x5A17_0006 ^ (tid as u64));
            start.wait();
            let mut observed = [0i64; OPTIONS.len()];
            // Read options in randomized order across racing threads.
            let mut indices: [usize; OPTIONS.len()] = core::array::from_fn(|i| i);
            indices.shuffle(&mut rng);
            for idx in indices {
                observed[idx] = unsafe { mi_option_get(OPTIONS[idx]) } as i64;
            }

            let mut elapsed = 0usize;
            let mut user = 0usize;
            let mut system = 0usize;
            let mut current_rss = 0usize;
            let mut peak_rss = 0usize;
            let mut current_commit = 0usize;
            let mut peak_commit = 0usize;
            let mut page_faults = 0usize;
            unsafe {
                mi_process_info(
                    &mut elapsed,
                    &mut user,
                    &mut system,
                    &mut current_rss,
                    &mut peak_rss,
                    &mut current_commit,
                    &mut peak_commit,
                    &mut page_faults,
                );
            }
            #[cfg(all(any(target_os = "linux", target_os = "macos"), not(miri)))]
            {
                assert!(current_rss > 0, "expected non-zero current_rss");
                assert!(peak_rss > 0, "expected non-zero peak_rss");
            }
            observed
        })
    });

    let results = handles.map(|h| h.join().unwrap());
    for observed in &results[1..] {
        assert_eq!(
            observed, &results[0],
            "racing option_get threads observed inconsistent values"
        );
    }
}
