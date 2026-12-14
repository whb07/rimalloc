//! Kernel-oriented `hooks` features: small 4 MiB fixed region donation,
//! IRQ/preemption-safe `lock_enter`/`lock_exit` nesting, and lock-free
//! `try_alloc_atomic` / `try_alloc_zeroed_atomic`. Build with `--cfg mi_pal="hooks"`.

#![cfg(mi_pal = "hooks")]

use core::alloc::Layout;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::cell::Cell;

use rimalloc::hooks::{self, Platform as _};
use rimalloc::{Heap, Rimalloc, Stats};

#[path = "support/hooks_embedder.rs"]
mod embedder;

// Track per-thread IRQ-mask nesting depth + global call counts to verify that
// every `lock_enter` is paired LIFO with `lock_exit`, and that `try_alloc_atomic`
// never acquires any lock.
thread_local! {
    static IRQ_DEPTH: Cell<usize> = const { Cell::new(0) };
}
static LOCK_ENTER_CALLS: AtomicUsize = AtomicUsize::new(0);
static LOCK_EXIT_CALLS: AtomicUsize = AtomicUsize::new(0);

struct KernelBoard;

// SAFETY: `embedder` provides distinct zeroed per-thread contexts and invokes
// `thread_exit` on thread teardown; donated regions lie inside the configured
// address span and remain exclusively owned.
unsafe impl hooks::Platform for KernelBoard {
    fn thread_context() -> NonNull<hooks::ThreadContext> {
        embedder::thread_context()
    }

    const MIN_ARENA_SIZE: usize = 2 << 20;
    const ADDRESS_BASE: usize = 0x2000_0000_0000;
    const VIRTUAL_ADDRESS_BITS: usize = 28; // 256 MiB span -> tiny page map!

    fn lock_enter() -> usize {
        LOCK_ENTER_CALLS.fetch_add(1, Ordering::Relaxed);
        IRQ_DEPTH.with(|depth| {
            let prev = depth.get();
            depth.set(prev + 1);
            // Encode a non-trivial saved token verifying exact pass-through.
            0xA500_0000 | prev
        })
    }

    unsafe fn lock_exit(state: usize) {
        LOCK_EXIT_CALLS.fetch_add(1, Ordering::Relaxed);
        assert_eq!(state & !0xFFFF, 0xA500_0000, "corrupted lock state token");
        let expected_prev = state & 0xFFFF;
        IRQ_DEPTH.with(|depth| {
            let cur = depth.get();
            assert_eq!(
                cur,
                expected_prev + 1,
                "out-of-order lock_exit: cur={cur}, expected_prev={expected_prev}"
            );
            depth.set(expected_prev);
        });
    }

    fn relax() {
        // Under single-threaded or unnested contention the contended lock's
        // `lock_enter` mask is released before spinning.
        std::thread::yield_now();
    }

    fn diagnostic(msg: &[u8]) {
        embedder::diagnostic(msg);
    }

    fn abort() -> ! {
        embedder::abort()
    }
}

rimalloc::set_platform!(KernelBoard);

