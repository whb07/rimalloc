//! A `#![no_std]` binary that brings its own panic handler and links rimalloc
//! as an ordinary dependency (PAL_SPEC.md gate G4).

#![no_std]
#![no_main]

extern crate alloc;

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::alloc::Layout;

use rimalloc::{Allocation, MiMalloc};

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}

/// Precompiled `core` refers to this symbol even in a binary that aborts on
/// panic.
#[unsafe(no_mangle)]
extern "C" fn rust_eh_personality() {}

fn exercise() -> bool {
    let Ok(layout) = Layout::from_size_align(64, 8) else {
        return false;
    };
    let Ok(allocation) = Allocation::zeroed(layout) else {
        return false;
    };
    if allocation.len() != 64 {
        return false;
    }
    drop(allocation);

    let boxed = Box::new(42_usize);
    let mut values = Vec::new();
    for value in 0..4096_usize {
        values.push(value);
    }
    *boxed == 42 && values.iter().sum::<usize>() == 4095 * 4096 / 2
}

#[unsafe(no_mangle)]
extern "C" fn main(_argc: i32, _argv: *const *const u8) -> i32 {
    if exercise() { 0 } else { 1 }
}
