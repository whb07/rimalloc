use super::public_malloc::mi_theap_malloc;
use super::*;
use crate::internal::mi_theap_is_initialized;

type Entry = unsafe fn(usize) -> *mut c_void;

fn empty() -> *mut mi_theap_t {
    ptr::addr_of_mut!(_mi_theap_empty)
}

fn empty_wrong() -> *mut mi_theap_t {
    ptr::addr_of_mut!(_mi_theap_empty_wrong)
}

// Every small entry point on the inline fast path. On a fresh thread both the default heap and
// the explicit `_mi_theap_empty` are the uninitialized empty sentinel.
const SMALL_ENTRIES: [(&str, Entry, bool); 5] = [
    ("mi_malloc", |n| mi_malloc(n), false),
    ("mi_zalloc", |n| mi_zalloc(n), true),
    ("mi_calloc", |n| mi_calloc(1, n), true),
    (
        "mi_theap_malloc(default)",
        |n| unsafe { mi_theap_malloc(_mi_theap_default(), n) },
        false,
    ),
    (
        "mi_theap_malloc(empty)",
        |n| unsafe { mi_theap_malloc(empty(), n) },
        false,
    ),
];

/// The fields the small path could plausibly write: any change means a sentinel was written.
fn sentinel_state(theap: *const mi_theap_t) -> [usize; 6] {
    // SAFETY: the sentinels are statics that live for the whole process.
    unsafe {
        [
            (*theap).heap as usize,
            (*theap).heartbeat as usize,
            (*theap).generic_count as usize,
            (*theap).page_count,
            (*theap).pages_free_direct[1] as usize,
            #[cfg(feature = "guarded")]
            (*theap).guarded_sample_count,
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
    let wrong_before = sentinel_state(empty_wrong());
    for (name, entry, zeroed) in SMALL_ENTRIES {
        assert_eq!(first_alloc_on_fresh_thread(entry, zeroed), None, "{name}");
    }
    assert_eq!(sentinel_state(empty()), empty_before);
    assert_eq!(sentinel_state(empty_wrong()), wrong_before);
}

#[test]
fn small_allocation_from_the_wrong_thread_sentinel_returns_null() {
    let before = sentinel_state(empty_wrong());
    let entries: [unsafe fn(*mut mi_theap_t, usize) -> *mut c_void; 1] =
        [|t, n| unsafe { mi_theap_malloc(t, n) }];
    for entry in entries {
        // SAFETY: the wrong-thread sentinel is a supported input; it resolves to no heap.
        assert!(unsafe { entry(empty_wrong(), 64) }.is_null());
    }
    assert_eq!(sentinel_state(empty_wrong()), before);
}

// The no-OS backend has no `errno`.
#[cfg(mi_os_process)]
#[test]
fn realloc_of_an_unallocatable_size_sets_enomem_and_keeps_the_block() {
    unsafe {
        let p = mi_malloc(32);
        assert!(!p.is_null());
        p.cast::<u8>().write_bytes(0x5a, 32);
        for zero in [false, true] {
            crate::prim::mi_set_errno(0);
            assert!(realloc_with_usable(p, usize::MAX, zero, false).0.is_null());
            assert_eq!(crate::prim::mi_get_errno(), crate::types::ENOMEM);
        }
        assert!(core::slice::from_raw_parts(p.cast::<u8>(), 32).iter().all(|&b| b == 0x5a));
        crate::allocator::free::mi_free(p);
    }
}

#[cfg(mi_os_process)]
#[test]
fn good_size_is_monotonic_and_huge_sizes_align_to_os_page() {
    unsafe { crate::allocator::init::mi_process_init() };
    let os_page = unsafe { crate::os::_mi_os_page_size() };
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
        let good = crate::allocator::page::bins::mi_good_size_typed(
            crate::core_types::RequestedSize::new(req),
        )
        .get();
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
        (*crate::allocator::init::_mi_theap_default()).guarded_sample_rate = 0;

        let heap = crate::allocator::heap::mi_heap_new();
        assert!(!heap.is_null());
        // The first allocation creates the heap's thread heap.
        assert!(!heap_alloc_with_usable(heap, 3000, false, ptr::null_mut()).is_null());
        let theap = crate::allocator::init::_mi_heap_theap_peek(heap);
        assert!(mi_theap_is_initialized(theap));
        (*theap).guarded_size_min = 1;
        (*theap).guarded_size_max = 131_072;
        (*theap).guarded_sample_rate = 1;
        (*theap).guarded_sample_count = 1;

        let mut block_size = 0;
        let mut guarded = Vec::new();
        for _ in 0..4 {
            let p = heap_alloc_with_usable(heap, 3000, false, ptr::null_mut());
            assert!(!p.is_null());
            let page = crate::internal::_mi_ptr_page(p);
            assert!(crate::internal::mi_page_has_interior_pointers(page));
            block_size = crate::internal::mi_page_block_size(page);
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

    let _guard = GUARDED_OPTION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::thread::spawn(|| unsafe {
        crate::allocator::init::mi_thread_init();
        let theap = crate::allocator::init::_mi_theap_default();
        assert!(!theap.is_null());
        (*theap).guarded_size_min = 1;
        (*theap).guarded_size_max = 131_072;
        (*theap).guarded_sample_rate = 1;
        (*theap).guarded_sample_count = 1;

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
                crate::Rimalloc.grow(block.cast(), layout, new_layout).unwrap()
            } else {
                crate::Rimalloc
                    .shrink(block.cast(), layout, new_layout)
                    .unwrap()
            };
            let q = resized.as_ptr().cast::<u8>();
            assert_eq!(q as usize % align, 0);
            let keep = size.min(new_size);
            assert!(core::slice::from_raw_parts(q, keep).iter().all(|&b| b == 0x5a));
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

    let _guard = GUARDED_OPTION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::thread::spawn(|| unsafe {
        crate::allocator::init::mi_thread_init();
        let theap = crate::allocator::init::_mi_theap_default();
        assert!(!theap.is_null());
        // The request is below the guarded range, but the over-allocation
        // that aligns it (`size + align - 1`) is inside it.
        (*theap).guarded_size_min = 4150;
        (*theap).guarded_size_max = 131_072;
        (*theap).guarded_sample_rate = 1;
        (*theap).guarded_sample_count = 1;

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

    let _guard = GUARDED_OPTION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let prev = crate::allocator::options::mi_option_get(
        crate::allocator::options::mi_option_t::mi_option_guarded_precise,
    );
    crate::allocator::options::mi_option_set_enabled(
        crate::allocator::options::mi_option_t::mi_option_guarded_precise,
        true,
    );
    let result = std::thread::spawn(|| unsafe {
        crate::allocator::init::mi_thread_init();
        let theap = crate::allocator::init::_mi_theap_default();
        assert!(!theap.is_null());
        (*theap).guarded_size_min = 1;
        (*theap).guarded_size_max = 4096;
        (*theap).guarded_sample_rate = 1;
        (*theap).guarded_sample_count = 1;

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
    crate::allocator::options::mi_option_set(
        crate::allocator::options::mi_option_t::mi_option_guarded_precise,
        prev,
    );
    result.unwrap();
}
