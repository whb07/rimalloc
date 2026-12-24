use crate::allocator::block::{ThreadFreeOwner, ThreadFreeWord};
use crate::allocator::page::{PageFlags, PageOwnerId, PageThreadId};
use crate::allocator::scalar::PurgeExpire;
use loom::cell::UnsafeCell as LoomUnsafeCell;
use loom::sync::Arc as LoomArc;
use loom::sync::atomic::{
    AtomicBool as LoomAtomicBool, AtomicI64 as LoomAtomicI64, AtomicUsize as LoomAtomicUsize,
    Ordering as LoomOrdering, fence as loom_fence,
};
use loom::thread;

const HEAD_A: usize = 0x10;
const HEAD_B: usize = 0x20;
const TAIL: usize = 0x30;

fn head_bits(raw: usize) -> usize {
    raw & !ThreadFreeWord::OWNED_BIT
}

fn push_remote_word(cell: &LoomAtomicUsize, next: &LoomAtomicUsize, head: usize) {
    let mut old = ThreadFreeWord::from_raw_addr(cell.load(LoomOrdering::Relaxed));
    loop {
        next.store(head_bits(old.raw_addr()), LoomOrdering::Relaxed);
        let new = ThreadFreeWord::from_raw_addr(head | ThreadFreeWord::OWNED_BIT);
        match cell.compare_exchange_weak(
            old.raw_addr(),
            new.raw_addr(),
            LoomOrdering::AcqRel,
            LoomOrdering::Relaxed,
        ) {
            Ok(_) => return,
            Err(actual) => old = ThreadFreeWord::from_raw_addr(actual),
        }
    }
}

fn collect_word(cell: &LoomAtomicUsize) -> usize {
    let old = ThreadFreeWord::from_raw_addr(cell.load(LoomOrdering::Relaxed));
    assert!(old.is_owned());
    if head_bits(old.raw_addr()) == 0 {
        return 0;
    }
    let prev =
        ThreadFreeWord::from_raw_addr(cell.swap(ThreadFreeWord::OWNED_BIT, LoomOrdering::Acquire));
    assert!(prev.is_owned());
    head_bits(prev.raw_addr())
}

fn claim_word(cell: &LoomAtomicUsize) -> bool {
    (cell.fetch_or(ThreadFreeWord::OWNED_BIT, LoomOrdering::Acquire) & ThreadFreeWord::OWNED_BIT)
        == 0
}

fn release_ownership_word(cell: &LoomAtomicUsize) -> bool {
    let mut current = cell.load(LoomOrdering::Relaxed);
    loop {
        let current_word = ThreadFreeWord::from_raw_addr(current);
        let new = current_word.with_owner(ThreadFreeOwner::Unowned).raw_addr();
        match cell.compare_exchange_weak(current, new, LoomOrdering::Release, LoomOrdering::Relaxed)
        {
            Ok(_) => return current_word.is_owned(),
            Err(observed) => current = observed,
        }
    }
}

fn next_for(head: usize, next_a: &LoomAtomicUsize, next_b: &LoomAtomicUsize) -> usize {
    match head {
        HEAD_A => next_a.load(LoomOrdering::Acquire),
        HEAD_B => next_b.load(LoomOrdering::Acquire),
        _ => panic!("unexpected modeled head value: {head:#x}"),
    }
}

fn mark_reachable(
    mut head: usize,
    next_a: &LoomAtomicUsize,
    next_b: &LoomAtomicUsize,
    seen: &mut [bool; 2],
) {
    let mut steps = 0;
    while head != 0 {
        steps += 1;
        assert!(steps <= 2, "modeled free list contains a cycle");
        match head {
            HEAD_A => {
                assert!(!seen[0], "HEAD_A appeared more than once");
                seen[0] = true;
            }
            HEAD_B => {
                assert!(!seen[1], "HEAD_B appeared more than once");
                seen[1] = true;
            }
            _ => panic!("unexpected modeled head value: {head:#x}"),
        }
        head = next_for(head, next_a, next_b);
    }
}

#[test]
fn concurrent_remote_pushes_keep_both_nodes_reachable() {
    loom::model(|| {
        let cell = loom::sync::Arc::new(LoomAtomicUsize::new(0));
        let next_a = loom::sync::Arc::new(LoomAtomicUsize::new(0));
        let next_b = loom::sync::Arc::new(LoomAtomicUsize::new(0));

        let push_a = {
            let cell = loom::sync::Arc::clone(&cell);
            let next_a = loom::sync::Arc::clone(&next_a);
            thread::spawn(move || push_remote_word(&cell, &next_a, HEAD_A))
        };
        let push_b = {
            let cell = loom::sync::Arc::clone(&cell);
            let next_b = loom::sync::Arc::clone(&next_b);
            thread::spawn(move || push_remote_word(&cell, &next_b, HEAD_B))
        };

        push_a.join().expect("push A thread failed");
        push_b.join().expect("push B thread failed");

        let final_word = ThreadFreeWord::from_raw_addr(cell.load(LoomOrdering::Acquire));
        assert!(final_word.is_owned());

        let mut seen = [false; 2];
        mark_reachable(
            head_bits(final_word.raw_addr()),
            &next_a,
            &next_b,
            &mut seen,
        );
        assert_eq!(seen, [true, true]);
    });
}

#[test]
fn collect_racing_with_push_does_not_drop_nodes() {
    loom::model(|| {
        let cell = loom::sync::Arc::new(LoomAtomicUsize::new(HEAD_A | ThreadFreeWord::OWNED_BIT));
        let next_a = loom::sync::Arc::new(LoomAtomicUsize::new(0));
        let next_b = loom::sync::Arc::new(LoomAtomicUsize::new(0));
        let collected = loom::sync::Arc::new(LoomAtomicUsize::new(0));

        let collect = {
            let cell = loom::sync::Arc::clone(&cell);
            let collected = loom::sync::Arc::clone(&collected);
            thread::spawn(move || {
                collected.store(collect_word(&cell), LoomOrdering::Release);
            })
        };
        let push = {
            let cell = loom::sync::Arc::clone(&cell);
            let next_b = loom::sync::Arc::clone(&next_b);
            thread::spawn(move || push_remote_word(&cell, &next_b, HEAD_B))
        };

        collect.join().expect("collect thread failed");
        push.join().expect("push thread failed");

        let final_word = ThreadFreeWord::from_raw_addr(cell.load(LoomOrdering::Acquire));
        assert!(final_word.is_owned());

        let mut seen = [false; 2];
        mark_reachable(
            collected.load(LoomOrdering::Acquire),
            &next_a,
            &next_b,
            &mut seen,
        );
        mark_reachable(
            head_bits(final_word.raw_addr()),
            &next_a,
            &next_b,
            &mut seen,
        );
        assert_eq!(seen, [true, true]);
    });
}

#[test]
fn atomic_detach_grants_batch_conversion_to_only_one_collector() {
    loom::model(|| {
        let cell = loom::sync::Arc::new(LoomAtomicUsize::new(HEAD_A | ThreadFreeWord::OWNED_BIT));
        let first = loom::sync::Arc::new(LoomAtomicUsize::new(0));
        let second = loom::sync::Arc::new(LoomAtomicUsize::new(0));
        let conversions = loom::sync::Arc::new(LoomAtomicUsize::new(0));

        let collect_first = {
            let cell = loom::sync::Arc::clone(&cell);
            let result = loom::sync::Arc::clone(&first);
            let conversions = loom::sync::Arc::clone(&conversions);
            thread::spawn(move || {
                let detached = collect_word(&cell);
                result.store(detached, LoomOrdering::Release);
                if detached != 0 {
                    conversions.fetch_add(1, LoomOrdering::Relaxed);
                }
            })
        };
        let collect_second = {
            let cell = loom::sync::Arc::clone(&cell);
            let result = loom::sync::Arc::clone(&second);
            let conversions = loom::sync::Arc::clone(&conversions);
            thread::spawn(move || {
                let detached = collect_word(&cell);
                result.store(detached, LoomOrdering::Release);
                if detached != 0 {
                    conversions.fetch_add(1, LoomOrdering::Relaxed);
                }
            })
        };

        collect_first.join().expect("first collector failed");
        collect_second.join().expect("second collector failed");

        let first = first.load(LoomOrdering::Acquire);
        let second = second.load(LoomOrdering::Acquire);
        assert!(matches!((first, second), (HEAD_A, 0) | (0, HEAD_A)));
        assert_eq!(conversions.load(LoomOrdering::Acquire), 1);
        assert_eq!(head_bits(cell.load(LoomOrdering::Acquire)), 0);
    });
}

#[test]
fn published_head_remains_visible_while_tail_detaches_and_pushes_race() {
    loom::model(|| {
        let cell = loom::sync::Arc::new(LoomAtomicUsize::new(HEAD_A | ThreadFreeWord::OWNED_BIT));
        let next_a = loom::sync::Arc::new(LoomAtomicUsize::new(TAIL));
        let next_b = loom::sync::Arc::new(LoomAtomicUsize::new(0));
        let detached = loom::sync::Arc::new(LoomAtomicUsize::new(0));

        let detach_tail = {
            let next_a = loom::sync::Arc::clone(&next_a);
            let detached = loom::sync::Arc::clone(&detached);
            thread::spawn(move || {
                let tail = next_a.load(LoomOrdering::Acquire);
                next_a.store(0, LoomOrdering::Release);
                detached.store(tail, LoomOrdering::Release);
            })
        };
        let push = {
            let cell = loom::sync::Arc::clone(&cell);
            let next_b = loom::sync::Arc::clone(&next_b);
            thread::spawn(move || push_remote_word(&cell, &next_b, HEAD_B))
        };

        detach_tail.join().expect("tail detach failed");
        push.join().expect("concurrent push failed");

        assert_eq!(head_bits(cell.load(LoomOrdering::Acquire)), HEAD_B);
        assert_eq!(next_b.load(LoomOrdering::Acquire), HEAD_A);
        assert_eq!(next_a.load(LoomOrdering::Acquire), 0);
        assert_eq!(detached.load(LoomOrdering::Acquire), TAIL);
    });
}

