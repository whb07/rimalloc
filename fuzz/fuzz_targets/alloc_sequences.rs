use core::alloc::Layout;
use core::ptr::NonNull;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;

use rimalloc::{Config, Heap, Rimalloc, Stats};

const MAX_BLOCKS: usize = 64;
const MAX_TRACKED_SIZE: usize = 1 << 20;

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

    fn size(&mut self) -> usize {
        match self.next().unwrap_or(0) % 9 {
            0 => 1,
            1 => 8,
            2 => 64,
            3 => 256,
            4 => 4096,
            5 => 65_536,
            6 => MAX_TRACKED_SIZE,
            _ => {
                let lo = self.next().unwrap_or(0) as usize;
                let hi = self.next().unwrap_or(0) as usize;
                (((hi << 8) | lo) % MAX_TRACKED_SIZE).max(1)
            }
        }
    }

    fn alignment(&mut self) -> usize {
        1usize << (3 + (self.next().unwrap_or(0) as usize % 10))
    }

    fn index(&mut self, len: usize) -> Option<usize> {
        if len == 0 {
            None
        } else {
            Some(self.next().unwrap_or(0) as usize % len)
        }
    }
}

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

struct Harness {
    heap: Heap,
    blocks: Vec<Block>,
    pattern: u8,
}

impl Harness {
    fn new() -> Option<Self> {
        Some(Self {
            heap: Heap::new().ok()?,
            blocks: Vec::new(),
            pattern: 1,
        })
    }

    unsafe fn push(&mut self, block: Block) {
        unsafe { block.fill() };
        unsafe { block.assert_invariants(&self.heap) };
        self.blocks.push(block);
    }

    unsafe fn track(&mut self, ptr: NonNull<u8>, layout: Layout, heap_owned: bool) {
        if self.blocks.len() >= MAX_BLOCKS {
            if heap_owned {
                unsafe { self.heap.deallocate(ptr, layout) };
            } else {
                unsafe { Rimalloc.deallocate(ptr, layout) };
            }
            return;
        }
        unsafe {
            self.push(Block {
                ptr,
                layout,
                pattern: self.pattern,
                heap_owned,
            })
        };
    }

    unsafe fn assert_all(&self) {
        for &block in &self.blocks {
            unsafe { block.assert_invariants(&self.heap) };
        }
        let stats = Stats::capture();
        assert!(stats.peak_committed_bytes >= stats.committed_bytes);
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        for block in self.blocks.drain(..) {
            if block.heap_owned {
                unsafe { self.heap.deallocate(block.ptr, block.layout) };
            } else {
                unsafe { Rimalloc.deallocate(block.ptr, block.layout) };
            }
        }
    }
}

unsafe fn assert_zeroed(ptr: NonNull<u8>, len: usize) {
    let bytes = unsafe { core::slice::from_raw_parts(ptr.as_ptr(), len) };
    assert!(bytes.iter().all(|byte| *byte == 0));
}

