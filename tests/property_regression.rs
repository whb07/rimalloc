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

/// Regression property: over-aligned (`alignment > 64 KiB`, `os_align` pages) and
/// large singleton allocations must register exact page-map bounds — never clobbering
/// neighboring allocations on free and always reporting `owns` through the last byte.
#[test]
fn prop_large_overaligned_and_singleton_page_map_boundaries() {
    let mut rng = StdRng::seed_from_u64(0x5A17_0009);
    let mut live: Vec<(core::ptr::NonNull<u8>, Layout, u8)> = Vec::new();

    for step in 0..48usize {
        let tag = ((step * 37 + 11) & 0xFF) as u8;
        let (size, alignment) = match step % 3 {
            // `os_align` pages: alignment > 64 KiB (128 KiB, 256 KiB, 512 KiB).
            0 => {
                let align = 1usize << rng.gen_range(17..=19);
                let size = align * rng.gen_range(1..=2);
                (size, align)
            }
            // Large/singleton pages that may be OS-backed or arena-backed.
            1 => {
                let align = 1usize << rng.gen_range(3..=16);
                let size = rng.gen_range(65_536..=1_500_000);
                (size, align)
            }
            // Neighboring regular allocations to detect adjacent page-map clobber.
            _ => {
                let align = 1usize << rng.gen_range(3..=12);
                let size = rng.gen_range(64..=32_768);
                (size, align)
            }
        };
        let layout = Layout::from_size_align(size, alignment).expect("layout");
        let slice = Rimalloc.allocate(layout).expect("alloc");
        let ptr = slice.as_ptr().cast::<u8>();
        assert_eq!(ptr.addr() % alignment, 0);
        // SAFETY: freshly allocated writable block of `size` bytes.
        unsafe {
            assert!(Rimalloc.usable_size(slice.cast()) >= size);
            assert!(Rimalloc.owns(ptr));
            assert!(Rimalloc.owns(ptr.add(size - 1)));
            *ptr = tag;
            *ptr.add(size - 1) = tag;
        }
        live.push((slice.cast(), layout, tag));

        // Periodically free an `os_align` or random allocation and verify EVERY
        // remaining live allocation is still owned and intact (catching OOB unregister).
        if live.len() > 10 {
            let idx = rng.gen_range(0..live.len());
            let (old_ptr, old_layout, old_tag) = live.swap_remove(idx);
            unsafe {
                assert_eq!(*old_ptr.as_ptr(), old_tag);
                assert_eq!(*old_ptr.as_ptr().add(old_layout.size() - 1), old_tag);
                Rimalloc.deallocate(old_ptr, old_layout);
            }
            for &(p, l, expected) in &live {
                unsafe {
                    assert!(
                        Rimalloc.owns(p.as_ptr()),
                        "neighbor start lost page-map ownership after freeing size={} align={}",
                        old_layout.size(),
                        old_layout.align()
                    );
                    assert!(
                        Rimalloc.owns(p.as_ptr().add(l.size() - 1)),
                        "neighbor tail lost page-map ownership after freeing size={} align={}",
                        old_layout.size(),
                        old_layout.align()
                    );
                    assert_eq!(*p.as_ptr(), expected);
                    assert_eq!(*p.as_ptr().add(l.size() - 1), expected);
                }
            }
        }
    }

    for (p, l, expected) in live {
        unsafe {
            assert_eq!(*p.as_ptr(), expected);
            assert_eq!(*p.as_ptr().add(l.size() - 1), expected);
            Rimalloc.deallocate(p, l);
        }
    }
}