#[test]
fn concurrent_claims_allow_exactly_one_owner_transition() {
    loom::model(|| {
        let cell = loom::sync::Arc::new(LoomAtomicUsize::new(0));
        let wins = loom::sync::Arc::new(LoomAtomicUsize::new(0));

        let first = {
            let cell = loom::sync::Arc::clone(&cell);
            let wins = loom::sync::Arc::clone(&wins);
            thread::spawn(move || {
                if claim_word(&cell) {
                    wins.fetch_add(1, LoomOrdering::Relaxed);
                }
            })
        };
        let second = {
            let cell = loom::sync::Arc::clone(&cell);
            let wins = loom::sync::Arc::clone(&wins);
            thread::spawn(move || {
                if claim_word(&cell) {
                    wins.fetch_add(1, LoomOrdering::Relaxed);
                }
            })
        };

        first.join().expect("first claim thread failed");
        second.join().expect("second claim thread failed");

        assert_eq!(wins.load(LoomOrdering::Acquire), 1);
        assert_eq!(
            cell.load(LoomOrdering::Acquire) & ThreadFreeWord::OWNED_BIT,
            ThreadFreeWord::OWNED_BIT
        );
    });
}

#[test]
fn release_ownership_racing_with_push_preserves_heads() {
    loom::model(|| {
        let cell = loom::sync::Arc::new(LoomAtomicUsize::new(HEAD_A | ThreadFreeWord::OWNED_BIT));
        let next_a = loom::sync::Arc::new(LoomAtomicUsize::new(0));
        let next_b = loom::sync::Arc::new(LoomAtomicUsize::new(0));

        let release = {
            let cell = loom::sync::Arc::clone(&cell);
            thread::spawn(move || {
                assert!(release_ownership_word(&cell));
            })
        };
        let push = {
            let cell = loom::sync::Arc::clone(&cell);
            let next_b = loom::sync::Arc::clone(&next_b);
            thread::spawn(move || push_remote_word(&cell, &next_b, HEAD_B))
        };

        release.join().expect("release thread failed");
        push.join().expect("push thread failed");

        let final_word = ThreadFreeWord::from_raw_addr(cell.load(LoomOrdering::Acquire));
        let mut seen = [false; 2];
        mark_reachable(
            head_bits(final_word.raw_addr()),
            &next_a,
            &next_b,
            &mut seen,
        );
        assert_eq!(seen, [true, true]);
    });
}

fn store_owner_word(cell: &LoomAtomicUsize, owner: PageOwnerId) {
    let mut current = cell.load(LoomOrdering::Relaxed);
    loop {
        let new = PageThreadId::new(current).with_owner(owner).raw();
        match cell.compare_exchange_weak(current, new, LoomOrdering::Relaxed, LoomOrdering::Relaxed)
        {
            Ok(_) => return,
            Err(actual) => current = actual,
        }
    }
}

#[test]
fn store_owner_racing_with_interior_flag_preserves_both() {
    loom::model(|| {
        let initial = PageThreadId::from_parts(PageOwnerId::Abandoned, PageFlags::from_low_bits(0));
        let cell = loom::sync::Arc::new(LoomAtomicUsize::new(initial.raw()));

        let map_owner = {
            let cell = loom::sync::Arc::clone(&cell);
            thread::spawn(move || store_owner_word(&cell, PageOwnerId::AbandonedMapped))
        };
        let mark_interior = {
            let cell = loom::sync::Arc::clone(&cell);
            thread::spawn(move || {
                cell.fetch_or(
                    PageFlags::HAS_INTERIOR_POINTERS.bits(),
                    LoomOrdering::Relaxed,
                );
            })
        };

        map_owner.join().expect("map owner thread failed");
        mark_interior.join().expect("mark interior thread failed");

        let final_tid = PageThreadId::new(cell.load(LoomOrdering::Acquire));
        assert!(final_tid.is_abandoned_mapped());
        assert!(final_tid.flags().contains(PageFlags::HAS_INTERIOR_POINTERS));
    });
}

fn cell_read(cell: &LoomUnsafeCell<usize>) -> usize {
    cell.with(|ptr| unsafe { *ptr })
}

fn cell_write(cell: &LoomUnsafeCell<usize>, value: usize) {
    cell.with_mut(|ptr| unsafe {
        *ptr = value;
    });
}

fn push_remote_taking_ownership(
    cell: &LoomAtomicUsize,
    block_next: &LoomUnsafeCell<usize>,
    head: usize,
) -> bool {
    let mut old = ThreadFreeWord::from_raw_addr(cell.load(LoomOrdering::Relaxed));
    loop {
        cell_write(block_next, head_bits(old.raw_addr()));
        let new = ThreadFreeWord::from_raw_addr(head | ThreadFreeWord::OWNED_BIT);
        match cell.compare_exchange_weak(
            old.raw_addr(),
            new.raw_addr(),
            LoomOrdering::AcqRel,
            LoomOrdering::Relaxed,
        ) {
            Ok(_) => return !old.is_owned(),
            Err(actual) => old = ThreadFreeWord::from_raw_addr(actual),
        }
    }
}

fn bitmap_clear_once_set_word(bfield: &LoomAtomicUsize, mask: usize) {
    let mut old = bfield.load(LoomOrdering::Relaxed);
    loop {
        if (old & mask) == 0 {
            old = bfield.load(LoomOrdering::Acquire);
            while (old & mask) == 0 {
                thread::yield_now();
                old = bfield.load(LoomOrdering::Acquire);
            }
        }
        match bfield.compare_exchange_weak(
            old,
            old & !mask,
            LoomOrdering::AcqRel,
            LoomOrdering::Acquire,
        ) {
            Ok(_) => return,
            Err(next) => old = next,
        }
    }
}

fn bitmap_chunkmap_try_clear_word(
    bfield0: &LoomAtomicUsize,
    bfield1: &LoomAtomicUsize,
    chunkmap: &LoomAtomicUsize,
) {
    if bfield0.load(LoomOrdering::Relaxed) != 0 || bfield1.load(LoomOrdering::Relaxed) != 0 {
        return;
    }
    chunkmap.fetch_and(!1usize, LoomOrdering::AcqRel);
    if bfield0.load(LoomOrdering::Relaxed) != 0 || bfield1.load(LoomOrdering::Relaxed) != 0 {
        chunkmap.fetch_or(1usize, LoomOrdering::AcqRel);
    }
}

/// Covers `Site.push` (Release) + `Site.collect` (Acquire): a remote pusher's
/// non-atomic `block->next` store must happen-before the owner's `detach_head`
/// reads that link.
#[test]
fn remote_push_release_and_collect_acquire_publish_block_link() {
    loom::model(|| {
        let cell = LoomArc::new(LoomAtomicUsize::new(TAIL | ThreadFreeWord::OWNED_BIT));
        let block_next = LoomArc::new(LoomUnsafeCell::new(0));

        let push = {
            let cell = LoomArc::clone(&cell);
            let block_next = LoomArc::clone(&block_next);
            thread::spawn(move || {
                assert!(!push_remote_taking_ownership(&cell, &block_next, HEAD_A));
            })
        };
        let collect = thread::spawn(move || {
            if collect_word(&cell) == HEAD_A {
                assert_eq!(cell_read(&block_next), TAIL);
            }
        });

        push.join().expect("push thread failed");
        collect.join().expect("collect thread failed");
    });
}

/// Covers `Site.unown` (Release) + `Site.push` (Acquire): when a remote push
/// takes ownership of an unowned abandoned page, the previous owner's plain
/// page-field mutations before `release_ownership` must happen-before the
/// pusher touches those page fields.
#[test]
fn unown_release_and_push_acquire_transfer_page_fields() {
    loom::model(|| {
        let cell = LoomArc::new(LoomAtomicUsize::new(ThreadFreeWord::OWNED_BIT));
        let page_fields = LoomArc::new(LoomUnsafeCell::new(0));

        let unown = {
            let cell = LoomArc::clone(&cell);
            let page_fields = LoomArc::clone(&page_fields);
            thread::spawn(move || {
                cell_write(&page_fields, 1);
                assert!(release_ownership_word(&cell));
            })
        };
        let push = thread::spawn(move || {
            let block_next = LoomUnsafeCell::new(0);
            if push_remote_taking_ownership(&cell, &block_next, HEAD_A) {
                assert_eq!(cell_read(&page_fields), 1);
                cell_write(&page_fields, 2);
            }
        });

        unown.join().expect("unown thread failed");
        push.join().expect("push thread failed");
    });
}