unsafe fn run_input(input: &[u8]) {
    let _quiet_expected_errors = ShowErrorsGuard::disabled();
    let Some(mut harness) = Harness::new() else {
        return;
    };
    let mut program = Program::new(input);

    while let Some(op) = program.next() {
        harness.pattern = harness.pattern.wrapping_add(1).max(1);
        match op % 12 {
            0 => {
                let layout = Layout::from_size_align(program.size(), 8).unwrap();
                if let Ok(slice) = Rimalloc.allocate(layout) {
                    unsafe { harness.track(slice.cast(), layout, false) };
                }
            }
            1 => {
                let layout = Layout::from_size_align(program.size(), 8).unwrap();
                if let Ok(slice) = Rimalloc.allocate_zeroed(layout) {
                    unsafe { assert_zeroed(slice.cast(), layout.size()) };
                    unsafe { harness.track(slice.cast(), layout, false) };
                }
            }
            2 => {
                let layout = Layout::from_size_align(program.size(), program.alignment()).unwrap();
                if let Ok(slice) = Rimalloc.allocate(layout) {
                    unsafe { harness.track(slice.cast(), layout, false) };
                }
            }
            3 => {
                let layout = Layout::from_size_align(program.size(), 8).unwrap();
                if let Ok(slice) = harness.heap.allocate(layout) {
                    unsafe { harness.track(slice.cast(), layout, true) };
                }
            }
            4 => {
                let layout = Layout::from_size_align(program.size(), program.alignment()).unwrap();
                if let Ok(slice) = harness.heap.allocate_zeroed(layout) {
                    unsafe { assert_zeroed(slice.cast(), layout.size()) };
                    unsafe { harness.track(slice.cast(), layout, true) };
                }
            }
            5 => {
                if let Some(index) = program.index(harness.blocks.len()) {
                    let block = harness.blocks.swap_remove(index);
                    unsafe { block.assert_invariants(&harness.heap) };
                    if block.heap_owned {
                        unsafe { harness.heap.deallocate(block.ptr, block.layout) };
                    } else {
                        unsafe { Rimalloc.deallocate(block.ptr, block.layout) };
                    }
                }
            }
            6 | 7 => {
                if let Some(index) = program.index(harness.blocks.len()) {
                    let block = harness.blocks.swap_remove(index);
                    unsafe { block.assert_invariants(&harness.heap) };
                    let old_len = block.layout.size();
                    let new_len = program.size();
                    let new_layout =
                        Layout::from_size_align(new_len, block.layout.align()).unwrap();
                    let res = if new_len >= old_len {
                        if op % 12 == 6 {
                            if block.heap_owned {
                                unsafe { harness.heap.grow(block.ptr, block.layout, new_layout) }
                            } else {
                                unsafe { Rimalloc.grow(block.ptr, block.layout, new_layout) }
                            }
                        } else if block.heap_owned {
                            unsafe {
                                harness
                                    .heap
                                    .grow_zeroed(block.ptr, block.layout, new_layout)
                            }
                        } else {
                            unsafe { Rimalloc.grow_zeroed(block.ptr, block.layout, new_layout) }
                        }
                    } else if block.heap_owned {
                        unsafe { harness.heap.shrink(block.ptr, block.layout, new_layout) }
                    } else {
                        unsafe { Rimalloc.shrink(block.ptr, block.layout, new_layout) }
                    };
                    let Ok(slice) = res else {
                        harness.blocks.push(block);
                        continue;
                    };
                    let preserved = old_len.min(new_len);
                    let bytes = unsafe {
                        core::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), preserved)
                    };
                    assert!(bytes.iter().all(|byte| *byte == block.pattern));
                    unsafe { harness.track(slice.cast(), new_layout, block.heap_owned) };
                }
            }
            8 => {
                Rimalloc.collect(false);
                unsafe { harness.assert_all() };
            }
            9 => {
                if let Some(index) = program.index(harness.blocks.len()) {
                    let block = harness.blocks.swap_remove(index);
                    if block.heap_owned {
                        harness.blocks.push(block);
                    } else {
                        unsafe { block.assert_invariants(&harness.heap) };
                        let addr = block.ptr.as_ptr() as usize;
                        let layout = block.layout;
                        thread::spawn(move || unsafe {
                            Rimalloc.deallocate(NonNull::new_unchecked(addr as *mut u8), layout);
                        })
                        .join()
                        .expect("cross-thread free worker");
                    }
                }
            }
            10 => {
                let stats = Stats::capture();
                assert!(stats.peak_reserved_bytes >= stats.reserved_bytes);
            }
            _ => {
                harness.heap.collect(false);
                unsafe { harness.assert_all() };
            }
        }
    }
}

fn generated_input(seed: u64, max_len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let len = (state as usize % max_len.max(1)).max(1);
    let mut bytes = Vec::with_capacity(len);
    for _ in 0..len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        bytes.push(state as u8);
    }
    bytes
}

fn corpus_files(path: &Path) -> Vec<PathBuf> {
    if path.is_file() {
        return vec![path.to_path_buf()];
    }
    let mut files = Vec::new();
    for entry in fs::read_dir(path).expect("read corpus directory") {
        let entry = entry.expect("read corpus entry");
        if entry.path().is_file() {
            files.push(entry.path());
        }
    }
    files.sort();
    files
}

fn main() {
    let mut runs = 256usize;
    let mut max_len = 256usize;
    let mut paths = Vec::new();
    let mut args = env::args().skip(1);

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--runs" => {
                runs = args
                    .next()
                    .expect("--runs value")
                    .parse()
                    .expect("--runs must be a number");
            }
            "--max-len" => {
                max_len = args
                    .next()
                    .expect("--max-len value")
                    .parse()
                    .expect("--max-len must be a number");
            }
            path => paths.push(PathBuf::from(path)),
        }
    }

    for path in &paths {
        for file in corpus_files(path) {
            let input = fs::read(&file).expect("read corpus input");
            unsafe { run_input(&input) };
        }
    }

    for seed in 0..runs as u64 {
        let input = generated_input(seed, max_len);
        unsafe { run_input(&input) };
    }
}
