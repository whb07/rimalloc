use super::bins::direct_bin_from_size;
use super::*;
use crate::allocator::config::{BIN_HUGE, INTPTR_SIZE, SMALL_SIZE_MAX};
use crate::allocator::page::Page;
use crate::allocator::thread_heap::{ThreadHeap, ThreadScope};
use crate::test_pal::TestPal as P;
use core::ffi::c_void;
use core::mem::{MaybeUninit, size_of};
use core::ptr::NonNull;

/// Every generic allocation counts once toward C's maintenance interval, whichever entry,
/// size class, or page-search outcome it takes; maintenance runs exactly when the counter wraps.
#[test]
fn generic_allocations_keep_c_maintenance_cadence() {
    std::thread::spawn(|| unsafe {
        // Allocate the bookkeeping first: in test builds the global allocator is this one,
        // so growing a Vec inside the loop would add generic allocations of its own.
        let mut live = Vec::with_capacity(1000);
        let warm = malloc_generic::<P>(None, 16, false).expect("warmup alloc");
        crate::allocator::free::free::<P>(warm.as_c_void());
        let theap = crate::allocator::init::default_theap::<P>();
        assert!(theap.as_ref().is_initialized());
        let theap_raw = theap.as_ptr();
        let interval = crate::allocator::policy::CompatPolicy::generic_maintenance_interval().get();
        let mut expected = ThreadHeapPtr::new_unchecked(theap_raw)
            .as_ref()
            .generic_count();
        let mut collect_count = ThreadHeapPtr::new_unchecked(theap_raw)
            .as_ref()
            .generic_collect_count();
        for i in 1..=2500usize {
            let size = [8192, 16384, 3000, 0, 4096, 1500, 65536][i % 7];
            let zero = i % 11 == 0;
            let p = if i % 5 == 0 {
                let padded = if size == 0 {
                    crate::allocator::scalar::RequestedSize::new(
                        crate::allocator::scalar::RequestedSize::MIN_ZERO_SIZE,
                    )
                    .padded_unchecked()
                } else {
                    crate::allocator::scalar::PaddedSize::new_unchecked(size)
                };
                let layout = crate::allocator::layout::LayoutRequest::from_padded_unchecked(
                    padded,
                    crate::allocator::layout::Zeroed::from_bool(zero),
                );
                let scope = crate::allocator::thread_heap::ThreadScope::new();
                crate::allocator::thread_heap::HeapToken::new(
                    crate::allocator::thread_heap::ThreadHeapLocal::new_unchecked(&scope, theap),
                )
                .malloc_generic_request::<P>(layout, None)
            } else {
                malloc_generic::<P>(Some(theap), size, zero)
            };
            let block = p.unwrap_or_else(|| panic!("allocation {i} of {size} bytes failed"));
            let p = block.as_c_void();
            // Keep a third live so pages fill and later searches miss or take fresh pages.
            if i % 3 == 0 {
                live.push(p);
            } else {
                crate::allocator::free::free::<P>(p);
            }
            expected += 1;
            let wrapped = expected >= interval;
            if wrapped {
                expected = 0;
            }
            assert_eq!(
                ThreadHeapPtr::new_unchecked(theap_raw)
                    .as_ref()
                    .generic_count(),
                expected,
                "generic count after allocation {i}"
            );
            let now = ThreadHeapPtr::new_unchecked(theap_raw)
                .as_ref()
                .generic_collect_count();
            assert_eq!(
                now != collect_count,
                wrapped,
                "generic_collect_count changed off-cadence at allocation {i}"
            );
            collect_count = now;
        }
        for p in live {
            crate::allocator::free::free::<P>(p);
        }
        let empty = crate::allocator::init::empty_theap();
        let before = empty.as_ref().generic_count();
        let p = malloc_generic::<P>(Some(empty), 8192, false).expect("empty sentinel alloc");
        crate::allocator::free::free::<P>(p.as_c_void());
        assert_eq!(
            empty.as_ref().generic_count(),
            before,
            "the empty sentinel must not be counted"
        );
    })
    .join()
    .unwrap();
}

const LARGE_WSIZE_MAX_FOR_BIN_TEST: usize = (4 * 1024 * 1024) / INTPTR_SIZE;

fn upstream_bin4(size: usize) -> u8 {
    let wsize = crate::internal::words_for_bytes(size);
    if wsize <= 1 {
        return 1;
    }
    if wsize <= 8 {
        return ((wsize + 1) & !1) as u8;
    }
    if wsize > LARGE_WSIZE_MAX_FOR_BIN_TEST {
        return BIN_HUGE as u8;
    }

    let b = wsize.ilog2() as u8;
    ((b << 1) + ((wsize >> (b - 1)) & 0x01) as u8) + 3
}

