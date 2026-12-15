use super::*;
use crate::allocator::free::mi_free;
use crate::allocator::thread_heap::mi_theap_is_initialized;

type Entry = unsafe fn(usize) -> *mut c_void;

fn empty() -> *mut ThreadHeap {
    THEAP_EMPTY.as_ptr()
}

// Every small entry point on the inline fast path. On a fresh thread both the default heap and
// the explicit `_mi_theap_empty` are the uninitialized empty sentinel.
const SMALL_ENTRIES: [(&str, Entry, bool); 5] = [
    ("mi_malloc", |n| mi_malloc(n), false),
    ("mi_zalloc", |n| mi_zalloc(n), true),
    ("mi_calloc", |n| mi_calloc(1, n), true),
    (
        "mi_theap_malloc_zero_fast(default)",
        |n| unsafe { mi_theap_malloc_zero_fast(_mi_theap_default(), n, false) },
        false,
    ),
    (
        "mi_theap_malloc_zero_fast(empty)",
        |n| unsafe { mi_theap_malloc_zero_fast(empty(), n, false) },
        false,
    ),
];

/// The fields the small path could plausibly write: any change means a sentinel was written.
#[cfg(unix)]
fn sentinel_state(theap: *const ThreadHeap) -> [usize; 5] {
    // SAFETY: the sentinels are statics that live for the whole process.
    unsafe {
        [
            ThreadHeap::heap_acquire(theap) as usize,
            (*theap).generic_count as usize,
            (*theap).page_count,
            (*theap).pages_free_direct[1] as usize,
            #[cfg(feature = "guarded")]
            (*theap).guarded.sample_count(),
            #[cfg(not(feature = "guarded"))]
            0,
        ]
    }
}

/// One first-allocation run: the entry point, whether it zeroes, and the first failed check.
type FirstAlloc = (Entry, bool, Option<&'static str>);

#[cfg(unix)]
extern "C" fn first_alloc(arg: *mut c_void) -> *mut c_void {
    // SAFETY: `arg` is the parent's `FirstAlloc`, borrowed until the join.
    let (entry, zeroed, failure) = unsafe { &mut *arg.cast::<FirstAlloc>() };
    // SAFETY: the default slot read is thread-local, and a nonnull `p` is a live 64-byte block.
    *failure = unsafe {
        if !ptr::eq(_mi_theap_default(), empty()) {
            Some("thread heap already initialized")
        } else {
            let p = entry(64);
            if p.is_null() {
                Some("first allocation returned null")
            } else {
                let bytes = core::slice::from_raw_parts(p.cast::<u8>(), 64);
                let failure = if !mi_theap_is_initialized(_mi_theap_default()) {
                    Some("thread heap not initialized")
                } else if *zeroed && bytes.iter().any(|&b| b != 0) {
                    Some("memory not zeroed")
                } else {
                    None
                };
                ptr::write_bytes(p.cast::<u8>(), 0xAB, 64);
                mi_free(p);
                failure
            }
        }
    };
    ptr::null_mut()
}

/// Make `entry` the first allocation of a raw pthread. A `std::thread` would already have
/// allocated through this test binary's `malloc` export and initialized its heap.
#[cfg(unix)]
fn first_alloc_on_fresh_thread(entry: Entry, zeroed: bool) -> Option<&'static str> {
    let mut run: FirstAlloc = (entry, zeroed, None);
    // SAFETY: `run` outlives the joined thread, which is its only other user.
    unsafe {
        let mut thread = core::mem::MaybeUninit::<libc::pthread_t>::uninit();
        let arg = ptr::addr_of_mut!(run).cast();
        assert_eq!(
            libc::pthread_create(thread.as_mut_ptr(), ptr::null(), first_alloc, arg),
            0
        );
        assert_eq!(libc::pthread_join(thread.assume_init(), ptr::null_mut()), 0);
    }
    run.2
}

#[cfg(unix)]
#[test]
#[cfg_attr(
    miri,
    ignore = "process init needs OS calls Miri lacks (MAP_NORESERVE mmap, /proc)"
)]
fn first_small_allocation_on_a_thread_resolves_the_empty_sentinel() {
    let empty_before = sentinel_state(empty());
    for (name, entry, zeroed) in SMALL_ENTRIES {
        assert_eq!(first_alloc_on_fresh_thread(entry, zeroed), None, "{name}");
    }
    assert_eq!(sentinel_state(empty()), empty_before);
}