/// Covers `Site.mapSet` (Release) + `Site.findClear` (Acquire) and
/// `Site.unown` (Release) + `Site.claim` (Acquire): mapping an abandoned page
/// publishes its immutable header to bitmap claimers, and unowning publishes
/// its mutable page fields to whoever wins `claim_ownership`.
#[test]
fn map_release_find_acquire_and_unown_release_claim_acquire_publish_page() {
    struct State {
        abandoned_bit: LoomAtomicUsize,
        xthread_free: LoomAtomicUsize,
        page_hdr: LoomUnsafeCell<usize>,
        page_fields: LoomUnsafeCell<usize>,
    }

    loom::model(|| {
        let state = LoomArc::new(State {
            abandoned_bit: LoomAtomicUsize::new(0),
            xthread_free: LoomAtomicUsize::new(ThreadFreeWord::OWNED_BIT),
            page_hdr: LoomUnsafeCell::new(0),
            page_fields: LoomUnsafeCell::new(0),
        });

        let abandon = {
            let state = LoomArc::clone(&state);
            thread::spawn(move || {
                cell_write(&state.page_hdr, 0xCAFE);
                // `mapSet` (`BitmapRef::set_bit` on `pages_abandoned`)
                assert_eq!(state.abandoned_bit.fetch_or(1, LoomOrdering::AcqRel), 0);
                cell_write(&state.page_fields, 1);
                // `unown` (`release_ownership`)
                assert!(release_ownership_word(&state.xthread_free));
            })
        };
        let claimer = thread::spawn(move || {
            // `findClear` (`BitmapRef::try_find_and_claim`)
            if (state.abandoned_bit.fetch_and(!1, LoomOrdering::AcqRel) & 1) != 0 {
                assert_eq!(cell_read(&state.page_hdr), 0xCAFE);
                // `claim` (`claim_ownership`)
                if claim_word(&state.xthread_free) {
                    assert_eq!(cell_read(&state.page_fields), 1);
                    cell_write(&state.page_fields, 2);
                } else {
                    // `rearm` (`BitmapRef::set_bit`)
                    state.abandoned_bit.fetch_or(1, LoomOrdering::AcqRel);
                }
            }
        });

        abandon.join().expect("abandon thread failed");
        claimer.join().expect("claimer thread failed");
    });
}

/// Covers `Site.rearm` (Release) + `Site.unmapClear` (Acquire) and the
/// `BitmapRef::clear_once_set` wait: a failed claimer inspecting the page's
/// header before rearming the abandoned bit must happen-before the owner's
/// unabandon tears down the page.
#[test]
fn rearm_release_and_unmap_acquire_order_failed_claimer_before_release() {
    struct State {
        abandoned_bit: LoomAtomicUsize,
        xthread_free: LoomAtomicUsize,
        page_hdr: LoomUnsafeCell<usize>,
    }

    loom::model(|| {
        let state = LoomArc::new(State {
            abandoned_bit: LoomAtomicUsize::new(1),
            xthread_free: LoomAtomicUsize::new(ThreadFreeWord::OWNED_BIT),
            page_hdr: LoomUnsafeCell::new(0xBEEF),
        });

        let owner_unmap = {
            let state = LoomArc::clone(&state);
            thread::spawn(move || {
                // `unmapClear` (`BitmapRef::clear_once_set`)
                bitmap_clear_once_set_word(&state.abandoned_bit, 1);
                // Tear down / release page header after unabandon succeeds.
                assert_eq!(cell_read(&state.page_hdr), 0xBEEF);
                cell_write(&state.page_hdr, 0);
            })
        };
        let failed_claimer = {
            let state = LoomArc::clone(&state);
            thread::spawn(move || {
                // `findClear`
                if (state.abandoned_bit.fetch_and(!1, LoomOrdering::AcqRel) & 1) != 0 {
                    // Inspect page metadata while holding the cleared bitmap bit.
                    assert_eq!(cell_read(&state.page_hdr), 0xBEEF);
                    // Claim fails because owner already holds `OWNED_BIT`.
                    assert!(!claim_word(&state.xthread_free));
                    // `rearm` (`BitmapRef::set_bit`)
                    state.abandoned_bit.fetch_or(1, LoomOrdering::AcqRel);
                }
            })
        };

        owner_unmap.join().expect("owner unmap thread failed");
        failed_claimer.join().expect("failed claimer thread failed");

        assert_eq!(state.abandoned_bit.load(LoomOrdering::Acquire), 0);
        assert_eq!(cell_read(&state.page_hdr), 0);
    });
}

/// Covers `Site.pageFree` (Release) + `Site.pageAlloc` (Acquire): freeing a
/// slice in `slices_free` publishes all prior accesses to the previous page's
/// memory before the next page claims and reinitializes that slice.
#[test]
fn slice_free_release_and_alloc_acquire_publish_reused_page_memory() {
    loom::model(|| {
        let slices_free = LoomArc::new(LoomAtomicUsize::new(0));
        let slice_mem = LoomArc::new(LoomUnsafeCell::new(0));

        let releaser = {
            let slices_free = LoomArc::clone(&slices_free);
            let slice_mem = LoomArc::clone(&slice_mem);
            thread::spawn(move || {
                cell_write(&slice_mem, 1);
                // `pageFree` (`BinnedBitmapRef::set_range`)
                assert_eq!(slices_free.fetch_or(1, LoomOrdering::AcqRel), 0);
            })
        };
        let allocator = thread::spawn(move || {
            // `pageAlloc` (`BinnedBitmapRef::try_find_and_clear`)
            if (slices_free.fetch_and(!1, LoomOrdering::AcqRel) & 1) != 0 {
                assert_eq!(cell_read(&slice_mem), 1);
                cell_write(&slice_mem, 2);
            }
        });

        releaser.join().expect("releaser thread failed");
        allocator.join().expect("allocator thread failed");
    });
}

/// Covers the real bitmap `bfield` + `chunkmap` Dekker synchronization
/// (`BitmapRef::clear_range` / `BitmapRef::try_mark_chunk_empty` racing with
/// `BitmapRef::set_bit`, modelled in `formal/Rimalloc/Model/Bitmap.lean`; the
/// models in `internal::bitmap::loom_models` run the real code): setting a
/// bit in `bfield1` while `bfield0` clears to zero and tries to clear the chunk
/// summary bit must never leave a set bit hidden behind a cleared `chunkmap`
/// bit.
#[test]
fn bitmap_set_and_chunkmap_try_clear_never_hide_set_bit() {
    struct State {
        bfield0: LoomAtomicUsize,
        bfield1: LoomAtomicUsize,
        chunkmap: LoomAtomicUsize,
    }

    loom::model(|| {
        let state = LoomArc::new(State {
            bfield0: LoomAtomicUsize::new(1),
            bfield1: LoomAtomicUsize::new(0),
            chunkmap: LoomAtomicUsize::new(1),
        });

        let clear_bit0 = {
            let state = LoomArc::clone(&state);
            thread::spawn(move || {
                assert_eq!(state.bfield0.fetch_and(!1, LoomOrdering::AcqRel), 1);
                bitmap_chunkmap_try_clear_word(&state.bfield0, &state.bfield1, &state.chunkmap);
            })
        };
        let set_bit1 = {
            let state = LoomArc::clone(&state);
            thread::spawn(move || {
                state.bfield1.fetch_or(1, LoomOrdering::AcqRel);
                state.chunkmap.fetch_or(1, LoomOrdering::AcqRel);
            })
        };

        clear_bit0.join().expect("clear bit 0 thread failed");
        set_bit1.join().expect("set bit 1 thread failed");

        assert_eq!(state.bfield0.load(LoomOrdering::Acquire), 0);
        assert_eq!(state.bfield1.load(LoomOrdering::Acquire), 1);
        assert_eq!(state.chunkmap.load(LoomOrdering::Acquire), 1);
    });
}

/// Covers the three-level `page_map` publication chain (`PAGE_MAP_COMMIT`
/// `Release` -> top-level submap CAS `AcqRel` -> `PublishedSubmap::store_release`)
/// vs `lookup_registered_page` (`Acquire` loads at each level): an
/// arbitrary-pointer lookup without block hand-off must observe initialized
/// page-map header/entry-0 state, zeroed submap memory, and initialized page
/// metadata.
#[test]
fn page_map_release_store_and_acquire_lookup_publish_page_metadata() {
    struct State {
        commit: LoomAtomicUsize,
        page_map_init: LoomUnsafeCell<usize>,
        top_slot: LoomAtomicUsize,
        submap_ready: LoomUnsafeCell<usize>,
        submap_slot: LoomAtomicUsize,
        page_meta: LoomUnsafeCell<usize>,
    }

    loom::model(|| {
        let state = LoomArc::new(State {
            commit: LoomAtomicUsize::new(0),
            page_map_init: LoomUnsafeCell::new(0),
            top_slot: LoomAtomicUsize::new(0),
            submap_ready: LoomUnsafeCell::new(0),
            submap_slot: LoomAtomicUsize::new(0),
            page_meta: LoomUnsafeCell::new(0),
        });

        let register = {
            let state = LoomArc::clone(&state);
            thread::spawn(move || {
                // `page_map_init` publishes initial `base[0] = sub0` and
                // `PAGE_MAP_COUNT` via `PAGE_MAP_COMMIT` `Release`.
                cell_write(&state.page_map_init, 1);
                state.commit.store(1, LoomOrdering::Release);

                // `page_map_ensure_submap_at` zero-initializes the submap before CAS.
                cell_write(&state.submap_ready, 1);
                assert_eq!(
                    state.top_slot.compare_exchange(
                        0,
                        1,
                        LoomOrdering::AcqRel,
                        LoomOrdering::Acquire,
                    ),
                    Ok(0)
                );

                // `PageRef::register_in_page_map` initializes page metadata before `store_release`.
                cell_write(&state.page_meta, 0x1234);
                state.submap_slot.store(1, LoomOrdering::Release);
            })
        };
        let lookup = thread::spawn(move || {
            if state.commit.load(LoomOrdering::Acquire) == 0 {
                return;
            }
            assert_eq!(cell_read(&state.page_map_init), 1);
            if state.top_slot.load(LoomOrdering::Acquire) == 0 {
                return;
            }
            assert_eq!(cell_read(&state.submap_ready), 1);
            if state.submap_slot.load(LoomOrdering::Acquire) != 0 {
                assert_eq!(cell_read(&state.page_meta), 0x1234);
            }
        });

        register.join().expect("register thread failed");
        lookup.join().expect("lookup thread failed");
    });
}

