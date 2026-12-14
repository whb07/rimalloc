use core::alloc::Layout;

use rimalloc::{Heap, Rimalloc};

fn main() {
    // An isolated heap: dropping it releases every allocation still in it at once.
    let heap = Heap::new().expect("create isolated heap");
    let layout = Layout::from_size_align(256, 16).unwrap();
    let block = heap.allocate_zeroed(layout).expect("heap alloc");
    assert!(heap.owns(block.as_ptr().cast::<u8>()));
    drop(heap);

    // What must outlive a heap is allocated from the global allocator instead.
    let surviving = Rimalloc.allocate(layout).expect("global alloc");
    assert!(Rimalloc.owns(surviving.as_ptr().cast::<u8>()));
    // SAFETY: `surviving` was allocated with `layout` and is freed once.
    unsafe { Rimalloc.deallocate(surviving.cast(), layout) };
}
