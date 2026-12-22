#[cfg(unix)]
use core::ffi::c_void;
#[cfg(any(unix, feature = "guarded"))]
use core::ptr;

#[cfg(any(unix, not(miri)))]
use rimalloc_core::__raw::alloc::malloc;
#[cfg(not(miri))]
use rimalloc_core::__raw::alloc::realloc_with_usable;
#[cfg(unix)]
use rimalloc_core::__raw::alloc::{calloc, zalloc};
#[cfg(any(unix, not(miri), feature = "guarded"))]
use rimalloc_core::__raw::free::free;
#[cfg(any(unix, feature = "guarded"))]
use rimalloc_core::__raw::init::default_theap;
#[cfg(unix)]
use rimalloc_core::__raw::init::empty_theap;
#[cfg(any(unix, feature = "guarded"))]
use rimalloc_core::__raw::thread_heap::ThreadHeapPtr;

#[cfg(any(unix, not(miri), feature = "guarded"))]
use crate::pal::ActivePal as P;

#[cfg(unix)]
type Entry = unsafe fn(usize) -> *mut c_void;

#[cfg(unix)]
fn empty() -> ThreadHeapPtr {
    empty_theap()
}

#[cfg(unix)]
const SMALL_ENTRIES: [(&str, Entry, bool); 5] = [
    ("malloc", |n| malloc::<P>(n), false),
    ("zalloc", |n| zalloc::<P>(n), true),
    ("calloc", |n| calloc::<P>(1, n), true),
    (
        "ThreadHeapPtr::alloc_fast(default)",
        |n| unsafe { default_theap::<P>().alloc_fast::<P, _>(n, false) },
        false,
    ),
    (
        "ThreadHeapPtr::alloc_fast(empty)",
        |n| unsafe { empty().alloc_fast::<P, _>(n, false) },
        false,
    ),
];

#[cfg(unix)]
fn sentinel_state(theap: ThreadHeapPtr) -> [usize; 5] {
    let raw = theap.as_ptr();
    unsafe {
        [
            theap
                .as_ref()
                .heap()
                .map_or(0, |heap| heap.as_ptr() as usize),
            ThreadHeapPtr::new_unchecked(raw).as_ref().generic_count() as usize,
            theap.as_ref().page_count(),
            theap
                .as_ref()
                .direct_page(rimalloc_core::__raw::scalar::DirectBin::new_unchecked(1))
                .as_ptr() as usize,
            #[cfg(feature = "guarded")]
            (*ThreadHeapPtr::new_unchecked(raw).as_ref().guarded_ptr()).sample_count(),
            #[cfg(not(feature = "guarded"))]
            0,
        ]
    }
}