/// An owner free is reused by the next allocation of its size (LIFO), and
/// `calloc` still zeroes it although its page's free list was fresh before.
#[test]
fn owner_frees_are_reused_first_and_calloc_still_zeroes() {
    std::thread::spawn(|| {
        // SAFETY: every block is allocated and freed once on this thread and written only
        // while allocated.
        unsafe {
            // A block sampled as guarded is not the block the next allocation reuses.
            #[cfg(feature = "guarded")]
            {
                crate::allocator::init::thread_init::<P>();
                (*crate::allocator::init::default_theap::<P>()
                    .as_ref()
                    .guarded_ptr())
                .set_sample_rate(0);
            }
            let live: [*mut c_void; 8] =
                core::array::from_fn(|_| crate::allocator::alloc::malloc::<P>(48));
            let reused = live[3];
            ptr::write_bytes(reused.cast::<u8>(), 0xAB, 48);
            crate::allocator::free::free::<P>(reused);
            let p = crate::allocator::alloc::calloc::<P>(1, 48);
            assert_eq!(p, reused);
            assert!((0..48).all(|i| *p.cast::<u8>().add(i) == 0));
            crate::allocator::free::free::<P>(p);
            assert_eq!(crate::allocator::alloc::malloc::<P>(48), reused);
            crate::allocator::free::free::<P>(reused);
            for (i, block) in live.into_iter().enumerate() {
                if i != 3 {
                    crate::allocator::free::free::<P>(block);
                }
            }
        }
    })
    .join()
    .unwrap();
}

#[test]
fn bin_classification_characterization_retains_huge_bounds() {
    let mut last_bin = 0usize;
    let mut transitions = 0usize;
    for wsize in 1..=((4 * 1024 * 1024) / 8 + 1024) {
        let size = wsize * INTPTR_SIZE;
        let bin = bins::bin_index_for_size(size);
        let alt_bin = upstream_bin4(size);
        assert!(alt_bin <= BIN_HUGE as u8);
        if bin != last_bin {
            transitions += 1;
            last_bin = bin;
        }
    }
    assert!(transitions > 0);
}