/// Covers `lookup_page_unchecked`'s relaxed three-level lookup after block
/// hand-off (`free_resolves` / `userView`): once the program synchronizes
/// hand-off of a live pointer, all three page-map loads (`PAGE_MAP`, top slot,
/// submap slot) can be `Relaxed` and still observe initialized page metadata.
#[test]
fn page_map_unchecked_relaxed_lookup_after_block_handoff() {
    struct State {
        base: LoomAtomicUsize,
        top_slot: LoomAtomicUsize,
        submap_slot: LoomAtomicUsize,
        page_meta: LoomUnsafeCell<usize>,
        block_handoff: LoomAtomicUsize,
    }

    loom::model(|| {
        let state = LoomArc::new(State {
            base: LoomAtomicUsize::new(0),
            top_slot: LoomAtomicUsize::new(0),
            submap_slot: LoomAtomicUsize::new(0),
            page_meta: LoomUnsafeCell::new(0),
            block_handoff: LoomAtomicUsize::new(0),
        });

        let alloc_and_handoff = {
            let state = LoomArc::clone(&state);
            thread::spawn(move || {
                state.base.store(1, LoomOrdering::Release);
                assert_eq!(
                    state.top_slot.compare_exchange(
                        0,
                        1,
                        LoomOrdering::AcqRel,
                        LoomOrdering::Acquire,
                    ),
                    Ok(0)
                );
                cell_write(&state.page_meta, 0x1234);
                state.submap_slot.store(1, LoomOrdering::Release);
                // Program synchronizes handing the live pointer to another thread.
                state.block_handoff.store(1, LoomOrdering::Release);
            })
        };
        let unchecked_lookup = thread::spawn(move || {
            if state.block_handoff.load(LoomOrdering::Acquire) == 0 {
                return;
            }
            assert_eq!(state.base.load(LoomOrdering::Relaxed), 1);
            assert_eq!(state.top_slot.load(LoomOrdering::Relaxed), 1);
            assert_eq!(state.submap_slot.load(LoomOrdering::Relaxed), 1);
            assert_eq!(cell_read(&state.page_meta), 0x1234);
        });

        alloc_and_handoff.join().expect("alloc thread failed");
        unchecked_lookup.join().expect("lookup thread failed");
    });
}

/// Covers `AtomicPageThreadId::store_owner` using `Relaxed`/`Relaxed` while
/// `page->theap` and the mapped owner state (`holder_mapped_iff`) are
/// published via `AtomicThreadFree::release_ownership` (`Release`) ->
/// `claim_ownership` (`Acquire`), concurrently with a relaxed
/// `HAS_INTERIOR_POINTERS` `fetch_or`.
#[test]
fn relaxed_xthread_id_cas_and_unown_release_publish_theap() {
    struct State {
        xthread_id: LoomAtomicUsize,
        xthread_free: LoomAtomicUsize,
        page_theap: LoomUnsafeCell<usize>,
    }

    loom::model(|| {
        let initial = PageThreadId::from_parts(PageOwnerId::Abandoned, PageFlags::from_low_bits(0));
        let state = LoomArc::new(State {
            xthread_id: LoomAtomicUsize::new(initial.raw()),
            xthread_free: LoomAtomicUsize::new(ThreadFreeWord::OWNED_BIT),
            page_theap: LoomUnsafeCell::new(0),
        });

        let abandon = {
            let state = LoomArc::clone(&state);
            thread::spawn(move || {
                cell_write(&state.page_theap, 0x7777);
                store_owner_word(&state.xthread_id, PageOwnerId::AbandonedMapped);
                assert!(release_ownership_word(&state.xthread_free));
            })
        };
        let mark_interior = {
            let state = LoomArc::clone(&state);
            thread::spawn(move || {
                state.xthread_id.fetch_or(
                    PageFlags::HAS_INTERIOR_POINTERS.bits(),
                    LoomOrdering::Relaxed,
                );
            })
        };
        let claim = {
            let state = LoomArc::clone(&state);
            thread::spawn(move || {
                if claim_word(&state.xthread_free) {
                    assert!(
                        PageThreadId::new(state.xthread_id.load(LoomOrdering::Relaxed))
                            .is_abandoned_mapped()
                    );
                    assert_eq!(cell_read(&state.page_theap), 0x7777);
                    cell_write(&state.page_theap, 0x8888);
                }
            })
        };

        abandon.join().expect("abandon thread failed");
        mark_interior.join().expect("mark interior thread failed");
        claim.join().expect("claim thread failed");

        let final_tid = PageThreadId::new(state.xthread_id.load(LoomOrdering::Acquire));
        assert!(final_tid.is_abandoned_mapped());
        assert!(final_tid.flags().contains(PageFlags::HAS_INTERIOR_POINTERS));
    });
}

/// Loom mirror of `AtomicPurgeExpire` (`src/allocator/scalar.rs`) for
/// weak-memory purge-handshake models.
struct LoomAtomicPurgeExpire(LoomAtomicI64);

impl LoomAtomicPurgeExpire {
    fn new(expire: PurgeExpire) -> Self {
        Self(LoomAtomicI64::new(expire.into_raw()))
    }

    fn unscheduled() -> Self {
        Self::new(PurgeExpire::Unscheduled)
    }

    fn load(&self, ordering: LoomOrdering) -> PurgeExpire {
        PurgeExpire::from_raw(self.0.load(ordering))
    }

    /// Plain store used only by broken negative-control witnesses.
    fn store_raw(&self, expire: PurgeExpire, ordering: LoomOrdering) {
        self.0.store(expire.into_raw(), ordering);
    }

    fn take(&self) -> PurgeExpire {
        PurgeExpire::from_raw(self.0.swap(0, LoomOrdering::AcqRel))
    }

    fn try_schedule(&self, deadline: PurgeExpire) -> bool {
        self.0
            .compare_exchange(
                0,
                deadline.into_raw(),
                LoomOrdering::AcqRel,
                LoomOrdering::Acquire,
            )
            .is_ok()
    }

    fn arm(&self, deadline: PurgeExpire) -> bool {
        if deadline == PurgeExpire::Unscheduled {
            return false;
        }
        let target_raw = deadline.into_raw();
        self.0
            .fetch_update(LoomOrdering::AcqRel, LoomOrdering::Acquire, |cur| {
                (cur == 0 || cur > target_raw).then_some(target_raw)
            })
            .is_ok()
    }

    fn try_tighten(&self, target: PurgeExpire) -> bool {
        let PurgeExpire::At(target_raw) = target else {
            return false;
        };
        self.0
            .fetch_update(LoomOrdering::AcqRel, LoomOrdering::Acquire, |cur| {
                (cur != 0 && cur > target_raw).then_some(target_raw)
            })
            .is_ok()
    }
}

/// Loom mirror of `on_purge_delay_changed` (`src/allocator/arena/purge.rs`).
fn loom_on_delay_changed(
    purge_delay_ms: &LoomAtomicI64,
    arena_expire: &LoomAtomicPurgeExpire,
    subproc_expire: &LoomAtomicPurgeExpire,
    now_ms: u64,
    use_seqcst_fence: bool,
    arm_subproc_if_tightened: bool,
) {
    if use_seqcst_fence {
        loom_fence(LoomOrdering::SeqCst);
    }
    let delay = purge_delay_ms.load(LoomOrdering::Relaxed);
    let target = if delay == 0 {
        PurgeExpire::DUE_NOW
    } else {
        PurgeExpire::schedule(Some(now_ms), delay)
    };
    let any_tightened = arena_expire.try_tighten(target);
    if arm_subproc_if_tightened && any_tightened {
        if use_seqcst_fence {
            loom_fence(LoomOrdering::SeqCst);
        }
        let _ = subproc_expire.arm(target);
    } else {
        let _ = subproc_expire.try_tighten(target);
    }
}