/// Regression: `MIMALLOC_DISALLOW_ARENA_ALLOC=1` + `MIMALLOC_PAGE_COMMIT_ON_DEMAND=1`
/// must fall back to committed OS pages cleanly (never aborting, failing with OOM, or
/// underflowing committed stats) and must register the trailing slice of colocated OS
/// singleton pages.
#[test]
fn disallow_arena_alloc_with_page_commit_on_demand_os_fallback() {
    const CHILD_ENV: &str = "RIMALLOC_TEST_DISALLOW_ARENA_COMMIT_ON_DEMAND";
    if std::env::var_os(CHILD_ENV).is_none() {
        let exe = std::env::current_exe().expect("current test exe");
        let status = std::process::Command::new(exe)
            .env(CHILD_ENV, "1")
            .env("MIMALLOC_DISALLOW_ARENA_ALLOC", "1")
            .env("MIMALLOC_PAGE_COMMIT_ON_DEMAND", "1")
            .args([
                "--exact",
                "disallow_arena_alloc_with_page_commit_on_demand_os_fallback",
                "--nocapture",
            ])
            .status()
            .expect("spawn child");
        assert!(status.success(), "child failed: {status}");
        return;
    }

    // Exercise small, medium (512 KiB page), large (4 MiB page), colocated 1 MiB singleton,
    // and `os_align` (256 KiB alignment) allocations purely via OS fallback.
    let cases = [
        (64usize, 8usize),
        (16_384, 16),
        (200_000, 16),
        (1_048_576, 16),
        (262_144, 262_144),
    ];
    for &(size, align) in &cases {
        let layout = Layout::from_size_align(size, align).unwrap();
        let slice = Rimalloc
            .allocate(layout)
            .expect("OS fallback alloc must succeed");
        let ptr = slice.as_ptr().cast::<u8>();
        assert_eq!(ptr.addr() % align, 0);
        unsafe {
            assert!(Rimalloc.owns(ptr));
            assert!(
                Rimalloc.owns(ptr.add(size - 1)),
                "last byte not registered in page map for size={size} align={align}"
            );
            ptr.write_bytes(0x7E, size);
            assert_eq!(*ptr.add(size - 1), 0x7E);
            Rimalloc.deallocate(slice.cast(), layout);
        }
    }

    let stats = Stats::capture();
    assert!(stats.peak_committed_bytes >= stats.committed_bytes);
}

/// Regression: `Config::reserve_os_memory(size, true, false)` on overcommit OSes must
/// pre-adjust `stats.committed` identically to internal arena reserve so reserving and
/// allocating from the arena never double-counts `committed_bytes`.
#[test]
fn reserve_os_memory_overcommit_stats_do_not_double_count() {
    const CHILD_ENV: &str = "RIMALLOC_TEST_RESERVE_OS_MEMORY_STATS";
    if std::env::var_os(CHILD_ENV).is_none() {
        let exe = std::env::current_exe().expect("current test exe");
        let status = std::process::Command::new(exe)
            .env(CHILD_ENV, "1")
            .args([
                "--exact",
                "reserve_os_memory_overcommit_stats_do_not_double_count",
                "--nocapture",
            ])
            .status()
            .expect("spawn child");
        assert!(status.success(), "child failed: {status}");
        return;
    }

    let reserve_size = 32 * 1024 * 1024usize;
    let reserve_size_u64 = reserve_size as u64;
    let before = Stats::capture();
    Config::reserve_os_memory(reserve_size, true, false).expect("reserve_os_memory");
    let after_reserve = Stats::capture();
    assert!(
        after_reserve.reserved_bytes >= before.reserved_bytes + reserve_size_u64,
        "reserved_bytes should reflect the new arena"
    );

    // On overcommit Unix OSes, reserving an arena with `commit=true` pre-adjusts
    // `committed_bytes` so slices are charged on first use rather than upfront + on use.
    #[cfg(unix)]
    assert!(
        after_reserve.committed_bytes <= before.committed_bytes + 4 * 1024 * 1024,
        "committed_bytes jumped upfront on overcommit reserve: before={} after_reserve={}",
        before.committed_bytes,
        after_reserve.committed_bytes
    );

    // Allocate 2 MiB worth of blocks and verify `committed_bytes` did NOT jump by
    // `reserve_size + allocated` (double-counting).
    let layout = Layout::from_size_align(65_536, 16).unwrap();
    let mut blocks = Vec::new();
    for _ in 0..32 {
        let b = Rimalloc.allocate(layout).expect("alloc");
        unsafe { b.as_ptr().cast::<u8>().write_bytes(0x42, layout.size()) };
        blocks.push(b);
    }
    let during = Stats::capture();
    assert!(
        during.committed_bytes < before.committed_bytes + reserve_size_u64 + 8 * 1024 * 1024,
        "committed_bytes double-counted reserve_os_memory: before={} after_reserve={} during={}",
        before.committed_bytes,
        after_reserve.committed_bytes,
        during.committed_bytes
    );

    for b in blocks {
        unsafe { Rimalloc.deallocate(b.cast(), layout) };
    }
}