// Core reallocation must preserve the original block without mutating `errno`.
#[cfg(mi_os_process)]
#[test]
fn realloc_of_an_unallocatable_size_preserves_errno_and_keeps_the_block() {
    unsafe {
        let p = mi_malloc(32);
        assert!(!p.is_null());
        p.cast::<u8>().write_bytes(0x5a, 32);
        for zero in [false, true] {
            crate::pal::set_errno(37);
            let expected = crate::pal::get_errno();
            assert!(realloc_with_usable(p, usize::MAX, zero, false).is_none());
            assert_eq!(crate::pal::get_errno(), expected);
        }
        assert!(
            core::slice::from_raw_parts(p.cast::<u8>(), 32)
                .iter()
                .all(|&b| b == 0x5a)
        );
        crate::allocator::free::mi_free(p);
    }
}

#[cfg(mi_os_process)]
#[test]
fn good_size_is_monotonic_and_huge_sizes_align_to_os_page() {
    unsafe { crate::allocator::init::mi_process_init() };
    let os_page = crate::allocator::os::_mi_os_page_size();
    assert!(os_page >= 4096 && os_page.is_power_of_two());
    let mut prev = 0usize;
    for req in [
        0usize,
        1,
        8,
        64,
        os_page - 1,
        os_page,
        os_page + 1,
        65_536,
        1_048_576,
        16 * 1024 * 1024 - 1,
        16 * 1024 * 1024,
        16 * 1024 * 1024 + 1,
    ] {
        let good =
            crate::allocator::page::bins::mi_good_size_typed(crate::types::RequestedSize::new(req));
        assert!(good >= req.max(core::mem::size_of::<usize>()));
        assert!(good >= prev);
        if req >= 16 * 1024 * 1024 {
            assert_eq!(good % os_page, 0);
        }
        prev = good;
    }
}

#[cfg(all(feature = "guarded", not(miri)))]
static GUARDED_OPTION_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Guarded blocks destroyed with their heap are never freed, so their guard pages are still
/// protected when the page returns to the arena; the next allocation there must not fault.
#[cfg(all(feature = "guarded", mi_os_process))]
#[test]
fn destroying_a_heap_with_guarded_blocks_leaves_its_pages_writable() {
    // In a process of its own: a test running beside this one could take the
    // released slices before this thread asks for them again.
    const TEST: &str =
        "allocator::alloc::tests::destroying_a_heap_with_guarded_blocks_leaves_its_pages_writable";
    if std::env::var_os("RIMALLOC_TEST_GUARDED_DESTROY_CHILD").is_none() {
        let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .env("RIMALLOC_TEST_GUARDED_DESTROY_CHILD", "1")
            .args(["--exact", TEST])
            .status()
            .expect("spawn test child");
        assert!(status.success(), "child failed: {status}");
        return;
    }
    std::thread::spawn(|| unsafe {
        crate::allocator::init::mi_thread_init();
        // Nothing below may be sampled as guarded except the heap's own blocks.
        (*crate::allocator::init::_mi_theap_default())
            .guarded
            .set_sample_rate(0);

        let heap = crate::allocator::heap::mi_heap_new();
        assert!(!heap.is_null());
        // The first allocation creates the heap's thread heap.
        assert!(heap_alloc_with_usable(heap, 3000, false).is_some());
        let theap = crate::allocator::init::_mi_heap_theap_peek(heap);
        assert!(mi_theap_is_initialized(theap));
        (*theap).guarded = crate::internal::guarded::GuardedSampler::from_clamped(1, 131_072, 1, 1);

        let mut block_size = 0;
        let mut guarded = Vec::new();
        for _ in 0..4 {
            let p = heap_alloc_with_usable(heap, 3000, false)
                .expect("guarded heap alloc")
                .as_c_void();
            let page = crate::allocator::page_map::_mi_ptr_page(p);
            assert!(crate::allocator::page::mi_page_has_interior_pointers(page));
            block_size = crate::allocator::page::mi_page_block_size(page);
            guarded.push(p as usize);
        }
        crate::allocator::heap::mi_heap_destroy(heap);

        // Same size class from the default heap: the arena reuses the slices just released.
        let size = block_size - 64;
        let mut reused = false;
        let mut live = Vec::new();
        for _ in 0..64 {
            let q = mi_malloc(size).cast::<u8>();
            assert!(!q.is_null());
            q.write_bytes(0xa5, size);
            let q = q as usize;
            reused |= guarded.iter().any(|&g| q.abs_diff(g) < block_size);
            live.push(q);
        }
        assert!(
            reused,
            "the destroyed heap's page was not reused, so this test covered nothing"
        );
        for q in live {
            crate::allocator::free::mi_free(q as *mut c_void);
        }
    })
    .join()
    .unwrap();
}

