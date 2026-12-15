use super::*;
use crate::allocator::stats::MI_BIN_HUGE;
use crate::types::MI_INTPTR_SIZE;
use core::ffi::c_void;
use core::mem::{MaybeUninit, size_of};

/// Every generic allocation counts once toward C's maintenance interval, whichever entry,
/// size class, or page-search outcome it takes; maintenance (and the deferred-free
/// heartbeat) runs exactly when the counter wraps.
#[test]
fn generic_allocations_keep_c_maintenance_cadence() {
    std::thread::spawn(|| unsafe {
        // Allocate the bookkeeping first: in test builds the global allocator is this one,
        // so growing a Vec inside the loop would add generic allocations of its own.
        let mut live = Vec::with_capacity(1000);
        let warm = _mi_malloc_generic(ptr::null_mut(), 16, 0).expect("warmup alloc");
        crate::allocator::free::mi_free(warm.as_c_void());
        let theap = crate::allocator::init::_mi_theap_default();
        assert!(mi_theap_is_initialized(theap));
        let interval = crate::allocator::policy::CompatPolicy::generic_maintenance_interval().get();
        let mut expected = (*theap).generic_count;
        let mut heartbeat = (*theap).heartbeat;
        for i in 1..=2500usize {
            let size = [8192, 16384, 3000, 0, 4096, 1500, 65536][i % 7];
            let zero = usize::from(i % 11 == 0);
            let p = if i % 5 == 0 {
                let padded = if size == 0 {
                    crate::types::RequestedSize::new(crate::types::RequestedSize::MIN_ZERO_SIZE)
                        .padded_unchecked()
                } else {
                    crate::types::PaddedSize::new_unchecked(size)
                };
                let flags = crate::types::MallocGenericFlags::from_raw(zero);
                let layout =
                    crate::types::LayoutRequest::from_padded_unchecked(padded, flags.zeroed());
                _mi_malloc_generic_typed(
                    crate::types::ThreadHeapPtr::new_unchecked(theap),
                    layout,
                    flags,
                )
            } else {
                _mi_malloc_generic(theap, size, zero)
            };
            let block = p.unwrap_or_else(|| panic!("allocation {i} of {size} bytes failed"));
            let p = block.as_c_void();
            // Keep a third live so pages fill and later searches miss or take fresh pages.
            if i % 3 == 0 {
                live.push(p);
            } else {
                crate::allocator::free::mi_free(p);
            }
            expected += 1;
            let wrapped = expected >= interval;
            if wrapped {
                expected = 0;
            }
            assert_eq!(
                (*theap).generic_count,
                expected,
                "generic count after allocation {i}"
            );
            let now = (*theap).heartbeat;
            assert_eq!(
                now != heartbeat,
                wrapped,
                "heartbeat changed off-cadence at allocation {i}"
            );
            heartbeat = now;
        }
        for p in live {
            crate::allocator::free::mi_free(p);
        }
        let empty = crate::allocator::init::THEAP_EMPTY.as_ptr();
        let before = (*empty).generic_count;
        let p = _mi_malloc_generic(empty, 8192, 0).expect("empty sentinel alloc");
        crate::allocator::free::mi_free(p.as_c_void());
        assert_eq!(
            (*empty).generic_count,
            before,
            "the empty sentinel must not be counted"
        );
    })
    .join()
    .unwrap();
}

const LARGE_WSIZE_MAX_FOR_BIN_TEST: usize = (4 * 1024 * 1024) / MI_INTPTR_SIZE;

fn upstream_bin4(size: usize) -> u8 {
    let wsize = _mi_wsize_from_size(size);
    if wsize <= 1 {
        return 1;
    }
    if cfg!(target_pointer_width = "32") && wsize <= 4 {
        return ((wsize + 1) & !1) as u8;
    }
    if cfg!(target_pointer_width = "64") && wsize <= 8 {
        return ((wsize + 1) & !1) as u8;
    }
    if !cfg!(any(
        target_pointer_width = "32",
        target_pointer_width = "64"
    )) && wsize <= 8
    {
        return wsize as u8;
    }
    if wsize > LARGE_WSIZE_MAX_FOR_BIN_TEST {
        return MI_BIN_HUGE as u8;
    }

    let b = wsize.ilog2() as u8;
    ((b << 1) + ((wsize >> (b - 1)) & 0x01) as u8) + 3
}