fn run_purge_delay_tighten_vs_schedule_model(use_seqcst_fence: bool) {
    const LONG_DELAY: i64 = 60_000;
    const SHORT_DELAY: i64 = 1;
    const NOW_MS: u64 = 100;

    struct State {
        // Models `OPTION_VALUES[PurgeDelay]` + `OPTIONS_LOCK` release/unlock.
        purge_delay_ms: LoomAtomicI64,
        options_lock: LoomAtomicUsize,
        arena_expire: LoomAtomicPurgeExpire,
        subproc_expire: LoomAtomicPurgeExpire,
    }

    loom::model(move || {
        let state = LoomArc::new(State {
            purge_delay_ms: LoomAtomicI64::new(LONG_DELAY),
            options_lock: LoomAtomicUsize::new(0),
            arena_expire: LoomAtomicPurgeExpire::unscheduled(),
            subproc_expire: LoomAtomicPurgeExpire::unscheduled(),
        });

        let setter = {
            let state = LoomArc::clone(&state);
            thread::spawn(move || {
                // `OptionId::PurgeDelay.set(SHORT_DELAY)` stores under `OPTIONS_LOCK`.
                assert_eq!(state.options_lock.swap(1, LoomOrdering::Acquire), 0);
                state
                    .purge_delay_ms
                    .store(SHORT_DELAY, LoomOrdering::Relaxed);
                state.options_lock.store(0, LoomOrdering::Release);
                loom_on_delay_changed(
                    &state.purge_delay_ms,
                    &state.arena_expire,
                    &state.subproc_expire,
                    NOW_MS,
                    use_seqcst_fence,
                    true,
                );
            })
        };

        let scheduler = {
            let state = LoomArc::clone(&state);
            thread::spawn(move || {
                let delay_ms = state.purge_delay_ms.load(LoomOrdering::Relaxed);
                if state.arena_expire.load(LoomOrdering::Acquire) == PurgeExpire::Unscheduled {
                    let expire = PurgeExpire::schedule(Some(NOW_MS), delay_ms);
                    if state.arena_expire.try_schedule(expire) {
                        if use_seqcst_fence {
                            loom_fence(LoomOrdering::SeqCst);
                        }
                        let armed_subproc = state.subproc_expire.arm(expire);
                        if use_seqcst_fence && armed_subproc {
                            loom_fence(LoomOrdering::SeqCst);
                        }
                        if state.purge_delay_ms.load(LoomOrdering::Relaxed) != delay_ms {
                            loom_on_delay_changed(
                                &state.purge_delay_ms,
                                &state.arena_expire,
                                &state.subproc_expire,
                                NOW_MS,
                                use_seqcst_fence,
                                true,
                            );
                        }
                    }
                }
            })
        };

        setter.join().expect("setter thread failed");
        scheduler.join().expect("scheduler thread failed");

        let expected = PurgeExpire::schedule(Some(NOW_MS), SHORT_DELAY);
        assert_eq!(
            state.arena_expire.load(LoomOrdering::Acquire),
            expected,
            "stale long deadline survived concurrent set_purge_delay_ms"
        );
        assert_eq!(
            state.subproc_expire.load(LoomOrdering::Acquire),
            expected,
            "stale long subproc deadline survived concurrent set_purge_delay_ms"
        );
    });
}

/// Covers the `SeqCst`-fenced handshake between `ArenaRef::schedule_purge` and
/// `Config::set_purge_delay_ms` -> `on_purge_delay_changed`: lowering `PurgeDelay`
/// concurrently with an `Unscheduled -> Scheduled` transition never leaves a
/// stale long deadline on the arena or subprocess cell.
#[test]
fn purge_delay_tighten_and_schedule_never_leave_stale_long_deadline() {
    run_purge_delay_tighten_vs_schedule_model(true);
}

/// Negative witness: without the `SeqCst` handshake fences, C11 weak memory
/// allows `on_purge_delay_changed` to observe `Unscheduled` (`0`) while
/// `schedule_purge` still observes `LONG_DELAY`, stranding `At(NOW_MS + LONG_DELAY)`.
#[test]
#[should_panic(expected = "stale long deadline")]
fn broken_purge_delay_tighten_without_seqcst_fence_leaves_stale_deadline() {
    run_purge_delay_tighten_vs_schedule_model(false);
}

fn run_schedule_purge_vs_try_purge_dekker_model(use_seqcst_fence: bool) {
    struct State {
        // Models `slices_purge` word + summary `chunkmap` word and `arena.purge_expire`.
        word: LoomAtomicUsize,
        chunkmap: LoomAtomicUsize,
        arena_expire: LoomAtomicPurgeExpire,
    }

    for (init_word, init_chunkmap) in [(0usize, 0usize), (0b01usize, 1usize)] {
        loom::model(move || {
            let state = LoomArc::new(State {
                word: LoomAtomicUsize::new(init_word),
                chunkmap: LoomAtomicUsize::new(init_chunkmap),
                arena_expire: LoomAtomicPurgeExpire::new(PurgeExpire::At(1)),
            });

            // `ArenaRef::schedule_purge`: publishes `slices_purge` (word + chunkmap),
            // fences `SeqCst`, then checks `arena_expire` and schedules if `Unscheduled`.
            let scheduler = {
                let state = LoomArc::clone(&state);
                thread::spawn(move || {
                    let _ = state.word.fetch_or(0b10, LoomOrdering::AcqRel);
                    let _ = state.chunkmap.fetch_or(1, LoomOrdering::AcqRel);
                    if use_seqcst_fence {
                        loom_fence(LoomOrdering::SeqCst);
                    }
                    if state.arena_expire.load(LoomOrdering::Acquire) == PurgeExpire::Unscheduled {
                        let _ = state.arena_expire.try_schedule(PurgeExpire::At(100));
                    }
                })
            };

            // `ArenaRef::try_purge`: clears `arena_expire` via `AcqRel` swap,
            // fences `SeqCst`, then scans `chunkmap` (`Relaxed`) and word
            // (`Relaxed` -> `swap(0, AcqRel)`).
            let purger = {
                let state = LoomArc::clone(&state);
                thread::spawn(move || {
                    let _ = state.arena_expire.take();
                    if use_seqcst_fence {
                        loom_fence(LoomOrdering::SeqCst);
                    }
                    if state.chunkmap.load(LoomOrdering::Relaxed) != 0
                        && state.word.load(LoomOrdering::Relaxed) != 0
                    {
                        let _ = state.word.swap(0, LoomOrdering::AcqRel);
                    }
                })
            };

            scheduler.join().expect("scheduler thread failed");
            purger.join().expect("purger thread failed");

            let bit_still_queued = (state.word.load(LoomOrdering::Acquire) & 0b10) != 0;
            let expire = state.arena_expire.load(LoomOrdering::Acquire);
            if bit_still_queued {
                assert_ne!(
                    expire,
                    PurgeExpire::Unscheduled,
                    "stranded purge bit with Unscheduled arena_expire (init_word={init_word:#b})"
                );
            }
        });
    }
}

/// Covers the Dekker handshake between `ArenaRef::schedule_purge` (`slices_purge`
/// word + `chunkmap` publication -> `SeqCst` fence -> `arena_expire` load) and
/// `ArenaRef::try_purge` (`arena_expire` clear -> `SeqCst` fence -> `Relaxed`
/// `chunkmap`/word scan): a newly queued purge bit is never stranded behind an
/// `Unscheduled` arena deadline.
#[test]
fn schedule_purge_and_try_purge_never_strand_purge_bits() {
    run_schedule_purge_vs_try_purge_dekker_model(true);
}

/// Negative witness: without the `SeqCst` Dekker fences, C11 weak memory allows
/// `try_purge` to clear `arena_expire` while missing `slices_purge`, and
/// `schedule_purge` to observe the stale pre-clear `arena_expire`, stranding the bit.
#[test]
#[should_panic(expected = "stranded purge bit")]
fn broken_schedule_purge_vs_try_purge_without_seqcst_strands_bits() {
    run_schedule_purge_vs_try_purge_dekker_model(false);
}

