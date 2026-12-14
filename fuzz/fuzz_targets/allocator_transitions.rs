#![no_main]

use core::alloc::Layout;
use core::ptr::NonNull;
use libfuzzer_sys::fuzz_target;
use rimalloc::{Heap, Rimalloc};
use std::thread;

fuzz_target!(|data: &[u8]| {
    let mut slots: Vec<Option<(NonNull<u8>, Layout)>> = vec![None; 32];
    for command in data.chunks_exact(4) {
        let index = usize::from(command[1]) % slots.len();
        let size = 1 + ((usize::from(command[2]) << 8) | usize::from(command[3]));
        let layout = Layout::from_size_align(size, 8).unwrap();
        match command[0] % 7 {
            0 => {
                if let Some((ptr, old_layout)) = slots[index].take() {
                    unsafe { Rimalloc.deallocate(ptr, old_layout) };
                }
                if let Ok(slice) = Rimalloc.allocate(layout) {
                    slots[index] = Some((slice.cast(), layout));
                }
            }
            1 => {
                if let Some((ptr, old_layout)) = slots[index].take() {
                    unsafe { Rimalloc.deallocate(ptr, old_layout) };
                }
            }
            2 => {
                if let Some((ptr, old_layout)) = slots[index].take() {
                    let new_layout = Layout::from_size_align(size, old_layout.align()).unwrap();
                    let resized = if size >= old_layout.size() {
                        unsafe { Rimalloc.grow(ptr, old_layout, new_layout) }
                    } else {
                        unsafe { Rimalloc.shrink(ptr, old_layout, new_layout) }
                    };
                    match resized {
                        Ok(slice) => slots[index] = Some((slice.cast(), new_layout)),
                        Err(_) => slots[index] = Some((ptr, old_layout)),
                    }
                }
            }
            3 => {
                if let Some((ptr, old_layout)) = slots[index].take() {
                    unsafe { Rimalloc.deallocate(ptr, old_layout) };
                }
                let aligned = Layout::from_size_align(size, 8usize << (command[1] % 8)).unwrap();
                if let Ok(slice) = Rimalloc.allocate(aligned) {
                    slots[index] = Some((slice.cast(), aligned));
                }
            }
            4 => {
                if let Some((ptr, old_layout)) = slots[index].take() {
                    let addr = ptr.as_ptr() as usize;
                    thread::spawn(move || unsafe {
                        Rimalloc.deallocate(NonNull::new_unchecked(addr as *mut u8), old_layout);
                    })
                    .join()
                    .unwrap();
                }
            }
            5 => {
                if let Ok(heap) = Heap::new() {
                    core::hint::black_box(heap.allocate(layout).ok());
                }
            }
            6 => {
                let res = thread::spawn(move || {
                    Rimalloc
                        .allocate(layout)
                        .ok()
                        .map(|s| s.as_ptr().cast::<u8>() as usize)
                })
                .join()
                .unwrap();
                if let Some(addr) = res {
                    unsafe {
                        Rimalloc.deallocate(NonNull::new_unchecked(addr as *mut u8), layout);
                    }
                }
            }
            _ => unreachable!(),
        }
    }
    for slot in slots.into_iter().flatten() {
        unsafe { Rimalloc.deallocate(slot.0, slot.1) };
    }
});