#[cfg(unix)]
type FirstAlloc = (Entry, bool, Option<&'static str>);

#[cfg(unix)]
extern "C" fn first_alloc(arg: *mut c_void) -> *mut c_void {
    let (entry, zeroed, failure) = unsafe { &mut *arg.cast::<FirstAlloc>() };
    *failure = unsafe {
        if default_theap::<P>() != empty() {
            Some("thread heap already initialized")
        } else {
            let p = entry(64);
            if p.is_null() {
                Some("first allocation returned null")
            } else {
                let bytes = core::slice::from_raw_parts(p.cast::<u8>(), 64);
                let failure = if !default_theap::<P>().as_ref().is_initialized() {
                    Some("thread heap not initialized")
                } else if *zeroed && bytes.iter().any(|&b| b != 0) {
                    Some("memory not zeroed")
                } else {
                    None
                };
                ptr::write_bytes(p.cast::<u8>(), 0xAB, 64);
                free::<P>(p);
                failure
            }
        }
    };
    ptr::null_mut()
}

#[cfg(unix)]
fn first_alloc_on_fresh_thread(entry: Entry, zeroed: bool) -> Option<&'static str> {
    let mut run: FirstAlloc = (entry, zeroed, None);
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
fn first_small_allocation_on_a_thread_resolves_the_empty_sentinel() {
    let empty_before = sentinel_state(empty());
    for &(name, entry, zeroed) in &SMALL_ENTRIES {
        assert_eq!(first_alloc_on_fresh_thread(entry, zeroed), None, "{name}");
    }
    assert_eq!(sentinel_state(empty()), empty_before);
}

#[cfg(not(miri))]
#[test]
fn realloc_of_an_unallocatable_size_preserves_errno_and_keeps_the_block() {
    unsafe {
        let p = malloc::<P>(32);
        assert!(!p.is_null());
        p.cast::<u8>().write_bytes(0x5a, 32);
        for zero in [
            rimalloc_core::__raw::layout::Zeroed::No,
            rimalloc_core::__raw::layout::Zeroed::Yes,
        ] {
            crate::pal::set_errno(37);
            let expected = crate::pal::get_errno();
            assert!(
                realloc_with_usable::<P>(
                    p,
                    usize::MAX,
                    zero,
                    rimalloc_core::__raw::layout::ShrinkPolicy::MayShrink
                )
                .is_none()
            );
            assert_eq!(crate::pal::get_errno(), expected);
        }
        assert!(
            core::slice::from_raw_parts(p.cast::<u8>(), 32)
                .iter()
                .all(|&b| b == 0x5a)
        );
        free::<P>(p);
    }
}

/// `include/rimalloc.h` promises a unique, freeable block for size zero.
#[test]
fn c_bridge_size_zero_requests_return_distinct_freeable_blocks() {
    use crate::__capi as c;
    unsafe {
        let heap = c::heap_new();
        assert!(!heap.is_null());
        let a = c::alloc(0, 0);
        let b = c::zalloc(0, 16);
        let d = c::realloc(c::alloc(24, 0), 0, 0);
        let e = c::heap_alloc(heap, 0, 0);
        let f = c::heap_realloc(heap, c::heap_zalloc(heap, 24, 0), 0, 64);
        let all = [a, b, d, e, f];
        for (i, p) in all.iter().enumerate() {
            assert!(!p.is_null());
            assert!(all[..i].iter().all(|q| q != p));
        }
        assert_eq!(b as usize % 16, 0);
        assert_eq!(f as usize % 64, 0);
        assert!(c::alloc(8, 3).is_null());
        assert!(c::heap_realloc(core::ptr::null_mut(), core::ptr::null_mut(), 8, 0).is_null());
        for p in [a, b, d] {
            c::free(p);
        }
        c::heap_destroy(heap);
    }
}

#[cfg(all(feature = "guarded", not(miri)))]
#[test]
fn destroying_a_heap_with_guarded_blocks_leaves_its_pages_writable() {
    super::run_in_child(
        "RIMALLOC_TEST_GUARDED_DESTROY_CHILD",
        "host_tests::alloc::destroying_a_heap_with_guarded_blocks_leaves_its_pages_writable",
        || {
            std::thread::spawn(|| unsafe {
                rimalloc_core::__raw::init::thread_init::<P>();
                (*default_theap::<P>().as_ref().guarded_ptr()).set_sample_rate(0);

                let heap = rimalloc_core::__raw::heap::create::<P>();
                let heap_ptr = rimalloc_core::__raw::heap::HeapRef::new_unchecked(
                    rimalloc_core::__raw::heap::HeapPtr::new(heap).expect("heap::create succeeded"),
                );
                assert!(heap_ptr.alloc_with_usable::<P>(3000, false).is_some());
                let theap = heap_ptr.theap_peek::<P>().expect("heap has theap");
                assert!(theap.as_ref().is_initialized());
                *theap.as_ref().guarded_ptr() =
                    rimalloc_core::__raw::alloc::GuardedSampler::from_clamped(1, 131_072, 1, 1);

                let mut block_size = 0;
                let mut guarded = Vec::new();
                for _ in 0..4 {
                    let p = heap_ptr
                        .alloc_with_usable::<P>(3000, false)
                        .expect("guarded heap alloc")
                        .as_c_void();
                    let page = rimalloc_core::__raw::page_map::lookup::<P, _>(p).unwrap();
                    assert!(page.as_live().has_interior_pointers());
                    block_size = page.as_live().block_size().get();
                    guarded.push(p as usize);
                }
                rimalloc_core::__raw::heap::destroy::<P>(heap);

                let size = block_size - 64;
                let mut live = [ptr::null_mut::<u8>(); 1024];
                for q in &mut live {
                    if guarded.is_empty() {
                        break;
                    }
                    *q = malloc::<P>(size).cast();
                    assert!(!q.is_null());
                    q.write_bytes(0xa5, size);
                    guarded.retain(|&g| !(q.addr()..q.addr() + block_size).contains(&g));
                }
                assert!(
                    guarded.is_empty(),
                    "the destroyed heap's page was not reused, so this test covered nothing"
                );
                for q in live {
                    free::<P>(q.cast());
                }
            })
            .join()
            .unwrap();
        },
    );
}

#[cfg(all(feature = "guarded", not(miri)))]
#[test]
fn guarded_usable_size_excludes_guard_page_and_realloc_succeeds() {
    use core::alloc::Layout;

    let _options = rimalloc_core::__raw::options::OptionOverrides::<P>::lock();
    std::thread::spawn(|| unsafe {
        rimalloc_core::__raw::init::thread_init::<P>();
        let theap = default_theap::<P>().as_ptr();
        *ThreadHeapPtr::new_unchecked(theap).as_ref().guarded_ptr() =
            rimalloc_core::__raw::alloc::GuardedSampler::from_clamped(1, 131_072, 1, 1);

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
            let align = 1usize << (idx % 6);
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

    let _options = rimalloc_core::__raw::options::OptionOverrides::<P>::lock();
    std::thread::spawn(|| unsafe {
        rimalloc_core::__raw::init::thread_init::<P>();
        let theap = default_theap::<P>().as_ptr();
        *ThreadHeapPtr::new_unchecked(theap).as_ref().guarded_ptr() =
            rimalloc_core::__raw::alloc::GuardedSampler::from_clamped(4150, 131_072, 1, 1);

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

    let mut options = rimalloc_core::__raw::options::OptionOverrides::<P>::lock();
    options.set_enabled(
        rimalloc_core::__raw::options::OptionId::GuardedPrecise,
        true,
    );
    std::thread::spawn(|| unsafe {
        rimalloc_core::__raw::init::thread_init::<P>();
        let theap = default_theap::<P>().as_ptr();
        *ThreadHeapPtr::new_unchecked(theap).as_ref().guarded_ptr() =
            rimalloc_core::__raw::alloc::GuardedSampler::from_clamped(1, 4096, 1, 1);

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

        let unaligned = crate::__capi::alloc(17, 1);
        assert!(!unaligned.is_null());
        let realigned = crate::__capi::realloc(unaligned, 16, 16);
        assert!(!realigned.is_null());
        assert_eq!(realigned as usize % 16, 0);
        crate::__capi::free_sized(realigned, 16, 16);
    })
    .join()
    .unwrap();
}

#[cfg(all(feature = "guarded", unix, not(miri)))]
#[test]
fn first_aligned_allocation_on_fresh_thread_handles_guarded_sampling() {
    super::run_in_child(
        "RIMALLOC_TEST_GUARDED_FRESH_THREAD_CHILD",
        "host_tests::alloc::first_aligned_allocation_on_fresh_thread_handles_guarded_sampling",
        || {
            let mut options = rimalloc_core::__raw::options::OptionOverrides::<P>::lock();

            let empty_before = sentinel_state(empty());

            options.set(rimalloc_core::__raw::options::OptionId::GuardedMin, 4150);
            options.set(rimalloc_core::__raw::options::OptionId::GuardedMax, 131_072);
            options.set(
                rimalloc_core::__raw::options::OptionId::GuardedSampleRate,
                1,
            );
            let overalloc_failure = first_alloc_on_fresh_thread(
                |_| unsafe {
                    let p = rimalloc_core::__raw::alloc::aligned::alloc_aligned::<P>(4100, 64);
                    if !p.is_null() && (p as usize).is_multiple_of(64) {
                        ptr::write_bytes(p.cast::<u8>(), 0x5a, 4100);
                        p
                    } else {
                        if !p.is_null() {
                            free::<P>(p);
                        }
                        ptr::null_mut()
                    }
                },
                false,
            );

            options.set(rimalloc_core::__raw::options::OptionId::GuardedMin, 1);
            let sampled_failure = first_alloc_on_fresh_thread(
                |_| unsafe {
                    let p = rimalloc_core::__raw::alloc::aligned::alloc_aligned::<P>(64, 32);
                    if !p.is_null()
                        && (p as usize).is_multiple_of(32)
                        && rimalloc_core::__raw::page_map::lookup::<P, _>(p)
                            .is_some_and(|page| page.as_live().has_interior_pointers())
                    {
                        p
                    } else {
                        if !p.is_null() {
                            free::<P>(p);
                        }
                        ptr::null_mut()
                    }
                },
                false,
            );

            assert_eq!(overalloc_failure, None);
            assert_eq!(sampled_failure, None);
            assert_eq!(sentinel_state(empty()), empty_before);
        },
    );
}

#[cfg(all(feature = "guarded", not(miri)))]
#[test]
fn guarded_zeroed_realloc_returns_zeros_and_large_guarded_places_guard_page_tightly() {
    use core::alloc::Layout;

    std::thread::spawn(|| unsafe {
        let mut options = rimalloc_core::__raw::options::OptionOverrides::<P>::lock();
        rimalloc_core::__raw::init::thread_init::<P>();
        let theap = default_theap::<P>().as_ptr();

        *ThreadHeapPtr::new_unchecked(theap).as_ref().guarded_ptr() =
            rimalloc_core::__raw::alloc::GuardedSampler::from_clamped(
                16_384,
                4 * 1024 * 1024,
                1,
                1,
            );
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

        let huge_size = 2 * 1024 * 1024;
        let huge_layout = Layout::from_size_align(huge_size, 16).unwrap();
        let huge = crate::Rimalloc.allocate(huge_layout).unwrap();
        assert_eq!(
            rimalloc_core::__raw::free::usable_size::<P>(huge.as_ptr().cast()),
            huge_size
        );
        crate::Rimalloc.deallocate(huge.cast(), huge_layout);

        options.set_enabled(
            rimalloc_core::__raw::options::OptionId::GuardedPrecise,
            true,
        );
        for &edge_size in &[454_641usize, 442_353] {
            let edge_layout = Layout::from_size_align(edge_size, 1).unwrap();
            let edge = crate::Rimalloc.allocate(edge_layout).unwrap();
            assert_eq!(
                rimalloc_core::__raw::free::usable_size::<P>(edge.as_ptr().cast()),
                edge_size
            );
            crate::Rimalloc.deallocate(edge.cast(), edge_layout);
        }
    })
    .join()
    .unwrap();
}

#[cfg(feature = "guarded")]
#[test]
fn prop_guarded_zero_size_and_aligned_alloc_realloc_never_return_guard_page() {
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    std::thread::spawn(|| unsafe {
        let mut options = rimalloc_core::__raw::options::OptionOverrides::<P>::lock();
        rimalloc_core::__raw::init::thread_init::<P>();
        let theap = default_theap::<P>().as_ptr();

        for precise in [false, true] {
            options.set_enabled(
                rimalloc_core::__raw::options::OptionId::GuardedPrecise,
                precise,
            );
            *ThreadHeapPtr::new_unchecked(theap).as_ref().guarded_ptr() =
                rimalloc_core::__raw::alloc::GuardedSampler::from_clamped(0, 64 * 1024, 1, 1);

            let mut rng = StdRng::seed_from_u64(0x60A8_0001 ^ u64::from(precise));
            let alignments = [1usize, 2, 4, 8, 16, 32, 64, 128, 256, 4096];

            for &align in &alignments {
                let p = rimalloc_core::__raw::alloc::aligned::alloc_aligned::<P>(0, align);
                assert!(!p.is_null());
                assert_eq!(p.addr() % align, 0);
                assert!(rimalloc_core::__raw::free::usable_size::<P>(p) >= 1);
                *p.cast::<u8>() = 0x5A;
                free::<P>(p);

                let z = rimalloc_core::__raw::alloc::aligned::zalloc_aligned::<P>(0, align);
                assert!(!z.is_null());
                assert_eq!(z.addr() % align, 0);
                assert!(rimalloc_core::__raw::free::usable_size::<P>(z) >= 1);
                assert_eq!(*z.cast::<u8>(), 0);
                *z.cast::<u8>() = 0xA5;

                let r = rimalloc_core::__raw::alloc::aligned::realloc_aligned_with_usable::<P>(
                    z,
                    0,
                    align,
                    rimalloc_core::__raw::layout::Zeroed::No,
                    rimalloc_core::__raw::layout::ShrinkPolicy::MayShrink,
                )
                .expect("guarded aligned realloc to zero must succeed");
                let rp = r.as_c_void();
                assert_eq!(rp.addr() % align, 0);
                assert!(rimalloc_core::__raw::free::usable_size::<P>(rp) >= 1);
                assert_eq!(*rp.cast::<u8>(), 0);
                free::<P>(rp);
            }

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
                    rimalloc_core::__raw::alloc::aligned::zalloc_aligned::<P>(size, align)
                } else {
                    rimalloc_core::__raw::alloc::aligned::alloc_aligned::<P>(size, align)
                };
                assert!(!p.is_null());
                assert_eq!(p.addr() % align, 0);
                let usable = rimalloc_core::__raw::free::usable_size::<P>(p);
                assert!(usable >= size.max(1));
                if zero && size > 0 {
                    assert!(
                        core::slice::from_raw_parts(p.cast::<u8>(), size)
                            .iter()
                            .all(|&b| b == 0)
                    );
                }
                p.cast::<u8>().write_bytes(0x3C, size.max(1));
                free::<P>(p);
            }
        }
    })
    .join()
    .unwrap();
}

#[cfg(all(feature = "guarded", not(miri)))]
#[test]
fn guarded_huge_zeroed_realloc_stays_within_page_map_registration() {
    let result = std::thread::spawn(|| unsafe {
        rimalloc_core::__raw::init::thread_init::<P>();
        let theap = default_theap::<P>().as_ptr();
        *ThreadHeapPtr::new_unchecked(theap).as_ref().guarded_ptr() =
            rimalloc_core::__raw::alloc::GuardedSampler::from_clamped(
                0,
                64 * rimalloc_core::__raw::config::MIB,
                1,
                1,
            );

        let huge_size = 32 * rimalloc_core::__raw::config::MIB;

        let p = malloc::<P>(64);
        assert!(!p.is_null());
        p.cast::<u8>().write_bytes(0x5A, 64);

        let outcome = realloc_with_usable::<P>(
            p,
            huge_size,
            rimalloc_core::__raw::layout::Zeroed::Yes,
            rimalloc_core::__raw::layout::ShrinkPolicy::KeepInPlace,
        )
        .expect("32 MiB guarded zeroed realloc must succeed");
        let grown = outcome.as_c_void();
        assert!(rimalloc_core::__raw::page_map::lookup::<P, _>(grown).is_some());
        assert!(rimalloc_core::__raw::free::usable_size::<P>(grown) >= huge_size);
        let bytes = core::slice::from_raw_parts(grown.cast::<u8>(), huge_size);
        assert!(bytes[..64].iter().all(|&b| b == 0x5A));
        assert_eq!(bytes[64], 0);
        assert_eq!(bytes[huge_size - 1], 0);
        free::<P>(grown);

        let a = rimalloc_core::__raw::alloc::aligned::alloc_aligned::<P>(64, 32 * 1024);
        assert!(!a.is_null());
        let old_aligned_usable = rimalloc_core::__raw::free::usable_size::<P>(a);
        assert!(old_aligned_usable >= 64);
        a.cast::<u8>().write_bytes(0xA5, 64);

        let aligned_outcome =
            rimalloc_core::__raw::alloc::aligned::realloc_aligned_with_usable::<P>(
                a,
                huge_size,
                32 * 1024,
                rimalloc_core::__raw::layout::Zeroed::Yes,
                rimalloc_core::__raw::layout::ShrinkPolicy::KeepInPlace,
            )
            .expect("32 MiB aligned guarded zeroed realloc must succeed");
        let aligned_grown = aligned_outcome.as_c_void();
        assert_eq!(aligned_grown.addr() % (32 * 1024), 0);
        assert!(rimalloc_core::__raw::page_map::lookup::<P, _>(aligned_grown).is_some());
        assert!(rimalloc_core::__raw::free::usable_size::<P>(aligned_grown) >= huge_size);
        let aligned_bytes = core::slice::from_raw_parts(aligned_grown.cast::<u8>(), huge_size);
        assert!(aligned_bytes[..64].iter().all(|&b| b == 0xA5));
        assert_eq!(aligned_bytes[old_aligned_usable], 0);
        assert_eq!(aligned_bytes[huge_size - 1], 0);
        free::<P>(aligned_grown);
    })
    .join();
    result.unwrap();
}