fn run_try_purge_arenas_vs_schedule_and_delay_model(fixed_protocol: bool) {
    const LONG_DELAY: i64 = 60_000;
    const NOW_MS: u64 = 100;
    const NOW_MS_I64: i64 = NOW_MS as i64;
    const THROTTLED: PurgeExpire = PurgeExpire::At(NOW_MS_I64 + LONG_DELAY / 10);

    struct State {
        purge_delay_ms: LoomAtomicI64,
        slices_purge: LoomAtomicUsize,
        arena_expire: LoomAtomicPurgeExpire,
        subproc_expire: LoomAtomicPurgeExpire,
    }

    // 3-thread model: bound preemptions by default so plain `cargo test`
    // (without `LOOM_MAX_PREEMPTIONS`) matches `scripts/check-concurrency-models.sh`
    // while still honoring an explicit `LOOM_MAX_PREEMPTIONS` override.
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound.get_or_insert(3);
    builder.check(move || {
        // Initial state: arena 0 is due (`At(NOW_MS)`), its previous slices were
        // already re-allocated (`slices_purge == 0`), and `subproc_expire == At(NOW_MS)`.
        let state = LoomArc::new(State {
            purge_delay_ms: LoomAtomicI64::new(LONG_DELAY),
            slices_purge: LoomAtomicUsize::new(0),
            arena_expire: LoomAtomicPurgeExpire::new(PurgeExpire::At(NOW_MS_I64)),
            subproc_expire: LoomAtomicPurgeExpire::new(PurgeExpire::At(NOW_MS_I64)),
        });

        // Thread 1: `Subproc::try_purge_arenas(Scheduled, Partial)` starts under
        // `LONG_DELAY` when `arenas_expire == At(NOW_MS)` is due.
        let purger = {
            let state = LoomArc::clone(&state);
            thread::spawn(move || {
                let delay_ms = state.purge_delay_ms.load(LoomOrdering::Relaxed);
                let immediate_drain = delay_ms == 0;
                if fixed_protocol {
                    let _ = state.subproc_expire.take();
                    loom_fence(LoomOrdering::SeqCst);
                } else if !immediate_drain {
                    state
                        .subproc_expire
                        .store_raw(THROTTLED, LoomOrdering::Release);
                } else {
                    state
                        .subproc_expire
                        .store_raw(PurgeExpire::Unscheduled, LoomOrdering::Release);
                }

                // Scan arena 0 (`ArenaRef::try_purge`).
                let mut min_pending = PurgeExpire::Unscheduled;
                let mut any_purged = false;
                let exp = state.arena_expire.load(LoomOrdering::Acquire);
                if exp != PurgeExpire::Unscheduled {
                    if !immediate_drain && exp.is_pending_at(NOW_MS_I64) {
                        min_pending = exp;
                    } else {
                        let _ = state.arena_expire.take();
                        loom_fence(LoomOrdering::SeqCst);
                        if state.slices_purge.load(LoomOrdering::Relaxed) != 0
                            && state.slices_purge.swap(0, LoomOrdering::AcqRel) != 0
                        {
                            any_purged = true;
                        }
                    }
                }

                if fixed_protocol {
                    if min_pending != PurgeExpire::Unscheduled {
                        let throttle = PurgeExpire::schedule(Some(NOW_MS), (delay_ms / 10).max(1));
                        let rearm = min_pending.max_scheduled(throttle);
                        if state.subproc_expire.arm(rearm) {
                            loom_fence(LoomOrdering::SeqCst);
                            if state.purge_delay_ms.load(LoomOrdering::Relaxed) != delay_ms {
                                loom_on_delay_changed(
                                    &state.purge_delay_ms,
                                    &state.arena_expire,
                                    &state.subproc_expire,
                                    NOW_MS,
                                    true,
                                    true,
                                );
                            }
                        }
                    }
                } else if !immediate_drain && min_pending == PurgeExpire::Unscheduled && !any_purged
                {
                    // Broken post-scan clear from before the fix.
                    state
                        .subproc_expire
                        .store_raw(PurgeExpire::Unscheduled, LoomOrdering::Release);
                }
            })
        };

        // Thread 2: `ArenaRef::schedule_purge` frees a new slice into arena 0.
        let scheduler = {
            let state = LoomArc::clone(&state);
            thread::spawn(move || {
                let delay_ms = state.purge_delay_ms.load(LoomOrdering::Relaxed);
                if delay_ms == 0 {
                    // Immediate purge drains synchronously; nothing queued.
                    return;
                }
                let _ = state.slices_purge.fetch_or(1, LoomOrdering::AcqRel);
                loom_fence(LoomOrdering::SeqCst);
                if state.arena_expire.load(LoomOrdering::Acquire) == PurgeExpire::Unscheduled {
                    let expire = PurgeExpire::schedule(Some(NOW_MS), delay_ms);
                    if state.arena_expire.try_schedule(expire) {
                        loom_fence(LoomOrdering::SeqCst);
                        let armed = if fixed_protocol {
                            state.subproc_expire.arm(expire)
                        } else {
                            state.subproc_expire.try_schedule(expire)
                        };
                        if armed {
                            loom_fence(LoomOrdering::SeqCst);
                        }
                        if state.purge_delay_ms.load(LoomOrdering::Relaxed) != delay_ms {
                            loom_on_delay_changed(
                                &state.purge_delay_ms,
                                &state.arena_expire,
                                &state.subproc_expire,
                                NOW_MS,
                                true,
                                fixed_protocol,
                            );
                        }
                    }
                }
            })
        };

        // Thread 3: `Config::set_purge_delay_ms(0)` switches to immediate purging.
        let setter = {
            let state = LoomArc::clone(&state);
            thread::spawn(move || {
                state.purge_delay_ms.store(0, LoomOrdering::Relaxed);
                loom_on_delay_changed(
                    &state.purge_delay_ms,
                    &state.arena_expire,
                    &state.subproc_expire,
                    NOW_MS,
                    true,
                    fixed_protocol,
                );
            })
        };

        purger.join().expect("purger thread failed");
        scheduler.join().expect("scheduler thread failed");
        setter.join().expect("setter thread failed");

        if state.slices_purge.load(LoomOrdering::Acquire) != 0 {
            assert_eq!(
                state.arena_expire.load(LoomOrdering::Acquire),
                PurgeExpire::DUE_NOW,
                "stranded arena deadline after concurrent purger + schedule + immediate switch"
            );
            assert_eq!(
                state.subproc_expire.load(LoomOrdering::Acquire),
                PurgeExpire::DUE_NOW,
                "stranded arena: subproc_expire wiped or stale while arena still has queued slices"
            );
        }
    });
}

/// Covers the 3-way race between `Subproc::try_purge_arenas`,
/// `ArenaRef::schedule_purge`, and `Config::set_purge_delay_ms(0)`: pre-scan
/// `take` + `SeqCst` handshake + monotonic `arm` never wipes `subproc_expire`
/// or leaves a queued arena unreachable by `collect(false)`.
#[test]
fn try_purge_arenas_vs_schedule_and_delay_tighten_never_strands_arena() {
    run_try_purge_arenas_vs_schedule_and_delay_model(true);
}

/// Negative witness: keeping `subproc_expire` non-zero during the scan and
/// calling post-scan `clear()` wipes a concurrent `schedule_purge` / `DUE_NOW`
/// tightening, stranding the arena behind `subproc_expire == Unscheduled`.
#[test]
#[should_panic(expected = "stranded arena")]
fn broken_post_scan_clear_strands_scheduled_arena() {
    run_try_purge_arenas_vs_schedule_and_delay_model(false);
}

fn run_clockless_try_purge_arenas_vs_schedule_model(fixed_protocol: bool) {
    struct State {
        slices_purge: LoomAtomicUsize,
        arena_expire: LoomAtomicPurgeExpire,
        subproc_expire: LoomAtomicPurgeExpire,
    }

    loom::model(move || {
        // Clockless backend (`now_ms == None`): arena 0 has `DUE_NOW` from a
        // prior `Delayed -> Immediate -> Delayed` toggle.
        let state = LoomArc::new(State {
            slices_purge: LoomAtomicUsize::new(0b01),
            arena_expire: LoomAtomicPurgeExpire::new(PurgeExpire::DUE_NOW),
            subproc_expire: LoomAtomicPurgeExpire::new(PurgeExpire::DUE_NOW),
        });

        // Thread 1: `try_purge_arenas` drains `DUE_NOW` under `DelayedMs` with `now_ms == None`.
        let purger = {
            let state = LoomArc::clone(&state);
            thread::spawn(move || {
                if fixed_protocol {
                    let _ = state.subproc_expire.take();
                    loom_fence(LoomOrdering::SeqCst);
                }

                let mut min_pending = PurgeExpire::Unscheduled;
                let exp = state.arena_expire.load(LoomOrdering::Acquire);
                if exp != PurgeExpire::Unscheduled {
                    if exp.is_pending_at(0) {
                        min_pending = exp;
                    } else {
                        let _ = state.arena_expire.take();
                        loom_fence(LoomOrdering::SeqCst);
                        let _ = state.slices_purge.swap(0, LoomOrdering::AcqRel);
                    }
                }

                if fixed_protocol {
                    let _ = state.subproc_expire.arm(min_pending);
                } else if min_pending == PurgeExpire::Unscheduled {
                    // Broken post-scan clear on `now_ms.is_none()`.
                    state
                        .subproc_expire
                        .store_raw(PurgeExpire::Unscheduled, LoomOrdering::Release);
                }
            })
        };

        // Thread 2: concurrent clockless `schedule_purge` queues bit 1 with `Deferred`.
        let scheduler = {
            let state = LoomArc::clone(&state);
            thread::spawn(move || {
                let _ = state.slices_purge.fetch_or(0b10, LoomOrdering::AcqRel);
                loom_fence(LoomOrdering::SeqCst);
                if state.arena_expire.load(LoomOrdering::Acquire) == PurgeExpire::Unscheduled
                    && state.arena_expire.try_schedule(PurgeExpire::Deferred)
                {
                    loom_fence(LoomOrdering::SeqCst);
                    let _ = state.subproc_expire.arm(PurgeExpire::Deferred);
                }
            })
        };

        purger.join().expect("purger thread failed");
        scheduler.join().expect("scheduler thread failed");

        // Follow-up `Config::set_purge_delay_ms(0)` -> `on_purge_delay_changed()`.
        let any_tightened = state.arena_expire.try_tighten(PurgeExpire::DUE_NOW);
        if fixed_protocol && any_tightened {
            let _ = state.subproc_expire.arm(PurgeExpire::DUE_NOW);
        } else {
            let _ = state.subproc_expire.try_tighten(PurgeExpire::DUE_NOW);
        }

        if (state.slices_purge.load(LoomOrdering::Acquire) & 0b10) != 0 {
            assert_eq!(
                state.arena_expire.load(LoomOrdering::Acquire),
                PurgeExpire::DUE_NOW,
                "stranded clockless arena: arena_expire not tightened to DUE_NOW"
            );
            assert_eq!(
                state.subproc_expire.load(LoomOrdering::Acquire),
                PurgeExpire::DUE_NOW,
                "stranded clockless arena: subproc_expire wiped to Unscheduled"
            );
        }
    });
}

