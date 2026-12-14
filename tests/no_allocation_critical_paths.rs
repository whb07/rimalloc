use core::alloc::{GlobalAlloc, Layout};
use core::cell::Cell;
use std::alloc::System;
use std::sync::atomic::{AtomicUsize, Ordering};

use rimalloc::{Heap, Rimalloc, Stats};

struct DetectingAllocator;

thread_local! {
    static IN_CRITICAL_PATH: Cell<bool> = const { Cell::new(false) };
}

static GLOBAL_ALLOC_CALLS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for DetectingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_global_allocator_call();
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        record_global_allocator_call();
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record_global_allocator_call();
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: DetectingAllocator = DetectingAllocator;

fn record_global_allocator_call() {
    if IN_CRITICAL_PATH.with(Cell::get) {
        GLOBAL_ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
    }
}

struct CriticalPathGuard;

impl CriticalPathGuard {
    fn enter() -> Self {
        IN_CRITICAL_PATH.with(|flag| flag.set(true));
        Self
    }
}

impl Drop for CriticalPathGuard {
    fn drop(&mut self) {
        IN_CRITICAL_PATH.with(|flag| flag.set(false));
    }
}

fn assert_no_global_allocations(name: &str, f: fn() -> bool) {
    IN_CRITICAL_PATH.with(|flag| flag.set(false));
    GLOBAL_ALLOC_CALLS.store(0, Ordering::Relaxed);

    let ok = {
        let _guard = CriticalPathGuard::enter();
        f()
    };

    assert!(ok, "{name} failed");
    assert_eq!(GLOBAL_ALLOC_CALLS.load(Ordering::Relaxed), 0, "{name}");
}

fn alloc_free_roundtrip() -> bool {
    let layout = Layout::from_size_align(64, 8).unwrap();
    let Ok(slice) = Rimalloc.allocate(layout) else {
        return false;
    };
    unsafe { Rimalloc.deallocate(slice.cast(), layout) };
    true
}

fn small_alloc_free_roundtrip() -> bool {
    let layout = Layout::from_size_align(32, 8).unwrap();
    let Ok(slice) = Rimalloc.allocate(layout) else {
        return false;
    };
    unsafe { Rimalloc.deallocate(slice.cast(), layout) };
    true
}

fn aligned_alloc_free_roundtrip() -> bool {
    let layout = Layout::from_size_align(128, 64).unwrap();
    let Ok(slice) = Rimalloc.allocate(layout) else {
        return false;
    };
    let ok = (slice.as_ptr().cast::<u8>() as usize).is_multiple_of(64);
    unsafe { Rimalloc.deallocate(slice.cast(), layout) };
    ok
}

fn grow_zeroed_roundtrip() -> bool {
    let old = Layout::from_size_align(32, 8).unwrap();
    let new = Layout::from_size_align(96, 8).unwrap();
    let Ok(slice) = Rimalloc.allocate(old) else {
        return false;
    };
    let Ok(grown) = (unsafe { Rimalloc.grow_zeroed(slice.cast(), old, new) }) else {
        unsafe { Rimalloc.deallocate(slice.cast(), old) };
        return false;
    };
    unsafe { Rimalloc.deallocate(grown.cast(), new) };
    true
}

fn zalloc_aligned_free_roundtrip() -> bool {
    let layout = Layout::from_size_align(128, 64).unwrap();
    let Ok(slice) = Rimalloc.allocate_zeroed(layout) else {
        return false;
    };
    let ok = (slice.as_ptr().cast::<u8>() as usize).is_multiple_of(64);
    unsafe { Rimalloc.deallocate(slice.cast(), layout) };
    ok
}

fn heap_lifecycle_roundtrip() -> bool {
    let Ok(heap) = Heap::new() else {
        return false;
    };
    let layout = Layout::from_size_align(80, 8).unwrap();
    let Ok(slice) = heap.allocate(layout) else {
        return false;
    };
    let owned = heap.owns(slice.as_ptr().cast::<u8>());
    let global_owned = Rimalloc.owns(slice.as_ptr().cast::<u8>());
    unsafe { heap.deallocate(slice.cast(), layout) };
    drop(heap);
    owned && global_owned
}

fn stats_capture_roundtrip() -> bool {
    let stats = Stats::capture();
    stats.peak_committed_bytes >= stats.committed_bytes
}

#[test]
fn allocator_critical_paths_do_not_use_rust_global_allocator() {
    let warmup_layout = Layout::from_size_align(16, 8).unwrap();
    let warmup = Rimalloc.allocate(warmup_layout).expect("warmup");
    unsafe { Rimalloc.deallocate(warmup.cast(), warmup_layout) };

    assert_no_global_allocations("Rimalloc::allocate/deallocate", alloc_free_roundtrip);
    assert_no_global_allocations("small allocate/deallocate", small_alloc_free_roundtrip);
    assert_no_global_allocations("aligned allocate/deallocate", aligned_alloc_free_roundtrip);
    assert_no_global_allocations("Rimalloc::grow_zeroed", grow_zeroed_roundtrip);
    assert_no_global_allocations("aligned allocate_zeroed", zalloc_aligned_free_roundtrip);
    assert_no_global_allocations("Heap lifecycle + owns", heap_lifecycle_roundtrip);
    assert_no_global_allocations("Stats::capture", stats_capture_roundtrip);
}