#[cfg(all(feature = "guarded", not(miri)))]
#[test]
fn guarded_usable_size_excludes_guard_page_and_realloc_succeeds() {
    use core::alloc::Layout;

    let _guard = GUARDED_OPTION_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    std::thread::spawn(|| unsafe {
        crate::allocator::init::mi_thread_init();
        let theap = crate::allocator::init::_mi_theap_default();
        assert!(!theap.is_null());
        (*theap).guarded = crate::internal::guarded::GuardedSampler::from_clamped(1, 131_072, 1, 1);

        // Exercise multi-size, unaligned, aligned, zeroed, and realloc (grow/shrink)
        // under guarded pages (guards against trailing PROT_NONE faults in --release
        // --features guarded without secure).
        let mut seed = 0x5EED_60A4_D00Du64;
        let mut next_u64 = || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            seed
        };

        for idx in 0..48usize {
            let size = match idx % 6 {
                0 => 1 + (next_u64() as usize % 64),
                1 => 65 + (next_u64() as usize % 512),
                2 => 513 + (next_u64() as usize % 4096),
                3 => 4096 + (next_u64() as usize % 8192),
                4 => 16_384 + (next_u64() as usize % 49_152),
                _ => 65_536 + (next_u64() as usize % 65_536),
            };
            let align = 1usize << (idx % 6); // 1, 2, 4, 8, 16, 32
            let layout = Layout::from_size_align(size, align).unwrap();
            let block = if idx % 2 == 0 {
                crate::Rimalloc.allocate_zeroed(layout).unwrap()
            } else {
                crate::Rimalloc.allocate(layout).unwrap()
            };
            let p = block.as_ptr().cast::<u8>();
            assert_eq!(p as usize % align, 0);
            let usable = crate::Rimalloc.usable_size(block.cast());
            assert!(usable >= size);
            assert_eq!(usable, block.len());
            if idx % 2 == 0 {
                assert!(core::slice::from_raw_parts(p, size).iter().all(|&b| b == 0));
            }
            // Writing the entire reported usable span must never touch the trailing guard page.
            p.write_bytes(0x5a, usable);
            assert_eq!(*p.add(usable - 1), 0x5a);

            let new_size = if idx % 3 == 0 {
                (size / 2).max(1)
            } else {
                size + 64 + (next_u64() as usize % 2048)
            };
            let new_layout = Layout::from_size_align(new_size, align).unwrap();
            let resized = if new_size >= size {
                crate::Rimalloc
                    .grow(block.cast(), layout, new_layout)
                    .unwrap()
            } else {
                crate::Rimalloc
                    .shrink(block.cast(), layout, new_layout)
                    .unwrap()
            };
            let q = resized.as_ptr().cast::<u8>();
            assert_eq!(q as usize % align, 0);
            let keep = size.min(new_size);
            assert!(
                core::slice::from_raw_parts(q, keep)
                    .iter()
                    .all(|&b| b == 0x5a)
            );
            crate::Rimalloc.deallocate(resized.cast(), new_layout);
        }
    })
    .join()
    .unwrap();
}

#[cfg(all(feature = "guarded", not(miri)))]
#[test]
fn guarded_sampling_skips_the_inner_allocation_of_an_over_aligned_request() {
    use core::alloc::Layout;

    let _guard = GUARDED_OPTION_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    std::thread::spawn(|| unsafe {
        crate::allocator::init::mi_thread_init();
        let theap = crate::allocator::init::_mi_theap_default();
        assert!(!theap.is_null());
        // The request is below the guarded range, but the over-allocation
        // that aligns it (`size + align - 1`) is inside it.
        (*theap).guarded =
            crate::internal::guarded::GuardedSampler::from_clamped(4150, 131_072, 1, 1);

        let layout = Layout::from_size_align(4100, 64).unwrap();
        for _ in 0..8 {
            let block = crate::Rimalloc.allocate(layout).unwrap();
            let p = block.as_ptr().cast::<u8>();
            assert_eq!(p as usize % 64, 0);
            p.write_bytes(0x5a, block.len());
            crate::Rimalloc.deallocate(block.cast(), layout);
        }
    })
    .join()
    .unwrap();
}

