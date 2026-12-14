use core::alloc::Layout;
use core::ptr::NonNull;

use rimalloc::{Config, Heap, Rimalloc};

struct ShowErrorsGuard(bool);

impl ShowErrorsGuard {
    fn disabled() -> Self {
        let previous = Config::show_errors();
        Config::set_show_errors(false);
        Self(previous)
    }
}

impl Drop for ShowErrorsGuard {
    fn drop(&mut self) {
        Config::set_show_errors(self.0);
    }
}

#[derive(Clone, Copy)]
struct Block {
    ptr: NonNull<u8>,
    layout: Layout,
    pattern: u8,
    heap_owned: bool,
}

impl Block {
    unsafe fn assert_invariants(self, heap: &Heap) {
        assert!(unsafe { Rimalloc.usable_size(self.ptr) } >= self.layout.size());
        assert_eq!(self.ptr.as_ptr() as usize % self.layout.align(), 0);
        if self.heap_owned {
            assert!(heap.owns(self.ptr.as_ptr()));
        } else {
            assert!(Rimalloc.owns(self.ptr.as_ptr()));
        }
        let bytes = unsafe { core::slice::from_raw_parts(self.ptr.as_ptr(), self.layout.size()) };
        assert!(bytes.iter().all(|byte| *byte == self.pattern));
    }

    unsafe fn fill(self) {
        let bytes =
            unsafe { core::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.layout.size()) };
        bytes.fill(self.pattern);
    }
}

struct Program<'a> {
    bytes: &'a [u8],
    cursor: usize,
}

impl<'a> Program<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, cursor: 0 }
    }

    fn next(&mut self) -> Option<u8> {
        let byte = self.bytes.get(self.cursor).copied()?;
        self.cursor += 1;
        Some(byte)
    }

    fn size(&mut self, max: usize) -> usize {
        let lo = self.next().unwrap_or(0) as usize;
        let hi = self.next().unwrap_or(0) as usize;
        ((hi << 8) | lo) % max + 1
    }

    fn alignment(&mut self) -> usize {
        1usize << (3 + (self.next().unwrap_or(0) as usize % 8))
    }

    fn index(&mut self, len: usize) -> Option<usize> {
        if len == 0 {
            None
        } else {
            Some(self.next().unwrap_or(0) as usize % len)
        }
    }
}

unsafe fn assert_zeroed(ptr: NonNull<u8>, len: usize) {
    let bytes = unsafe { core::slice::from_raw_parts(ptr.as_ptr(), len) };
    assert!(bytes.iter().all(|byte| *byte == 0));
}

unsafe fn push_block(blocks: &mut Vec<Block>, heap: &Heap, block: Block) {
    unsafe { block.fill() };
    unsafe { block.assert_invariants(heap) };
    blocks.push(block);
}

