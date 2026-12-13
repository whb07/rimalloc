//! The C library of rimalloc.
//!
//! This crate adds no code to the allocator. It exists to be the final
//! artifact: a static or shared library whose interface is the allocator's
//! `mi_*` C API (and, with `interpose`, the C library's allocator names). A
//! final artifact that does not link Rust's standard library must say what a
//! panic does, and only a final artifact may: the allocator crate itself
//! never does, so that any Rust program can depend on it.
//!
//! ```text
//! cargo build -p rimalloc-capi --release --features interpose
//! ```

#![no_std]

// Link the allocator. Its unmangled symbols are this library's interface.
extern crate allocator;

/// A panic in the allocator is a failed internal assertion: report it and end
/// the process, without unwinding into C.
#[cfg(not(feature = "std"))]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    allocator::__artifact::panic()
}

/// The unwinding personality the precompiled core library refers to. Nothing
/// unwinds through this library.
#[cfg(not(feature = "std"))]
#[unsafe(no_mangle)]
extern "C" fn rust_eh_personality() {
    allocator::__artifact::abort()
}