#[cfg(all(feature = "guarded", not(miri)))]
#[test]
fn guarded_precise_honors_explicit_alignment_for_unpadded_sizes() {
    use core::alloc::Layout;

    let _guard = GUARDED_OPTION_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let prev =
        crate::allocator::options::option_get(crate::allocator::options::OptionId::GuardedPrecise);
    crate::allocator::options::option_set_enabled(
        crate::allocator::options::OptionId::GuardedPrecise,
        true,
    );
    let result = std::thread::spawn(|| unsafe {
        crate::allocator::init::mi_thread_init();
        let theap = crate::allocator::init::_mi_theap_default();
        assert!(!theap.is_null());
        (*theap).guarded = crate::internal::guarded::GuardedSampler::from_clamped(1, 4096, 1, 1);

        // Unpadded sizes where `align <= 16 && align <= size && size % align != 0`
        // must still return properly aligned pointers (both Rust and C API).
        for &(size, align) in &[(12usize, 8usize), (17, 16), (19, 4), (25, 8)] {
            let layout = Layout::from_size_align(size, align).unwrap();
            let b = crate::Rimalloc.allocate_zeroed(layout).unwrap();
            assert_eq!(b.as_ptr().cast::<u8>() as usize % align, 0);
            let shrink_l = Layout::from_size_align(size.saturating_sub(5).max(1), align).unwrap();
            let s = crate::Rimalloc.shrink(b.cast(), layout, shrink_l).unwrap();
            assert_eq!(s.as_ptr().cast::<u8>() as usize % align, 0);
            crate::Rimalloc.deallocate(s.cast(), shrink_l);

            let c_ptr = crate::__capi::alloc(size, align);
            assert!(!c_ptr.is_null());
            assert_eq!(c_ptr as usize % align, 0);
            crate::__capi::free_sized(c_ptr, size, align);
        }

        // Reallocating an unaligned guarded pointer (`align = 1`, odd address)
        // with explicit `align = 16` must realign instead of keeping the odd pointer.
        let unaligned = crate::__capi::alloc(17, 1);
        assert!(!unaligned.is_null());
        let realigned = crate::__capi::realloc(unaligned, 16, 16);
        assert!(!realigned.is_null());
        assert_eq!(realigned as usize % 16, 0);
        crate::__capi::free_sized(realigned, 16, 16);
    })
    .join();
    crate::allocator::options::option_set(
        crate::allocator::options::OptionId::GuardedPrecise,
        prev,
    );
    result.unwrap();
}

#[cfg(all(feature = "guarded", unix, not(miri)))]
#[test]
fn first_aligned_allocation_on_fresh_thread_handles_guarded_sampling() {
    let _guard = GUARDED_OPTION_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let prev_rate = crate::allocator::options::option_get(
        crate::allocator::options::OptionId::GuardedSampleRate,
    );
    let prev_min =
        crate::allocator::options::option_get(crate::allocator::options::OptionId::GuardedMin);
    let prev_max =
        crate::allocator::options::option_get(crate::allocator::options::OptionId::GuardedMax);

    let empty_before = sentinel_state(empty());

    // Case 1: requested size (4100) is below `GuardedMin` (4150), while the
    // internal over-allocation (`4100 + 64 - 1 = 4163`) is inside the guarded
    // range. Even on an uninitialized thread heap, inner guarded sampling must
    // be suspended so the returned block is writable for its full 4100 bytes.
    crate::allocator::options::option_set(crate::allocator::options::OptionId::GuardedMin, 4150);
    crate::allocator::options::option_set(crate::allocator::options::OptionId::GuardedMax, 131_072);
    crate::allocator::options::option_set(
        crate::allocator::options::OptionId::GuardedSampleRate,
        1,
    );
    let overalloc_failure = first_alloc_on_fresh_thread(
        |_| unsafe {
            let p = crate::allocator::aligned::mi_malloc_aligned(4100, 64);
            if !p.is_null() && (p as usize).is_multiple_of(64) {
                ptr::write_bytes(p.cast::<u8>(), 0x5a, 4100);
                p
            } else {
                if !p.is_null() {
                    mi_free(p);
                }
                ptr::null_mut()
            }
        },
        false,
    );

    // Case 2: requested size (64) is inside `[GuardedMin, GuardedMax]` with
    // sample rate 1; the first aligned allocation on a fresh thread must
    // initialize its thread heap before sampling so it receives a guarded block.
    crate::allocator::options::option_set(crate::allocator::options::OptionId::GuardedMin, 1);
    let sampled_failure = first_alloc_on_fresh_thread(
        |_| unsafe {
            let p = crate::allocator::aligned::mi_malloc_aligned(64, 32);
            if !p.is_null()
                && (p as usize).is_multiple_of(32)
                && crate::allocator::page::mi_page_has_interior_pointers(
                    crate::allocator::page_map::_mi_ptr_page(p),
                )
            {
                p
            } else {
                if !p.is_null() {
                    mi_free(p);
                }
                ptr::null_mut()
            }
        },
        false,
    );

    crate::allocator::options::option_set(
        crate::allocator::options::OptionId::GuardedSampleRate,
        prev_rate,
    );
    crate::allocator::options::option_set(
        crate::allocator::options::OptionId::GuardedMax,
        prev_max,
    );
    crate::allocator::options::option_set(
        crate::allocator::options::OptionId::GuardedMin,
        prev_min,
    );

    assert_eq!(overalloc_failure, None);
    assert_eq!(sampled_failure, None);
    assert_eq!(sentinel_state(empty()), empty_before);
}