unsafe fn run_program(input: &[u8]) {
    let heap = Heap::new().expect("heap");

    let mut program = Program::new(input);
    let mut blocks: Vec<Block> = Vec::new();
    let mut pattern = 1u8;

    while let Some(op) = program.next() {
        pattern = pattern.wrapping_add(1).max(1);
        match op % 11 {
            0 if blocks.len() < 48 => {
                let layout = Layout::from_size_align(program.size(4096), 8).unwrap();
                let slice = Rimalloc.allocate(layout).expect("allocate");
                unsafe {
                    push_block(
                        &mut blocks,
                        &heap,
                        Block {
                            ptr: slice.cast(),
                            layout,
                            pattern,
                            heap_owned: false,
                        },
                    )
                };
            }
            1 if blocks.len() < 48 => {
                let layout = Layout::from_size_align(program.size(4096), 8).unwrap();
                let slice = Rimalloc.allocate_zeroed(layout).expect("allocate_zeroed");
                unsafe { assert_zeroed(slice.cast(), layout.size()) };
                unsafe {
                    push_block(
                        &mut blocks,
                        &heap,
                        Block {
                            ptr: slice.cast(),
                            layout,
                            pattern,
                            heap_owned: false,
                        },
                    )
                };
            }
            2 if blocks.len() < 48 => {
                let alignment = program.alignment();
                let layout = Layout::from_size_align(program.size(4096), alignment).unwrap();
                let slice = Rimalloc.allocate(layout).expect("aligned allocate");
                unsafe {
                    push_block(
                        &mut blocks,
                        &heap,
                        Block {
                            ptr: slice.cast(),
                            layout,
                            pattern,
                            heap_owned: false,
                        },
                    )
                };
            }
            3 if blocks.len() < 48 => {
                let layout = Layout::from_size_align(program.size(4096), 8).unwrap();
                let slice = heap.allocate(layout).expect("heap allocate");
                unsafe {
                    push_block(
                        &mut blocks,
                        &heap,
                        Block {
                            ptr: slice.cast(),
                            layout,
                            pattern,
                            heap_owned: true,
                        },
                    )
                };
            }
            4 if blocks.len() < 48 => {
                let alignment = program.alignment();
                let layout = Layout::from_size_align(program.size(4096), alignment).unwrap();
                let slice = heap.allocate_zeroed(layout).expect("heap aligned zeroed");
                unsafe { assert_zeroed(slice.cast(), layout.size()) };
                unsafe {
                    push_block(
                        &mut blocks,
                        &heap,
                        Block {
                            ptr: slice.cast(),
                            layout,
                            pattern,
                            heap_owned: true,
                        },
                    )
                };
            }
            5 => {
                if let Some(idx) = program.index(blocks.len()) {
                    let block = blocks.swap_remove(idx);
                    unsafe { block.assert_invariants(&heap) };
                    if block.heap_owned {
                        unsafe { heap.deallocate(block.ptr, block.layout) };
                    } else {
                        unsafe { Rimalloc.deallocate(block.ptr, block.layout) };
                    }
                }
            }
            6 => {
                if let Some(idx) = program.index(blocks.len()) {
                    let block = blocks.swap_remove(idx);
                    unsafe { block.assert_invariants(&heap) };
                    let old_len = block.layout.size();
                    let new_len = program.size(8192);
                    let new_layout =
                        Layout::from_size_align(new_len, block.layout.align()).unwrap();
                    let new_slice = if new_len >= old_len {
                        if block.heap_owned {
                            unsafe { heap.grow(block.ptr, block.layout, new_layout) }.unwrap()
                        } else {
                            unsafe { Rimalloc.grow(block.ptr, block.layout, new_layout) }.unwrap()
                        }
                    } else if block.heap_owned {
                        unsafe { heap.shrink(block.ptr, block.layout, new_layout) }.unwrap()
                    } else {
                        unsafe { Rimalloc.shrink(block.ptr, block.layout, new_layout) }.unwrap()
                    };
                    let preserved = old_len.min(new_len);
                    let bytes = unsafe {
                        core::slice::from_raw_parts(new_slice.as_ptr().cast::<u8>(), preserved)
                    };
                    assert!(bytes.iter().all(|byte| *byte == block.pattern));
                    let updated = Block {
                        ptr: new_slice.cast(),
                        layout: new_layout,
                        pattern,
                        heap_owned: block.heap_owned,
                    };
                    unsafe { updated.fill() };
                    blocks.push(updated);
                }
            }
            7 => {
                if let Some(idx) = program.index(blocks.len()) {
                    let block = blocks.swap_remove(idx);
                    unsafe { block.assert_invariants(&heap) };
                    let old_len = block.layout.size();
                    let new_len = old_len + program.size(4096);
                    let new_layout =
                        Layout::from_size_align(new_len, block.layout.align()).unwrap();
                    let new_slice = if block.heap_owned {
                        unsafe { heap.grow_zeroed(block.ptr, block.layout, new_layout) }.unwrap()
                    } else {
                        unsafe { Rimalloc.grow_zeroed(block.ptr, block.layout, new_layout) }
                            .unwrap()
                    };
                    let base = new_slice.as_ptr().cast::<u8>();
                    let prefix = unsafe { core::slice::from_raw_parts(base, old_len) };
                    assert!(prefix.iter().all(|byte| *byte == block.pattern));
                    let tail = unsafe {
                        core::slice::from_raw_parts(base.add(old_len), new_len - old_len)
                    };
                    assert!(tail.iter().all(|byte| *byte == 0));
                    let updated = Block {
                        ptr: new_slice.cast(),
                        layout: new_layout,
                        pattern,
                        heap_owned: block.heap_owned,
                    };
                    unsafe { updated.fill() };
                    blocks.push(updated);
                }
            }
            8 => {
                Rimalloc.collect(false);
                heap.collect(false);
                for &block in &blocks {
                    unsafe { block.assert_invariants(&heap) };
                }
            }
            9 => {
                let small = Layout::from_size_align(64, 16).unwrap();
                if let Some(ptr) = unsafe { Rimalloc.try_alloc_atomic(small) } {
                    assert!(Rimalloc.owns(ptr.as_ptr()));
                    unsafe { Rimalloc.deallocate(ptr, small) };
                }
            }
            _ => {
                for &block in &blocks {
                    unsafe { block.assert_invariants(&heap) };
                }
            }
        }
    }

    {
        let _quiet_expected_errors = ShowErrorsGuard::disabled();
        let huge = Layout::from_size_align(isize::MAX as usize, 1).unwrap();
        assert!(Rimalloc.allocate(huge).is_err());
    }

    for block in blocks {
        unsafe { block.assert_invariants(&heap) };
        if block.heap_owned {
            unsafe { heap.deallocate(block.ptr, block.layout) };
        } else {
            unsafe { Rimalloc.deallocate(block.ptr, block.layout) };
        }
    }
    heap.abandon();
}

#[test]
fn byte_stream_allocation_programs_preserve_invariants() {
    const CORPUS: &[&[u8]] = &[
        b"",
        b"\0\x10\0\x01\x20\0\x02\x08\0\x08\x03\x40\0\x04\x05\x80\0\x06",
        b"\x01\xff\x0f\x08\x10\0\x09\x07\x30\0\x06\x00\x08\x40\0",
        b"\x03\x80\0\x03\x04\x05\x20\0\x05\x05\x09\x09\x09\x06\x00",
        b"\x04\x10\0\x07\x40\0\x08\x80\0\x0a\x22\x11\x06\x00",
    ];

    for input in CORPUS {
        unsafe { run_program(input) };
    }

    let generated: Vec<u8> = (0u8..=255)
        .map(|i| i.wrapping_mul(37).wrapping_add(11))
        .collect();
    unsafe { run_program(&generated) };
}