/// Covers clockless `DUE_NOW` draining racing with a concurrent `Deferred`
/// schedule and subsequent `set_purge_delay_ms(0)`: the deferred slice is never
/// hidden behind `subproc_expire == Unscheduled`.
#[test]
fn clockless_try_purge_arenas_vs_schedule_never_strands_deferred_arena() {
    run_clockless_try_purge_arenas_vs_schedule_model(true);
}

/// Negative witness: clearing `subproc_expire` after a clockless pass drops a
/// concurrent `Deferred` schedule on `subproc_expire`, leaving it unreachable
/// after `set_purge_delay_ms(0)`.
#[test]
#[should_panic(expected = "stranded clockless arena")]
fn broken_clockless_post_scan_clear_strands_deferred_arena() {
    run_clockless_try_purge_arenas_vs_schedule_model(false);
}

fn run_try_purge_arenas_rearm_vs_delay_tighten_model(use_seqcst_fence: bool) {
    const LONG_DELAY: i64 = 60_000;
    const SHORT_DELAY: i64 = 1;
    const NOW_MS: u64 = 100;

    struct State {
        purge_delay_ms: LoomAtomicI64,
        arena_expire: LoomAtomicPurgeExpire,
        subproc_expire: LoomAtomicPurgeExpire,
    }

    for all_visited in [true, false] {
        loom::model(move || {
            let state = LoomArc::new(State {
                purge_delay_ms: LoomAtomicI64::new(LONG_DELAY),
                arena_expire: LoomAtomicPurgeExpire::new(PurgeExpire::schedule(
                    Some(NOW_MS),
                    LONG_DELAY,
                )),
                subproc_expire: LoomAtomicPurgeExpire::new(PurgeExpire::At(NOW_MS as i64)),
            });

            // Thread 1: `try_purge_arenas` clears `subproc_expire`, observes a pending
            // arena (or stops early on `purge_budget`), and re-arms `subproc_expire`.
            let purger = {
                let state = LoomArc::clone(&state);
                thread::spawn(move || {
                    let delay_ms = state.purge_delay_ms.load(LoomOrdering::Relaxed);
                    let _ = state.subproc_expire.take();
                    loom_fence(LoomOrdering::SeqCst);

                    let throttle = PurgeExpire::schedule(Some(NOW_MS), (delay_ms / 10).max(1));
                    let rearm = if all_visited {
                        state
                            .arena_expire
                            .load(LoomOrdering::Acquire)
                            .max_scheduled(throttle)
                    } else {
                        throttle
                    };

                    if state.subproc_expire.arm(rearm) {
                        if use_seqcst_fence {
                            loom_fence(LoomOrdering::SeqCst);
                        }
                        if state.purge_delay_ms.load(LoomOrdering::Relaxed) != delay_ms {
                            loom_on_delay_changed(
                                &state.purge_delay_ms,
                                &state.arena_expire,
                                &state.subproc_expire,
                                NOW_MS,
                                use_seqcst_fence,
                                true,
                            );
                        }
                    }
                })
            };

            // Thread 2: `Config::set_purge_delay_ms(SHORT_DELAY)` tightens deadlines.
            let setter = {
                let state = LoomArc::clone(&state);
                thread::spawn(move || {
                    state
                        .purge_delay_ms
                        .store(SHORT_DELAY, LoomOrdering::Relaxed);
                    loom_on_delay_changed(
                        &state.purge_delay_ms,
                        &state.arena_expire,
                        &state.subproc_expire,
                        NOW_MS,
                        use_seqcst_fence,
                        true,
                    );
                })
            };

            purger.join().expect("purger thread failed");
            setter.join().expect("setter thread failed");

            let expected = PurgeExpire::schedule(Some(NOW_MS), SHORT_DELAY);
            assert_eq!(
                state.arena_expire.load(LoomOrdering::Acquire),
                expected,
                "stale arena deadline after concurrent re-arm + set_purge_delay_ms"
            );
            assert_eq!(
                state.subproc_expire.load(LoomOrdering::Acquire),
                expected,
                "stale subproc deadline after concurrent re-arm + set_purge_delay_ms (all_visited={all_visited})"
            );
        });
    }
}

/// Covers `try_purge_arenas` re-arming `subproc_expire` (both from `min_pending`
/// and from a budget-capped throttle) racing with `Config::set_purge_delay_ms`:
/// the post-rearm `SeqCst` handshake guarantees neither arena nor subprocess
/// retains a stale long deadline.
#[test]
fn try_purge_arenas_rearm_and_delay_tighten_never_leave_stale_deadline() {
    run_try_purge_arenas_rearm_vs_delay_tighten_model(true);
}

/// Negative witness: omitting the post-rearm `SeqCst` handshake allows a stale
/// throttle deadline written by `try_purge_arenas` to survive `set_purge_delay_ms`.
#[test]
#[should_panic(expected = "stale subproc deadline")]
fn broken_try_purge_arenas_rearm_without_seqcst_leaves_stale_deadline() {
    run_try_purge_arenas_rearm_vs_delay_tighten_model(false);
}

const THP_MODEL_THRESHOLD: usize = 32;

/// Loom mirror of `Subproc::thp_bytes_used` and `on_thp_enabled`
/// (`src/allocator/arena.rs`).
struct ThpModelState {
    arena_used_bytes: LoomAtomicUsize,
    allow_thp: LoomAtomicBool,
    thp_armed: LoomAtomicBool,
}

impl ThpModelState {
    fn new() -> Self {
        Self {
            arena_used_bytes: LoomAtomicUsize::new(0),
            allow_thp: LoomAtomicBool::new(false),
            thp_armed: LoomAtomicBool::new(false),
        }
    }

    fn bytes_used(&self, bytes: usize) {
        if self.thp_armed.load(LoomOrdering::Relaxed) {
            return;
        }
        let prev = self
            .arena_used_bytes
            .fetch_add(bytes, LoomOrdering::Relaxed);
        if prev + bytes < THP_MODEL_THRESHOLD {
            return;
        }
        if prev < THP_MODEL_THRESHOLD {
            loom_fence(LoomOrdering::SeqCst);
        }
        if !self.allow_thp.load(LoomOrdering::Relaxed) {
            return;
        }
        let _ = self.thp_armed.swap(true, LoomOrdering::AcqRel);
    }

    fn on_thp_enabled(&self) {
        if !self.thp_armed.load(LoomOrdering::Relaxed) {
            loom_fence(LoomOrdering::SeqCst);
            if self.allow_thp.load(LoomOrdering::Relaxed)
                && self.arena_used_bytes.load(LoomOrdering::Relaxed) >= THP_MODEL_THRESHOLD
            {
                let _ = self.thp_armed.swap(true, LoomOrdering::AcqRel);
            }
        }
    }
}

/// Covers `Subproc::thp_bytes_used` (using `Relaxed` `fetch_add` and emitting a
/// `SeqCst` fence only on the `prev < THRESHOLD <= prev + bytes` crossing)
/// racing against `Config::set_allow_thp(true)` -> `on_thp_enabled()` and steady-state
/// allocations above the threshold: whenever `allow_thp` is enabled and used bytes
/// are at or above `THRESHOLD`, `thp_armed` is guaranteed to latch.
#[test]
fn thp_threshold_crossing_fences_only_on_crossing_and_never_misses_arm() {
    loom::model(|| {
        let state = LoomArc::new(ThpModelState::new());

        // Thread 1 crosses the threshold (`0 -> THRESHOLD`), executing the single
        // crossing `SeqCst` fence, then allocates another page above the threshold
        // (`prev >= THRESHOLD`, no fence).
        let crossed_and_steady = {
            let state = LoomArc::clone(&state);
            thread::spawn(move || {
                state.bytes_used(THP_MODEL_THRESHOLD);
                state.bytes_used(8);
            })
        };

        // Thread 2 concurrently enables `AllowThp` and runs `on_thp_enabled()`.
        let enabler = {
            let state = LoomArc::clone(&state);
            thread::spawn(move || {
                let options_lock = LoomAtomicUsize::new(0);
                assert_eq!(options_lock.swap(1, LoomOrdering::Acquire), 0);
                state.allow_thp.store(true, LoomOrdering::Relaxed);
                options_lock.store(0, LoomOrdering::Release);
                state.on_thp_enabled();
            })
        };

        crossed_and_steady.join().expect("allocator thread failed");
        enabler.join().expect("enabler thread failed");

        assert!(
            state.thp_armed.load(LoomOrdering::Acquire),
            "THP failed to arm despite allow_thp=true and arena_used_bytes >= THRESHOLD"
        );
    });
}

/// Models `ForeignPage::try_push_remote_free_owned_once`: a single-shot strong
/// CAS that publishes only when `OWNED_BIT` is already set, never claiming an
/// unowned abandoned page.
fn try_push_owned_once_word(cell: &LoomAtomicUsize, next: &LoomAtomicUsize, head: usize) -> bool {
    let expected = ThreadFreeWord::from_raw_addr(cell.load(LoomOrdering::Relaxed));
    if !expected.is_owned() {
        return false;
    }
    next.store(head_bits(expected.raw_addr()), LoomOrdering::Relaxed);
    let new = ThreadFreeWord::from_raw_addr(head | ThreadFreeWord::OWNED_BIT);
    cell.compare_exchange(
        expected.raw_addr(),
        new.raw_addr(),
        LoomOrdering::AcqRel,
        LoomOrdering::Relaxed,
    )
    .is_ok()
}

