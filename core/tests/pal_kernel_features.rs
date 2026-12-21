//! Small 4 MiB fixed-region heap and lock-free `try_alloc_atomic` /
//! `try_alloc_zeroed_atomic` / `try_free_atomic` via composed `rimalloc-core`
//! parts.

#![cfg(all(unix, not(miri)))]

use core::alloc::Layout;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicUsize, Ordering};

use rimalloc_core::parts::{
    ContextTls, FixedRegion, ManualExit, SpinLock, ThreadContext, ThreadContextSource, ThreadYield,
};
use rimalloc_core::{Allocator, Heap, Pal, Stats};

#[path = "support/pal_embedder.rs"]
mod embedder;

const ADDRESS_BASE: usize = 0x2000_0000_0000;
static RELAX_CALLS: AtomicUsize = AtomicUsize::new(0);

struct CountingYield;

impl ThreadYield for CountingYield {
    fn yield_now() {
        RELAX_CALLS.fetch_add(1, Ordering::Relaxed);
        std::thread::yield_now();
    }
}

struct KernelCtx;

// SAFETY: each thread gets its own zeroed `ThreadContext` and tears it down on exit.
unsafe impl ThreadContextSource for KernelCtx {
    fn current() -> NonNull<ThreadContext> {
        embedder::thread_context(|| unsafe { ALLOC.thread_exit() })
    }
}

struct KernelPal;

// SAFETY: composes shipped parts with a 256 MiB address span and 2 MiB arena floor.
unsafe impl Pal for KernelPal {
    type Tls = ContextTls<KernelCtx>;
    type Memory = FixedRegion<ADDRESS_BASE, 28, { 2 << 20 }>;
    type Lock = SpinLock<ManualExit<KernelCtx, CountingYield>>;
    type Threads = ManualExit<KernelCtx, CountingYield>;
    type Services = embedder::PosixServices;
}

static ALLOC: Allocator<KernelPal> = Allocator::new();

#[test]
fn small_arena_and_atomic_fast_paths() {
    let small_layout = Layout::from_size_align(64, 16).unwrap();
    let relax_before = RELAX_CALLS.load(Ordering::Relaxed);
    assert!(unsafe { ALLOC.try_alloc_atomic(small_layout) }.is_none());
    assert_eq!(RELAX_CALLS.load(Ordering::Relaxed), relax_before);

    const HEAP_BYTES: usize = 4 << 20;
    let region = embedder::map_in_span(ADDRESS_BASE, 16 << 20, 16, HEAP_BYTES);
    unsafe { region.as_ptr().write_bytes(0xA5, HEAP_BYTES) };
    assert!(unsafe { ALLOC.add_region(region, HEAP_BYTES, false) });

    let anchor = ALLOC.allocate(small_layout).expect("warmup anchor");

    let p1 = unsafe { ALLOC.try_alloc_atomic(small_layout) }.expect("atomic fast path hit");
    assert_eq!(p1.as_ptr() as usize % 16, 0);
    assert!(unsafe { ALLOC.usable_size(p1) } >= 64);

    let p2 = unsafe { ALLOC.try_alloc_zeroed_atomic(small_layout) }
        .expect("atomic zeroed fast path hit");
    assert_eq!(p2.as_ptr() as usize % 16, 0);
    let bytes = unsafe { core::slice::from_raw_parts(p2.as_ptr(), 64) };
    assert!(bytes.iter().all(|&b| b == 0));

    let zst = Layout::from_size_align(0, 1).unwrap();
    let big = Layout::from_size_align(4096, 16).unwrap();
    let over_aligned = Layout::from_size_align(64, 2048).unwrap();
    assert!(unsafe { ALLOC.try_alloc_atomic(zst) }.is_none());
    assert!(unsafe { ALLOC.try_alloc_atomic(big) }.is_none());
    assert!(unsafe { ALLOC.try_alloc_atomic(over_aligned) }.is_none());

    let small_aligned = Layout::from_size_align(4, 16).unwrap();
    if let Some(p_sa) = unsafe { ALLOC.try_alloc_atomic(small_aligned) } {
        assert_eq!(p_sa.as_ptr() as usize % 16, 0);
        unsafe { ALLOC.deallocate(p_sa, small_aligned) };
    }

    assert!(unsafe { ALLOC.try_free_atomic(p1) });
    assert!(unsafe { ALLOC.try_free_atomic(p2) });
    assert!(
        !unsafe { ALLOC.try_free_atomic(anchor.cast()) },
        "last live block on a page must return false from try_free_atomic"
    );
    unsafe { ALLOC.deallocate(anchor.cast(), small_layout) };

    let block_layout = Layout::from_size_align(4000, 8).unwrap();
    let mut blocks = Vec::new();
    for _ in 0..1024 {
        let Ok(slice) = ALLOC.allocate(block_layout) else {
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
        unsafe { ALLOC.deallocate(p, block_layout) };
    }

    for &size in &[100 * 1024, 256 * 1024, 512 * 1024] {
        let large_layout = Layout::from_size_align(size, 16).unwrap();
        let slice = ALLOC
            .allocate_zeroed(large_layout)
            .expect("large object in (84.7 KiB, 512 KiB] must succeed in 4 MiB fixed heap");
        assert!(slice.len() >= size);
        let bytes = unsafe { core::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), size) };
        assert!(bytes.iter().all(|&b| b == 0));
        unsafe { ALLOC.deallocate(slice.cast(), large_layout) };
    }
    ALLOC.collect(true);

    let heap = Heap::<KernelPal>::new().expect("isolated heap in 4 MiB fixed region");
    let hblock = heap
        .allocate_zeroed(small_layout)
        .expect("heap small alloc");
    let snap = Stats::capture::<KernelPal>();
    assert!(snap.reserved_bytes > 0);
    assert!(snap.committed_bytes >= snap.reserved_bytes);
    assert!(snap.arena_count >= 1);
    assert!(snap.active_threads >= 1);
    unsafe { heap.deallocate(hblock.cast(), small_layout) };
    drop(heap);
}
