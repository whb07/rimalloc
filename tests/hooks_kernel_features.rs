//! Kernel-oriented `hooks` features: small 4 MiB fixed region donation and
//! lock-free `try_alloc_atomic` / `try_alloc_zeroed_atomic` / `try_free_atomic`.
//! Build with `--cfg rimalloc_pal="hooks"`.

#![cfg(rimalloc_pal = "hooks")]

use core::alloc::Layout;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicUsize, Ordering};

use rimalloc::hooks::{self, Platform as _};
use rimalloc::{Heap, Rimalloc, Stats};

#[path = "support/hooks_embedder.rs"]
mod embedder;

static RELAX_CALLS: AtomicUsize = AtomicUsize::new(0);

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

    fn relax() {
        RELAX_CALLS.fetch_add(1, Ordering::Relaxed);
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
fn small_arena_and_atomic_fast_paths() {
    // Before any heap is initialized, `try_alloc_atomic` must return None
    // without touching any lock or platform callback.
    let small_layout = Layout::from_size_align(64, 16).unwrap();
    let relax_before = RELAX_CALLS.load(Ordering::Relaxed);
    assert!(unsafe { hooks::try_alloc_atomic(small_layout) }.is_none());
    assert!(unsafe { Rimalloc.try_alloc_atomic(small_layout) }.is_none());
    assert_eq!(RELAX_CALLS.load(Ordering::Relaxed), relax_before);

    // Donate only 4 MiB total (far below the old 32 MiB minimum!).
    const HEAP_BYTES: usize = 4 << 20;
    let region = embedder::map_in_span(KernelBoard::ADDRESS_BASE, 16 << 20, 16, HEAP_BYTES);
    unsafe { region.as_ptr().write_bytes(0xA5, HEAP_BYTES) };
    assert!(unsafe { hooks::add_region(region, HEAP_BYTES, false) });

    // Warm the current thread's local small page for 64-byte blocks and keep
    // one block live so subsequent `try_free_atomic` calls leave `used >= 1`.
    let anchor = Rimalloc.allocate(small_layout).expect("warmup anchor");

    // Now `try_alloc_atomic` and `try_alloc_zeroed_atomic` must succeed!
    let p1 = unsafe { hooks::try_alloc_atomic(small_layout) }.expect("atomic fast path hit");
    assert_eq!(p1.as_ptr() as usize % 16, 0);
    assert!(unsafe { Rimalloc.usable_size(p1) } >= 64);

    let p2 = unsafe { Rimalloc.try_alloc_zeroed_atomic(small_layout) }
        .expect("atomic zeroed fast path hit");
    assert_eq!(p2.as_ptr() as usize % 16, 0);
    let bytes = unsafe { core::slice::from_raw_parts(p2.as_ptr(), 64) };
    assert!(bytes.iter().all(|&b| b == 0));

    // Oversized, zero-sized, or unwarmed over-aligned requests return None.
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

    // Lock-free `try_free_atomic` succeeds while `used > 1`, then fails closed
    // on the final live block (`anchor`) so the page is never retired in atomic context.
    assert!(unsafe { hooks::try_free_atomic(p1) });
    assert!(unsafe { Rimalloc.try_free_atomic(p2) });
    assert!(
        !unsafe { hooks::try_free_atomic(anchor.cast()) },
        "last live block on a page must return false from try_free_atomic"
    );
    unsafe { Rimalloc.deallocate(anchor.cast(), small_layout) };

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
    // (`try_find_and_clear_generic` higher-bin fallback) and verify `Stats::capture()`.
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
}