#[cfg(all(feature = "guarded", not(miri)))]
#[test]
fn guarded_zeroed_realloc_returns_zeros_and_large_guarded_places_guard_page_tightly() {
    use core::alloc::Layout;

    let _guard = GUARDED_OPTION_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let prev_precise =
        crate::allocator::options::option_get(crate::allocator::options::OptionId::GuardedPrecise);

    let result = std::thread::spawn(|| unsafe {
        crate::allocator::init::mi_thread_init();
        let theap = crate::allocator::init::_mi_theap_default();
        assert!(!theap.is_null());

        // Regression: zeroed realloc of guarded allocations must never leak
        // `0xDE` padding fill bytes into the newly grown tail on fresh pages.
        (*theap).guarded =
            crate::internal::guarded::GuardedSampler::from_clamped(16_384, 4 * 1024 * 1024, 1, 1);
        for &target_size in &[22_000usize, 115_000, 215_000] {
            let old_layout = Layout::from_size_align(64, 8).unwrap();
            let new_layout = Layout::from_size_align(target_size, 8).unwrap();
            let block = crate::Rimalloc.allocate_zeroed(old_layout).unwrap();
            block.as_ptr().cast::<u8>().write_bytes(0xAB, 64);
            let grown = crate::Rimalloc
                .grow_zeroed(block.cast(), old_layout, new_layout)
                .unwrap();
            let slice = core::slice::from_raw_parts(grown.as_ptr().cast::<u8>(), target_size);
            assert!(slice[..64].iter().all(|&b| b == 0xAB));
            assert!(
                slice[64..].iter().all(|&b| b == 0),
                "non-zero byte in zeroed guarded realloc tail for size={target_size}"
            );
            crate::Rimalloc.deallocate(grown.cast(), new_layout);
        }

        // Regression: huge guarded allocations (>= 2 MiB) and `GuardedPrecise=1`
        // allocations near large bin edges must not clamp offset to 64 KiB.
        let huge_size = 2 * 1024 * 1024;
        let huge_layout = Layout::from_size_align(huge_size, 16).unwrap();
        let huge = crate::Rimalloc.allocate(huge_layout).unwrap();
        assert_eq!(
            crate::allocator::free::mi_usable_size(huge.as_ptr().cast()),
            huge_size
        );
        crate::Rimalloc.deallocate(huge.cast(), huge_layout);

        crate::allocator::options::option_set_enabled(
            crate::allocator::options::OptionId::GuardedPrecise,
            true,
        );
        for &edge_size in &[454_641usize, 442_353] {
            let edge_layout = Layout::from_size_align(edge_size, 1).unwrap();
            let edge = crate::Rimalloc.allocate(edge_layout).unwrap();
            assert_eq!(
                crate::allocator::free::mi_usable_size(edge.as_ptr().cast()),
                edge_size
            );
            crate::Rimalloc.deallocate(edge.cast(), edge_layout);
        }
    })
    .join();

    crate::allocator::options::option_set(
        crate::allocator::options::OptionId::GuardedPrecise,
        prev_precise,
    );
    result.unwrap();
}

