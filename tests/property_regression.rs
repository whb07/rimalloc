//! Property-based regression tests for cross-platform (macOS ARM64 / Linux)
//! allocator alignment, stats, config, and lifecycle invariants.

use core::alloc::Layout;
use std::sync::{Arc, Barrier};
use std::thread;

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use rimalloc::{Config, Heap, Rimalloc, Stats};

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

/// Regression property for natural OS-page alignment and over-aligned allocations
/// across randomized `(alignment, size)` pairs (including 16 KiB Apple Silicon).
#[test]
fn prop_aligned_alloc_and_usable_size_contracts() {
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
        let layout = Layout::from_size_align(size, alignment).expect("layout");
        let slice = Rimalloc.allocate(layout).expect("aligned alloc");
        let p = slice.as_ptr().cast::<u8>();
        assert_eq!((p as usize) % alignment, 0);
        // SAFETY: `p` is a live allocation of `size` bytes.
        unsafe {
            let usable = Rimalloc.usable_size(slice.cast());
            assert!(usable >= size);
            p.write_bytes(0x5a, size);
            assert_eq!(*p.add(size - 1), 0x5a);
            Rimalloc.deallocate(slice.cast(), layout);
        }
    }
}

/// Regression property for isolated heaps under concurrent multi-thread churn.
#[test]
fn prop_concurrent_isolated_heaps_and_destroy_no_deadlock() {
    for seed in 0..8u64 {
        let threads = 4usize;
        let barrier = Arc::new(Barrier::new(threads));

        let workers: Vec<_> = (0..threads)
            .map(|tid| {
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    let mut rng = StdRng::seed_from_u64(0x5A17_0004 ^ (seed << 8) ^ (tid as u64));
                    barrier.wait();
                    let heap = Heap::new().expect("heap");
                    let mut live: Vec<(core::ptr::NonNull<u8>, Layout, u8)> = Vec::new();

                    for step in 0..64usize {
                        let tag = ((tid * 73 + step) & 0xFF) as u8;
                        match rng.gen_range(0..3) {
                            0 | 1 => {
                                let sz = rng.gen_range(1..=4096);
                                let align = 1usize << rng.gen_range(3..=8);
                                let layout = Layout::from_size_align(sz, align).unwrap();
                                let slice = heap.allocate(layout).expect("heap alloc");
                                assert!(heap.owns(slice.as_ptr().cast::<u8>()));
                                // SAFETY: writable block of `sz` bytes.
                                unsafe { slice.as_ptr().cast::<u8>().write_bytes(tag, sz) };
                                live.push((slice.cast(), layout, tag));
                            }
                            _ if !live.is_empty() => {
                                let idx = rng.gen_range(0..live.len());
                                let (p, layout, expected) = live.swap_remove(idx);
                                // SAFETY: block is live and matches `layout`.
                                unsafe {
                                    assert!(
                                        core::slice::from_raw_parts(p.as_ptr(), layout.size())
                                            .iter()
                                            .all(|&b| b == expected)
                                    );
                                    heap.deallocate(p, layout);
                                }
                            }
                            _ => {}
                        }
                    }

                    // Drop bulk-destroys any surviving blocks in `heap`.
                    drop(heap);
                })
            })
            .collect();

        for worker in workers {
            worker.join().unwrap();
        }
    }
}

/// Regression property for concurrent `Config::*` and `Stats::capture` reads.
#[test]
fn prop_concurrent_config_and_stats_reads() {
    const THREADS: usize = 8;
    let start = Arc::new(Barrier::new(THREADS));
    let handles: [_; THREADS] = core::array::from_fn(|_| {
        let start = Arc::clone(&start);
        thread::spawn(move || {
            start.wait();
            let snapshot = (
                Config::purge_delay_ms(),
                Config::eager_commit(),
                Config::allow_large_os_pages(),
                Config::allow_thp(),
                Config::show_errors(),
                Config::show_stats_on_exit(),
            );
            let stats = Stats::capture();
            assert!(stats.peak_reserved_bytes >= stats.reserved_bytes);
            assert!(stats.peak_committed_bytes >= stats.committed_bytes);
            snapshot
        })
    });

    let results = handles.map(|h| h.join().unwrap());
    for observed in &results[1..] {
        assert_eq!(
            observed, &results[0],
            "racing config getter threads observed inconsistent values"
        );
    }
}