#[test]
fn queue_validator_and_selector_cover_normal_huge_and_full_queues() {
    let scope = ThreadScope::new();
    let mut theap = MaybeUninit::<ThreadHeap>::zeroed();
    let mut normal_page = MaybeUninit::<Page>::zeroed();
    let mut huge_page = MaybeUninit::<Page>::zeroed();
    let mut full_page = MaybeUninit::<Page>::zeroed();

    // SAFETY: the stack-local heap receives the allocator's initialized fixed queue table.
    // All three stack-local pages remain live and initialize exactly the owner, classification,
    // geometry, and null link fields read by validation and selection. Queue endpoint/count
    // mutations are exclusive, and the fixture performs no callback, relink, metadata mutation,
    // or teardown during each read-only validation/selection.
    unsafe {
        let theap_raw = theap.as_mut_ptr();
        ThreadHeapPtr::new_unchecked(theap_raw).init_queues_for_test();
        let owner = crate::allocator::thread_heap::ThreadHeapLocal::new_unchecked(
            &scope,
            crate::allocator::thread_heap::ThreadHeapPtr::new_unchecked(theap_raw),
        );

        let block_size = crate::allocator::scalar::BlockSize::new_unchecked(64);
        let normal_queue = owner.page_queue(bin_from_block_size(block_size));
        assert!(page_queue_is_valid(owner, normal_queue));

        let thread_id = crate::allocator::page::ThreadId::new(0x1000)
            .expect("fixture thread id must not overlap page flag bits");
        let normal_raw = normal_page.as_mut_ptr();
        (*normal_raw).theap.set(NonNull::new(theap_raw));
        (*normal_raw).block_size = block_size.get();
        let normal = PagePtr::new_unchecked(normal_raw);
        normal.thread_id_cell().store_raw(
            crate::allocator::page::PageThreadId::from_parts(
                crate::allocator::page::PageOwnerId::Thread(thread_id),
                crate::allocator::page::PageFlags::new(0).expect("zero page flags"),
            )
            .raw(),
        );
        normal.set_queue_prev(None);
        normal.set_queue_next(None);
        normal_queue.as_ref().set_first(Some(normal));
        normal_queue.as_ref().set_last(Some(normal));
        normal_queue.as_ref().set_count(1);
        assert!(page_queue_is_valid(owner, normal_queue));
        assert_eq!(normal.as_live().bin(), bin_from_block_size(block_size));
        assert_eq!(owner.ptr().page_queue_of(normal), normal_queue);
        assert_eq!(normal.queue(), normal_queue);

        let huge_queue = owner.page_queue(Bin::HUGE);
        let huge_block_size = crate::allocator::scalar::BlockSize::new_unchecked(
            LARGE_MAX_OBJ_SIZE + size_of::<usize>(),
        );
        let huge_raw = huge_page.as_mut_ptr();
        (*huge_raw).theap.set(NonNull::new(theap_raw));
        (*huge_raw).reserved = 1;
        (*huge_raw).block_size = huge_block_size.get();
        let huge = PagePtr::new_unchecked(huge_raw);
        huge.thread_id_cell().store_raw(
            crate::allocator::page::PageThreadId::from_parts(
                crate::allocator::page::PageOwnerId::Thread(thread_id),
                crate::allocator::page::PageFlags::new(0).expect("zero page flags"),
            )
            .raw(),
        );
        huge.set_queue_prev(None);
        huge.set_queue_next(None);
        huge_queue.as_ref().set_first(Some(huge));
        huge_queue.as_ref().set_last(Some(huge));
        huge_queue.as_ref().set_count(1);
        assert!(page_queue_is_valid(owner, huge_queue));
        assert_eq!(huge.as_live().bin().as_usize(), BIN_HUGE);
        assert_eq!(owner.ptr().page_queue_of(huge), huge_queue);
        assert_eq!(huge.queue(), huge_queue);

        let full_queue = owner.page_queue(Bin::FULL);
        let full_raw = full_page.as_mut_ptr();
        (*full_raw).theap.set(NonNull::new(theap_raw));
        (*full_raw).reserved = 1;
        (*full_raw).block_size = huge_block_size.get();
        let full = PagePtr::new_unchecked(full_raw);
        full.thread_id_cell().store_raw(
            crate::allocator::page::PageThreadId::from_parts(
                crate::allocator::page::PageOwnerId::Thread(thread_id),
                crate::allocator::page::PageFlags::IN_FULL_QUEUE,
            )
            .raw(),
        );
        full.set_queue_prev(None);
        full.set_queue_next(None);
        full_queue.as_ref().set_first(Some(full));
        full_queue.as_ref().set_last(Some(full));
        full_queue.as_ref().set_count(1);
        assert!(page_queue_is_valid(owner, full_queue));
        assert_eq!(full.as_live().bin().as_usize(), BIN_FULL);
        assert_eq!(owner.ptr().page_queue_of(full), full_queue);
        assert_eq!(full.queue(), full_queue);
    }
}

#[test]
fn const_bin_sizes_and_direct_cache_ranges_partition_small_bins() {
    let empty = crate::allocator::init::empty_theap();
    for bin in 0..BIN_HUGE {
        assert_eq!(
            Some(bins::bin_block_size(bin)),
            unsafe {
                empty
                    .as_ref()
                    .page_queue(Bin::new_unchecked(bin as u16))
                    .as_ref()
                    .block_size()
            }
            .map(crate::allocator::scalar::BlockSize::get)
        );
    }
    assert!(unsafe { empty.as_ref().page_queue(Bin::HUGE).as_ref().is_huge() });
    assert!(unsafe { empty.as_ref().page_queue(Bin::FULL).as_ref().is_full() });

    let max_direct = SMALL_SIZE_MAX / core::mem::size_of::<usize>();
    let mut covered = [false; crate::allocator::config::PAGES_DIRECT];
    for bin in 1..BIN_HUGE {
        let block_size = bins::bin_block_size(bin);
        if block_size > SMALL_SIZE_MAX {
            break;
        }
        if bins::bin_index_for_size(block_size) != bin {
            continue;
        }
        let end = direct_bin_from_size(block_size).as_usize();
        let start = bins::direct_cache_start(bin, end);
        assert!(start <= end);
        for (idx, slot) in covered.iter_mut().enumerate().take(end + 1).skip(start) {
            assert!(!*slot, "duplicate direct bin coverage at {idx}");
            assert_eq!(
                bins::bin_index_for_wsize(idx),
                bin,
                "direct slot {idx} should map to bin {bin}"
            );
            *slot = true;
        }
    }
    assert!(covered[..=max_direct].iter().all(|&c| c));
    assert!(covered[max_direct + 1..].iter().all(|&c| !c));
}
