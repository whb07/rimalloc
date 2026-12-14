use core::alloc::Layout;
use core::ptr::NonNull;

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use rimalloc::{Heap, Rimalloc};

#[derive(Clone, Copy)]
struct Block {
    ptr: NonNull<u8>,
    layout: Layout,
    pattern: u8,
    from_heap: bool,
}

unsafe fn fill_block(block: Block) {
    let bytes = unsafe { core::slice::from_raw_parts_mut(block.ptr.as_ptr(), block.layout.size()) };
    bytes.fill(block.pattern);
}

unsafe fn assert_block(block: Block, heap: &Heap) {
    assert!(unsafe { Rimalloc.usable_size(block.ptr) } >= block.layout.size());
    assert_eq!(block.ptr.as_ptr() as usize % block.layout.align(), 0);
    if block.from_heap {
        assert!(heap.owns(block.ptr.as_ptr()));
    } else {
        assert!(Rimalloc.owns(block.ptr.as_ptr()));
    }
    let bytes = unsafe { core::slice::from_raw_parts(block.ptr.as_ptr(), block.layout.size()) };
    assert!(bytes.iter().all(|byte| *byte == block.pattern));
}

unsafe fn assert_zeroed(ptr: NonNull<u8>, len: usize) {
    let bytes = unsafe { core::slice::from_raw_parts(ptr.as_ptr(), len) };
    assert!(bytes.iter().all(|byte| *byte == 0));
}

unsafe fn allocate_block(rng: &mut StdRng, heap: &Heap, pattern: u8) -> Block {
    let len = rng.gen_range(1..=4096);
    match rng.gen_range(0..4) {
        0 => {
            let layout = Layout::from_size_align(len, 8).unwrap();
            let slice = Rimalloc.allocate(layout).expect("allocate");
            let block = Block {
                ptr: slice.cast(),
                layout,
                pattern,
                from_heap: false,
            };
            unsafe { fill_block(block) };
            block
        }
        1 => {
            let layout = Layout::from_size_align(len, 8).unwrap();
            let slice = Rimalloc.allocate_zeroed(layout).expect("allocate_zeroed");
            unsafe { assert_zeroed(slice.cast(), len) };
            let block = Block {
                ptr: slice.cast(),
                layout,
                pattern,
                from_heap: false,
            };
            unsafe { fill_block(block) };
            block
        }
        2 => {
            let alignment = 1usize << rng.gen_range(3..=10);
            let layout = Layout::from_size_align(len, alignment).unwrap();
            let slice = Rimalloc.allocate(layout).expect("aligned allocate");
            let block = Block {
                ptr: slice.cast(),
                layout,
                pattern,
                from_heap: false,
            };
            unsafe { fill_block(block) };
            block
        }
        _ => {
            let layout = Layout::from_size_align(len, 8).unwrap();
            let slice = heap.allocate(layout).expect("heap allocate");
            assert!(heap.owns(slice.as_ptr().cast::<u8>()));
            let block = Block {
                ptr: slice.cast(),
                layout,
                pattern,
                from_heap: true,
            };
            unsafe { fill_block(block) };
            block
        }
    }
}

unsafe fn reallocate_block(rng: &mut StdRng, heap: &Heap, mut block: Block) -> Block {
    let old_layout = block.layout;
    let old_pattern = block.pattern;
    let old_bytes = unsafe { core::slice::from_raw_parts(block.ptr.as_ptr(), old_layout.size()) };
    assert!(old_bytes.iter().all(|byte| *byte == old_pattern));

    let new_len = rng.gen_range(1..=8192);
    let new_layout = Layout::from_size_align(new_len, old_layout.align()).unwrap();
    let new_slice = if new_len >= old_layout.size() {
        if block.from_heap {
            unsafe { heap.grow(block.ptr, old_layout, new_layout) }.expect("heap grow")
        } else {
            unsafe { Rimalloc.grow(block.ptr, old_layout, new_layout) }.expect("grow")
        }
    } else if block.from_heap {
        unsafe { heap.shrink(block.ptr, old_layout, new_layout) }.expect("heap shrink")
    } else {
        unsafe { Rimalloc.shrink(block.ptr, old_layout, new_layout) }.expect("shrink")
    };

    let preserved = old_layout.size().min(new_len);
    let new_bytes =
        unsafe { core::slice::from_raw_parts(new_slice.as_ptr().cast::<u8>(), preserved) };
    assert!(new_bytes.iter().all(|byte| *byte == old_pattern));

    block.ptr = new_slice.cast();
    block.layout = new_layout;
    unsafe { fill_block(block) };
    block
}

unsafe fn run_seed(seed: u64) {
    let mut rng = StdRng::seed_from_u64(seed);
    let heap = Heap::new().expect("heap");

    let mut blocks: Vec<Block> = Vec::new();
    for step in 0..512 {
        match rng.gen_range(0..100) {
            0..=49 if blocks.len() < 64 => {
                blocks.push(unsafe { allocate_block(&mut rng, &heap, step as u8) });
            }
            50..=74 if !blocks.is_empty() => {
                let idx = rng.gen_range(0..blocks.len());
                let block = blocks.swap_remove(idx);
                unsafe { assert_block(block, &heap) };
                if block.from_heap {
                    unsafe { heap.deallocate(block.ptr, block.layout) };
                } else {
                    unsafe { Rimalloc.deallocate(block.ptr, block.layout) };
                }
            }
            75..=89 if !blocks.is_empty() => {
                let idx = rng.gen_range(0..blocks.len());
                let block = blocks.swap_remove(idx);
                blocks.push(unsafe { reallocate_block(&mut rng, &heap, block) });
            }
            _ => {
                for &block in &blocks {
                    unsafe { assert_block(block, &heap) };
                }
            }
        }
    }

    for block in blocks {
        unsafe { assert_block(block, &heap) };
        if block.from_heap {
            unsafe { heap.deallocate(block.ptr, block.layout) };
        } else {
            unsafe { Rimalloc.deallocate(block.ptr, block.layout) };
        }
    }
    heap.abandon();
}

#[test]
fn seeded_allocation_sequences_preserve_basic_properties() {
    for seed in 0..8 {
        unsafe { run_seed(seed) };
    }
}