/// Covers `try_free_atomic`'s foreign single-shot owned-only CAS racing an
/// abandoning owner (`release_ownership_word`) and a concurrent claimer
/// (`claim_word`):
/// - `try_free_atomic` never flips `OWNED_BIT` from 0 to 1 (never claims).
/// - If `try_free_atomic` returns `true`, the block is visible to the owner or
///   winning claimer and never lost.
/// - If `try_free_atomic` returns `false`, the block is NOT on the list so a
///   deferred normal free will publish it exactly once without duplication.
#[test]
fn try_free_atomic_racing_abandon_and_claim_never_claims_or_loses_block() {
    loom::model(|| {
        let cell = LoomArc::new(LoomAtomicUsize::new(ThreadFreeWord::OWNED_BIT));
        let next_a = LoomArc::new(LoomAtomicUsize::new(0));
        let next_b = LoomArc::new(LoomAtomicUsize::new(0));
        let owner_released = LoomArc::new(LoomAtomicBool::new(false));

        // Runs on the model's main thread, which would otherwise only wait: a
        // thread less makes the exploration much shorter.
        let owner = {
            let cell = LoomArc::clone(&cell);
            let owner_released = LoomArc::clone(&owner_released);
            move || {
                // Attempt to abandon (clear OWNED_BIT); if a concurrent push
                // happened first, collect what was pushed and release again.
                loop {
                    let cur = ThreadFreeWord::from_raw_addr(cell.load(LoomOrdering::Relaxed));
                    let new = cur.with_owner(ThreadFreeOwner::Unowned).raw_addr();
                    if cell
                        .compare_exchange_weak(
                            cur.raw_addr(),
                            new,
                            LoomOrdering::Release,
                            LoomOrdering::Relaxed,
                        )
                        .is_ok()
                    {
                        owner_released.store(true, LoomOrdering::Release);
                        return;
                    }
                }
            }
        };

        let atomic_freer = {
            let cell = LoomArc::clone(&cell);
            let next_a = LoomArc::clone(&next_a);
            thread::spawn(move || try_push_owned_once_word(&cell, &next_a, HEAD_A))
        };

        let claimer = {
            let cell = LoomArc::clone(&cell);
            let next_b = LoomArc::clone(&next_b);
            thread::spawn(move || {
                let claimed = claim_word(&cell);
                if claimed {
                    // Normal remote push of HEAD_B is not needed; claimer simply collects.
                    let head = collect_word(&cell);
                    (true, head, next_b.load(LoomOrdering::Relaxed))
                } else {
                    (false, 0, 0)
                }
            })
        };

        owner();
        let pushed_atomic = atomic_freer.join().expect("atomic freer failed");
        let (claimed, claimed_head, _) = claimer.join().expect("claimer failed");

        assert!(owner_released.load(LoomOrdering::Acquire));

        // Collect whatever remains if the claimer ran before owner released.
        let mut seen = [false; 2];
        if claimed {
            // Claimer holds OWNED_BIT; `atomic_freer` may have published HEAD_A
            // either before `claimer`'s first collect or while `claimer` still
            // holds OWNED_BIT afterward. Both lists belong to `claimer`.
            assert!(
                ThreadFreeWord::from_raw_addr(cell.load(LoomOrdering::Acquire)).is_owned(),
                "claimer must retain ownership after claiming"
            );
            mark_reachable(claimed_head, &next_a, &next_b, &mut seen);
            let after_claim_head = collect_word(&cell);
            mark_reachable(after_claim_head, &next_a, &next_b, &mut seen);
        } else {
            // Owner released after claimer failed, so OWNED_BIT must be clear:
            // `try_free_atomic` must NEVER have flipped OWNED_BIT 0 -> 1.
            let final_word = ThreadFreeWord::from_raw_addr(cell.load(LoomOrdering::Acquire));
            assert!(
                !final_word.is_owned(),
                "try_free_atomic illegally claimed an unowned abandoned page"
            );
            mark_reachable(
                head_bits(final_word.raw_addr()),
                &next_a,
                &next_b,
                &mut seen,
            );
        }

        assert_eq!(
            seen[0], pushed_atomic,
            "HEAD_A presence on list ({}) must match try_free_atomic return ({pushed_atomic})",
            seen[0]
        );
        assert!(!seen[1]);
    });
}

fn run_once_cell_publication_model(publish_ordering: LoomOrdering, first_init_fails: bool) {
    const ONCE_UNINIT: usize = 0;
    const ONCE_DONE: usize = 1;
    const PUBLISHED: usize = 0xCAFE_BABE;

    struct ModelOnceCell {
        state: LoomAtomicUsize,
        lock: loom::sync::Mutex<()>,
        value: LoomUnsafeCell<usize>,
        init_runs: LoomAtomicUsize,
        fail_first: LoomAtomicBool,
    }

    impl ModelOnceCell {
        fn new(fail_first: bool) -> Self {
            Self {
                state: LoomAtomicUsize::new(ONCE_UNINIT),
                lock: loom::sync::Mutex::new(()),
                value: LoomUnsafeCell::new(0),
                init_runs: LoomAtomicUsize::new(0),
                fail_first: LoomAtomicBool::new(fail_first),
            }
        }

        fn read_value(&self) -> usize {
            self.value.with(|ptr| unsafe { *ptr })
        }

        fn peek(&self) -> Option<usize> {
            (self.state.load(LoomOrdering::Acquire) == ONCE_DONE).then(|| self.read_value())
        }

        fn get(&self, tid: usize, publish_ordering: LoomOrdering) -> Option<usize> {
            if self.state.load(LoomOrdering::Acquire) != ONCE_DONE
                && !self.init_slow(tid, publish_ordering)
            {
                return None;
            }
            Some(self.read_value())
        }

        fn init_slow(&self, tid: usize, publish_ordering: LoomOrdering) -> bool {
            let state = self.state.load(LoomOrdering::Acquire);
            if state == ONCE_DONE {
                return true;
            }
            assert_ne!(state, tid, "unexpected same-thread reentrancy");
            let guard = self.lock.lock().expect("lock poisoned");
            if self.state.load(LoomOrdering::Acquire) == ONCE_DONE {
                return true;
            }
            self.state.store(tid, LoomOrdering::Release);

            struct FinishOnDrop<'a> {
                state: &'a LoomAtomicUsize,
                completed: bool,
                publish_ordering: LoomOrdering,
                _guard: loom::sync::MutexGuard<'a, ()>,
            }
            impl Drop for FinishOnDrop<'_> {
                fn drop(&mut self) {
                    self.state.store(
                        if self.completed {
                            ONCE_DONE
                        } else {
                            ONCE_UNINIT
                        },
                        self.publish_ordering,
                    );
                }
            }

            let mut finish = FinishOnDrop {
                state: &self.state,
                completed: false,
                publish_ordering,
                _guard: guard,
            };
            if self.fail_first.swap(false, LoomOrdering::AcqRel) {
                // Simulates an aborted/unwound first init: drop restores `ONCE_UNINIT`
                // before unlocking so the waiter can complete initialization.
                return false;
            }
            self.init_runs.fetch_add(1, LoomOrdering::Relaxed);
            self.value.with_mut(|ptr| unsafe { *ptr = PUBLISHED });
            finish.completed = true;
            true
        }
    }

    loom::model(move || {
        let cell = LoomArc::new(ModelOnceCell::new(first_init_fails));

        let t1 = {
            let cell = LoomArc::clone(&cell);
            thread::spawn(move || cell.get(8, publish_ordering))
        };
        let t2 = {
            let cell = LoomArc::clone(&cell);
            thread::spawn(move || cell.get(12, publish_ordering))
        };
        let peeked = cell.peek();

        let r1 = t1.join().expect("thread 1 failed");
        let r2 = t2.join().expect("thread 2 failed");

        if let Some(v) = peeked {
            assert_eq!(v, PUBLISHED);
        }
        if first_init_fails {
            // Exactly one thread hit the simulated failure; the other published.
            assert!(
                (r1.is_none() && r2 == Some(PUBLISHED)) || (r1 == Some(PUBLISHED) && r2.is_none()),
                "unexpected outcomes under failed first init: r1={r1:?}, r2={r2:?}"
            );
            assert_eq!(cell.peek(), Some(PUBLISHED));
        } else {
            assert_eq!(r1, Some(PUBLISHED));
            assert_eq!(r2, Some(PUBLISHED));
        }
        assert_eq!(cell.init_runs.load(LoomOrdering::Relaxed), 1);
    });
}

/// Covers the non-reentrant `OnceCell` (`os.rs`) publication protocol across
/// two racing `get` initializers and a concurrent lock-free `peek` reader,
/// including rollback of `ONCE_UNINIT` when an initial attempt exits early.
#[test]
fn once_cell_publication_orders_value_before_done_for_get_and_peek() {
    run_once_cell_publication_model(LoomOrdering::Release, false);
    run_once_cell_publication_model(LoomOrdering::Release, true);
}

/// Negative witness: weakening the `ONCE_DONE` store from `Release` to
/// `Relaxed` breaks happens-before to a concurrent `peek` / fast-path `get`,
/// which Loom reports as a C11 data race on the payload `UnsafeCell`.
#[test]
#[should_panic(expected = "Causality violation")]
fn broken_once_cell_relaxed_publish_races_with_concurrent_readers() {
    run_once_cell_publication_model(LoomOrdering::Relaxed, false);
}