#[test]
fn small_arena_irq_lock_hooks_and_atomic_fast_path() {
    // Before any heap is initialized, `try_alloc_atomic` must return None
    // without acquiring any lock.
    let small_layout = Layout::from_size_align(64, 16).unwrap();
    let enters_before = LOCK_ENTER_CALLS.load(Ordering::Relaxed);
    assert!(unsafe { hooks::try_alloc_atomic(small_layout) }.is_none());
    assert!(unsafe { Rimalloc.try_alloc_atomic(small_layout) }.is_none());
    assert_eq!(LOCK_ENTER_CALLS.load(Ordering::Relaxed), enters_before);

    // Donate only 4 MiB total (far below the old 32 MiB minimum!).
    const HEAP_BYTES: usize = 4 << 20;
    let region = embedder::map_in_span(KernelBoard::ADDRESS_BASE, 16 << 20, 16, HEAP_BYTES);
    unsafe { region.as_ptr().write_bytes(0xA5, HEAP_BYTES) };
    assert!(unsafe { hooks::add_region(region, HEAP_BYTES, false) });
    assert!(
        LOCK_ENTER_CALLS.load(Ordering::Relaxed) > 0,
        "add_region must exercise lock_enter"
    );
    assert_eq!(
        LOCK_ENTER_CALLS.load(Ordering::Relaxed),
        LOCK_EXIT_CALLS.load(Ordering::Relaxed),
        "every lock_enter must match lock_exit"
    );
    IRQ_DEPTH.with(|d| assert_eq!(d.get(), 0));

    // Warm the current thread's local small page for 64-byte blocks.
    let warm = Rimalloc.allocate(small_layout).expect("warmup");
    unsafe { Rimalloc.deallocate(warm.cast(), small_layout) };

    // Now `try_alloc_atomic` and `try_alloc_zeroed_atomic` must succeed with
    // ZERO lock_enter calls!
    let enters = LOCK_ENTER_CALLS.load(Ordering::Relaxed);
    let p1 = unsafe { hooks::try_alloc_atomic(small_layout) }.expect("atomic fast path hit");
    assert_eq!(p1.as_ptr() as usize % 16, 0);
    assert!(unsafe { Rimalloc.usable_size(p1) } >= 64);

    let p2 = unsafe { Rimalloc.try_alloc_zeroed_atomic(small_layout) }
        .expect("atomic zeroed fast path hit");
    assert_eq!(p2.as_ptr() as usize % 16, 0);
    let bytes = unsafe { core::slice::from_raw_parts(p2.as_ptr(), 64) };
    assert!(bytes.iter().all(|&b| b == 0));

    // Oversized, zero-sized, or unwarmed over-aligned requests return None without taking locks.
    let zst = Layout::from_size_align(0, 1).unwrap();
    let big = Layout::from_size_align(4096, 16).unwrap();
    let over_aligned = Layout::from_size_align(64, 2048).unwrap();
    assert!(unsafe { hooks::try_alloc_atomic(zst) }.is_none());
    assert!(unsafe { hooks::try_alloc_atomic(big) }.is_none());
    assert!(unsafe { hooks::try_alloc_atomic(over_aligned) }.is_none());

    // `0 < size < align <= 16` must not trip debug padding/tracking assertions.
    let small_aligned = Layout::from_size_align(4, 16).unwrap();
    let p_sa = unsafe { hooks::try_alloc_atomic(small_aligned) };
    if let Some(p_sa) = p_sa {
        assert_eq!(p_sa.as_ptr() as usize % 16, 0);
        unsafe { Rimalloc.deallocate(p_sa, small_aligned) };
    }

    assert_eq!(
        LOCK_ENTER_CALLS.load(Ordering::Relaxed),
        enters,
        "try_alloc_atomic must never take any allocator lock"
    );

    unsafe {
        Rimalloc.deallocate(p1, small_layout);
        Rimalloc.deallocate(p2, small_layout);
    }

    // Verify > 3 MiB of the 4 MiB region is usable (using 4000-byte blocks so
    // debug padding still fits inside the 4 KiB size class).
    let block_layout = Layout::from_size_align(4000, 8).unwrap();
    let mut blocks = Vec::new();
    for _ in 0..1024 {
        let Ok(slice) = Rimalloc.allocate(block_layout) else {
            break;
        };
        blocks.push(slice.cast::<u8>());
    }
    assert!(
        blocks.len() * 4000 >= 3 << 20,
        "expected >= 3 MiB usable from a 4 MiB region, got {} KiB",
        (blocks.len() * 4000) / 1024
    );
    for p in blocks {
        unsafe { Rimalloc.deallocate(p, block_layout) };
    }

    // Verify large-object sizes in (84.7 KiB, 512 KiB] succeed in a 4 MiB
    // fixed-region heap via singleton fallback instead of OOMing on 4 MiB large pages,
    // and that subsequent small allocations can reuse chunks tagged by larger bins.
    for &size in &[100 * 1024, 256 * 1024, 512 * 1024] {
        let large_layout = Layout::from_size_align(size, 16).unwrap();
        let slice = Rimalloc
            .allocate_zeroed(large_layout)
            .expect("large object in (84.7 KiB, 512 KiB] must succeed in 4 MiB fixed heap");
        assert!(slice.len() >= size);
        let bytes = unsafe { core::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), size) };
        assert!(bytes.iter().all(|&b| b == 0));
        unsafe { Rimalloc.deallocate(slice.cast(), large_layout) };
    }
    Rimalloc.collect(true);

    // Re-allocate small pages after Chunk 0 was tagged by medium/singleton pages
    // (`mi_bbitmap_try_find_and_clear_generic` higher-bin fallback) and verify
    // `Stats::capture()` unlocks nested `subprocs_lock` / `heaps_lock` in strict
    // LIFO order (checked by `KernelBoard::lock_exit`).
    let heap = Heap::new().expect("isolated heap in 4 MiB fixed region");
    let hblock = heap
        .allocate_zeroed(small_layout)
        .expect("heap small alloc");
    let snap = Stats::capture();
    assert!(snap.reserved_bytes > 0);
    assert!(snap.committed_bytes >= snap.reserved_bytes);
    assert!(snap.arena_count >= 1);
    assert!(snap.active_threads >= 1);
    unsafe { heap.deallocate(hblock.cast(), small_layout) };
    drop(heap);

    assert_eq!(
        LOCK_ENTER_CALLS.load(Ordering::Relaxed),
        LOCK_EXIT_CALLS.load(Ordering::Relaxed)
    );
    IRQ_DEPTH.with(|d| assert_eq!(d.get(), 0));
}
