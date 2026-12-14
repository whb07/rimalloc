use core::alloc::Layout;

use rimalloc::{Heap, Rimalloc};

fn main() {
    // 1. Isolated heap with O(1) bulk-destroy on Drop.
    {
        let heap = Heap::new().expect("create isolated heap");
        let layout = Layout::from_size_align(256, 16).unwrap();
        let block = heap.allocate_zeroed(layout).expect("heap alloc");
        assert!(heap.owns(block.as_ptr().cast::<u8>()));
        // Dropping `heap` releases all surviving allocations from it at once.
    }

    // 2. Abandoning a heap transfers surviving allocations to the main heap.
    let heap = Heap::new().expect("create second heap");
    let layout = Layout::from_size_align(128, 8).unwrap();
    let surviving = heap.allocate(layout).expect("heap alloc");
    heap.abandon();
    assert!(Rimalloc.owns(surviving.as_ptr().cast::<u8>()));
    // SAFETY: `surviving` was allocated with `layout` and survived `abandon`.
    unsafe { Rimalloc.deallocate(surviving.cast(), layout) };
}