/// Regression property: guarded zero-size and aligned allocations / reallocations
/// (under both `GuardedPrecise=0` and `GuardedPrecise=1`) must never return the
/// trailing `PROT_NONE` guard page (`p == guard_page`), must be writable for at
/// least `max(size, 1)` bytes, must satisfy alignment, and must free cleanly.
#[cfg(feature = "guarded")]
#[test]
fn prop_guarded_zero_size_and_aligned_alloc_realloc_never_return_guard_page() {
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    let prev_precise =
        crate::allocator::options::option_get(crate::allocator::options::OptionId::GuardedPrecise);

    let result = std::thread::spawn(|| unsafe {
        crate::allocator::init::mi_thread_init();
        let theap = crate::allocator::init::_mi_theap_default();
        assert!(!theap.is_null());

        for precise in [false, true] {
            crate::allocator::options::option_set_enabled(
                crate::allocator::options::OptionId::GuardedPrecise,
                precise,
            );
            (*theap).guarded =
                crate::internal::guarded::GuardedSampler::from_clamped(0, 64 * 1024, 1, 1);

            let mut rng = StdRng::seed_from_u64(0x60A8_0001 ^ u64::from(precise));
            let alignments = [1usize, 2, 4, 8, 16, 32, 64, 128, 256, 4096];

            // Deterministic zero-size coverage across every alignment, including
            // `mi_malloc_aligned`, `mi_zalloc_aligned`, and aligned realloc-to-zero.
            for &align in &alignments {
                let p = crate::allocator::aligned::mi_malloc_aligned(0, align);
                assert!(!p.is_null());
                assert_eq!(p.addr() % align, 0);
                assert!(crate::allocator::free::mi_usable_size(p) >= 1);
                // Would SIGSEGV immediately if `p == guard_page` (`PROT_NONE`).
                *p.cast::<u8>() = 0x5A;
                crate::allocator::free::mi_free(p);

                let z = crate::allocator::aligned::mi_zalloc_aligned(0, align);
                assert!(!z.is_null());
                assert_eq!(z.addr() % align, 0);
                assert!(crate::allocator::free::mi_usable_size(z) >= 1);
                assert_eq!(*z.cast::<u8>(), 0);
                *z.cast::<u8>() = 0xA5;

                // Realloc to zero size (which writes `*block = 0` inside `theap_realloc_aligned_at`).
                let r = crate::allocator::aligned::realloc_aligned_with_usable(
                    z, 0, align, false, false,
                )
                .expect("guarded aligned realloc to zero must succeed");
                let rp = r.as_c_void();
                assert_eq!(rp.addr() % align, 0);
                assert!(crate::allocator::free::mi_usable_size(rp) >= 1);
                assert_eq!(*rp.cast::<u8>(), 0);
                crate::allocator::free::mi_free(rp);
            }

            // Randomized `(size, alignment)` pairs (including odd sizes and size 0).
            for _ in 0..64 {
                let align = alignments[rng.gen_range(0..alignments.len())];
                let size = match rng.gen_range(0..4) {
                    0 => 0,
                    1 => rng.gen_range(1..=31),
                    2 => rng.gen_range(32..=512),
                    _ => rng.gen_range(513..=4096),
                };
                let zero = rng.gen_bool(0.5);
                let p = if zero {
                    crate::allocator::aligned::mi_zalloc_aligned(size, align)
                } else {
                    crate::allocator::aligned::mi_malloc_aligned(size, align)
                };
                assert!(!p.is_null());
                assert_eq!(p.addr() % align, 0);
                let usable = crate::allocator::free::mi_usable_size(p);
                assert!(usable >= size.max(1));
                if zero && size > 0 {
                    assert!(
                        core::slice::from_raw_parts(p.cast::<u8>(), size)
                            .iter()
                            .all(|&b| b == 0)
                    );
                }
                p.cast::<u8>().write_bytes(0x3C, size.max(1));
                crate::allocator::free::mi_free(p);
            }
        }
    })
    .join();

    crate::allocator::options::option_set(
        crate::allocator::options::OptionId::GuardedPrecise,
        prev_precise,
    );
    result.unwrap();
}
