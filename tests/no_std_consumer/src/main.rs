//! A `#![no_std]` binary that brings its own panic handler and links rimalloc
//! as an ordinary dependency (PAL_SPEC.md gate G4).

#![no_std]
#![no_main]

extern crate alloc;

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::alloc::Layout;

use rimalloc::Rimalloc;

#[global_allocator]
static GLOBAL: Rimalloc = Rimalloc;

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}

/// Precompiled `core` refers to this symbol even in a binary that aborts on
/// panic.
#[cfg(not(target_os = "none"))]
#[unsafe(no_mangle)]
extern "C" fn rust_eh_personality() {}

fn exercise() -> bool {
    let Ok(layout) = Layout::from_size_align(64, 8) else {
        return false;
    };
    let Ok(slice) = Rimalloc.allocate_zeroed(layout) else {
        return false;
    };
    // SAFETY: `slice` is a live zeroed allocation of `layout`.
    let zeroed_ok = unsafe {
        let bytes = core::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), slice.len());
        let ok = bytes.len() == 64 && bytes.iter().all(|&byte| byte == 0);
        Rimalloc.deallocate(slice.cast(), layout);
        ok
    };
    if !zeroed_ok {
        return false;
    }

    let boxed = Box::new(42_usize);
    let mut values = Vec::new();
    for value in 0..4096_usize {
        values.push(value);
    }
    *boxed == 42 && values.iter().sum::<usize>() == 4095 * 4096 / 2
}

#[cfg(not(target_os = "none"))]
#[unsafe(no_mangle)]
extern "C" fn main(_argc: i32, _argv: *const *const u8) -> i32 {
    if exercise() { 0 } else { 1 }
}

/// With no operating system the binary is the embedder: it registers a
/// platform, donates a region, and only then allocates.
#[cfg(target_os = "none")]
mod board {
    use core::ptr::NonNull;

    use rimalloc::hooks::{self, Platform, SingleThreaded, ThreadContext};

    struct Board;

    // SAFETY: this image has one thread of execution and no interrupt handler
    // that allocates. It has no page allocator; the one region it donates is
    // its own static storage.
    unsafe impl Platform for Board {
        fn thread_context() -> NonNull<ThreadContext> {
            // SAFETY: see above.
            unsafe { SingleThreaded::thread_context() }
        }
    }

    rimalloc::set_platform!(Board);

    /// One 32 MiB arena and the page map that covers it.
    const HEAP_SIZE: usize = 40 << 20;

    static mut HEAP: [u8; HEAP_SIZE] = [0; HEAP_SIZE];

    #[unsafe(no_mangle)]
    extern "C" fn _start() -> ! {
        // SAFETY: `HEAP` is zeroed static storage that nothing else uses.
        let donated = unsafe {
            hooks::add_region(NonNull::new_unchecked((&raw mut HEAP).cast()), HEAP_SIZE, true)
        };
        let passed = donated && super::exercise();
        loop {
            // A debugger or emulator reads the result from this spot.
            core::hint::black_box(passed);
            core::hint::spin_loop();
        }
    }
}