/// An owner free is reused by the next allocation of its size (LIFO, `UPSTREAM_DIFF.md`), and
/// `calloc` still zeroes it although its page's free list was fresh before.
#[test]
fn owner_frees_are_reused_first_and_calloc_still_zeroes() {
    std::thread::spawn(|| {
        // SAFETY: every block is allocated and freed once on this thread and written only
        // while allocated.
        unsafe {
            let live: [*mut c_void; 8] =
                core::array::from_fn(|_| crate::allocator::alloc::mi_malloc(48));
            let reused = live[3];
            ptr::write_bytes(reused.cast::<u8>(), 0xAB, 48);
            crate::allocator::free::mi_free(reused);
            let p = crate::allocator::alloc::mi_calloc(1, 48);
            assert_eq!(p, reused);
            assert!((0..48).all(|i| *p.cast::<u8>().add(i) == 0));
            crate::allocator::free::mi_free(p);
            assert_eq!(crate::allocator::alloc::mi_malloc(48), reused);
            crate::allocator::free::mi_free(reused);
            for (i, block) in live.into_iter().enumerate() {
                if i != 3 {
                    crate::allocator::free::mi_free(block);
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
        let size = wsize * MI_INTPTR_SIZE;
        let bin = bins::mi_bin_impl(size);
        let alt_bin = upstream_bin4(size);
        assert!(alt_bin <= MI_BIN_HUGE as u8);
        if bin != last_bin {
            transitions += 1;
            last_bin = bin;
        }
    }
    assert!(transitions > 0);
}

#[test]
fn queue_validator_and_selector_cover_normal_huge_and_full_queues() {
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
        (*theap_raw).pages = crate::allocator::init::page_queues_empty();
        let owner = crate::types::ThreadHeapLocal::new_unchecked(
            crate::types::ThreadHeapPtr::new_unchecked(theap_raw),
        );

        let block_size = crate::types::BlockSize::new_unchecked(64);
        let normal_queue = owner.ptr().page_queue(mi_bin_from_block_size(block_size));
        assert!(mi_page_queue_is_valid_typed(owner, normal_queue));

        let thread_id = crate::types::ThreadId::new(0x1000)
            .expect("fixture thread id must not overlap page flag bits");
        let normal_raw = normal_page.as_mut_ptr();
        (*normal_raw).theap = theap_raw;
        (*normal_raw).block_size = block_size.get();
        Page::thread_id_cell(normal_raw).store_raw(
            crate::types::PageThreadId::from_parts(
                crate::types::PageOwnerId::Thread(thread_id),
                crate::types::PageFlags::new(0).expect("zero page flags"),
            )
            .raw(),
        );
        let normal = PagePtr::new_unchecked(normal_raw);
        normal.set_queue_prev(None);
        normal.set_queue_next(None);
        normal_queue.set_first(Some(normal));
        normal_queue.set_last(Some(normal));
        normal_queue.set_count(1);
        assert!(mi_page_queue_is_valid_typed(owner, normal_queue));
        assert_eq!(
            mi_page_bin_typed(normal_raw),
            mi_bin_from_block_size(block_size)
        );
        assert_eq!(
            mi_theap_page_queue_of(theap_raw, normal_raw),
            normal_queue.as_ptr()
        );
        assert_eq!(mi_page_queue_of(normal_raw), normal_queue.as_ptr());

        let huge_queue = owner
            .ptr()
            .page_queue(Bin::new_unchecked(MI_BIN_HUGE as u16));
        let huge_block_size =
            crate::types::BlockSize::new_unchecked(MI_LARGE_MAX_OBJ_SIZE + size_of::<usize>());
        let huge_raw = huge_page.as_mut_ptr();
        (*huge_raw).theap = theap_raw;
        (*huge_raw).reserved = 1;
        (*huge_raw).block_size = huge_block_size.get();
        Page::thread_id_cell(huge_raw).store_raw(
            crate::types::PageThreadId::from_parts(
                crate::types::PageOwnerId::Thread(thread_id),
                crate::types::PageFlags::new(0).expect("zero page flags"),
            )
            .raw(),
        );
        let huge = PagePtr::new_unchecked(huge_raw);
        huge.set_queue_prev(None);
        huge.set_queue_next(None);
        huge_queue.set_first(Some(huge));
        huge_queue.set_last(Some(huge));
        huge_queue.set_count(1);
        assert!(mi_page_queue_is_valid_typed(owner, huge_queue));
        assert_eq!(mi_page_bin_typed(huge_raw).as_usize(), MI_BIN_HUGE);
        assert_eq!(
            mi_theap_page_queue_of(theap_raw, huge_raw),
            huge_queue.as_ptr()
        );
        assert_eq!(mi_page_queue_of(huge_raw), huge_queue.as_ptr());

        let full_queue = owner
            .ptr()
            .page_queue(Bin::new_unchecked(MI_BIN_FULL as u16));
        let full_raw = full_page.as_mut_ptr();
        (*full_raw).theap = theap_raw;
        (*full_raw).reserved = 1;
        (*full_raw).block_size = huge_block_size.get();
        Page::thread_id_cell(full_raw).store_raw(
            crate::types::PageThreadId::from_parts(
                crate::types::PageOwnerId::Thread(thread_id),
                crate::types::PageFlags::IN_FULL_QUEUE,
            )
            .raw(),
        );
        let full = PagePtr::new_unchecked(full_raw);
        full.set_queue_prev(None);
        full.set_queue_next(None);
        full_queue.set_first(Some(full));
        full_queue.set_last(Some(full));
        full_queue.set_count(1);
        assert!(mi_page_queue_is_valid_typed(owner, full_queue));
        assert_eq!(mi_page_bin_typed(full_raw).as_usize(), MI_BIN_FULL);
        assert_eq!(
            mi_theap_page_queue_of(theap_raw, full_raw),
            full_queue.as_ptr()
        );
        assert_eq!(mi_page_queue_of(full_raw), full_queue.as_ptr());
    }
}
