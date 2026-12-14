//! The C library artifact of rimalloc.
//!
//! Exports the minimal `rimalloc_*` C API (`include/rimalloc.h`) and, when
//! built with `--features interpose` or `--features cxx-overrides`, standard
//! C/C++ drop-in allocator interposition. A final artifact that does not link
//! Rust's standard library defines the aborting panic handler; the core
//! `rimalloc` crate itself never defines one or exports C symbols by default.
//!
//! ```text
//! cargo build -p rimalloc-capi --release --features c-abi
//! cargo build -p rimalloc-capi --release --features interpose
//! ```

#![no_std]

use core::ffi::c_void;

use allocator::__capi::{self, RawHeap, RawStats};

/// Allocates `size` bytes with alignment `align` (`0` or `1` for default
/// alignment, or any power of two).
///
/// # Safety
/// Returned non-null pointers must be freed via [`rimalloc_free`] or
/// [`rimalloc_free_sized`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rimalloc_alloc(size: usize, align: usize) -> *mut c_void {
    unsafe { __capi::alloc(size, align) }
}

/// Allocates `size` zero-initialized bytes with alignment `align`.
///
/// # Safety
/// Returned non-null pointers must be freed via [`rimalloc_free`] or
/// [`rimalloc_free_sized`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rimalloc_zalloc(size: usize, align: usize) -> *mut c_void {
    unsafe { __capi::zalloc(size, align) }
}

/// Reallocates `ptr` to `new_size` bytes with alignment `align`.
///
/// # Safety
/// `ptr` must be null or a live allocation returned by rimalloc.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rimalloc_realloc(
    ptr: *mut c_void,
    new_size: usize,
    align: usize,
) -> *mut c_void {
    unsafe { __capi::realloc(ptr, new_size, align) }
}

/// Frees an allocation returned by rimalloc. Null is a no-op.
///
/// # Safety
/// `ptr` must be null or a live allocation returned by rimalloc.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rimalloc_free(ptr: *mut c_void) {
    unsafe { __capi::free(ptr) }
}

/// Frees an allocation returned by rimalloc with known `size` and `align`
/// (`0` or `1` for default alignment, or the power-of-two alignment used when
/// allocating `ptr`). Null `ptr` is a no-op.
///
/// # Safety
/// `ptr` must be null or a live allocation returned by rimalloc matching `size`
/// and `align` (`0`, `1`, or a power of two that `ptr` satisfies).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rimalloc_free_sized(ptr: *mut c_void, size: usize, align: usize) {
    unsafe { __capi::free_sized(ptr, size, align) }
}

/// Returns the usable byte size of an allocation returned by rimalloc, or `0`
/// for null.
///
/// # Safety
/// `ptr` must be null or a live allocation returned by rimalloc.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rimalloc_usable_size(ptr: *const c_void) -> usize {
    unsafe { __capi::usable_size(ptr) }
}

/// Returns `true` if `ptr` maps to a registered allocator page slice currently
/// managed by rimalloc (exact for allocation base pointers and interior offsets
/// `< 4 MiB - 64 KiB`; page-level check does not test individual block free
/// state).
///
/// # Safety
/// `ptr` may be null or arbitrary.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rimalloc_owns(ptr: *const c_void) -> bool {
    unsafe { __capi::owns(ptr) }
}

/// Triggers garbage collection / memory reclamation.
///
/// # Safety
/// Must not race with process teardown.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rimalloc_collect(force: bool) {
    unsafe { __capi::collect(force) }
}

/// Captures process-wide allocator statistics into `out`.
///
/// # Safety
/// `out` must be null (returns `false`) or point to writable `rimalloc_stats_t`
/// storage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rimalloc_stats(out: *mut RawStats) -> bool {
    unsafe { __capi::stats(out) }
}

/// Creates a new isolated heap.
///
/// While live, a `rimalloc_heap_t` may be passed to `rimalloc_heap_*` from any
/// thread (each thread attaches its own thread-local arena view). Destroying
/// the heap via [`rimalloc_heap_destroy`] requires exclusive ownership (no
/// concurrent operations on `heap`) and bulk-frees all surviving allocations.
///
/// # Safety
/// Must not race with process teardown; the returned heap must be released with
/// [`rimalloc_heap_destroy`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rimalloc_heap_new() -> *mut RawHeap {
    unsafe { __capi::heap_new() }
}

/// Destroys `heap` and bulk-frees all allocations belonging to it. Null is a
/// no-op.
///
/// # Safety
/// `heap` must be null or a live heap returned by [`rimalloc_heap_new`] with no
/// concurrent operations on `heap` and no surviving uses of its allocations.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rimalloc_heap_destroy(heap: *mut RawHeap) {
    unsafe { __capi::heap_destroy(heap) }
}

/// Allocates `size` bytes with alignment `align` from `heap` (returns null if
/// `heap` is null or `align` is invalid).
///
/// # Safety
/// `heap` must be null or a live heap returned by [`rimalloc_heap_new`] that is
/// not concurrently being destroyed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rimalloc_heap_alloc(
    heap: *mut RawHeap,
    size: usize,
    align: usize,
) -> *mut c_void {
    unsafe { __capi::heap_alloc(heap, size, align) }
}

/// Allocates `size` zero-initialized bytes with alignment `align` from `heap`
/// (returns null if `heap` is null or `align` is invalid).
///
/// # Safety
/// `heap` must be null or a live heap returned by [`rimalloc_heap_new`] that is
/// not concurrently being destroyed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rimalloc_heap_zalloc(
    heap: *mut RawHeap,
    size: usize,
    align: usize,
) -> *mut c_void {
    unsafe { __capi::heap_zalloc(heap, size, align) }
}

/// Reallocates `ptr` to `new_size` bytes with alignment `align` within `heap`
/// (returns null, leaving `ptr` live, if `heap` is null, `align` is invalid, or
/// allocation fails).
///
/// # Safety
/// `heap` must be null or a live heap returned by [`rimalloc_heap_new`] that is
/// not concurrently being destroyed, and `ptr` must be null or a live
/// allocation belonging to `heap`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rimalloc_heap_realloc(
    heap: *mut RawHeap,
    ptr: *mut c_void,
    new_size: usize,
    align: usize,
) -> *mut c_void {
    unsafe { __capi::heap_realloc(heap, ptr, new_size, align) }
}

/// A panic in the allocator is a failed internal assertion: report it and end
/// the process, without unwinding into C.
#[cfg(not(allocator_std))]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    allocator::__artifact::panic()
}

/// The unwinding personality the precompiled core library refers to. Nothing
/// unwinds through this library, and this symbol is kept both hidden and weak
/// so neither dynamic loading nor static `librimalloc.a` linking conflicts with
/// or shadows an unwinding Rust library's `libpanic_unwind` personality routine.
///
/// ELF assemblers refuse to weaken a symbol the compiler then defines as
/// global, so there the symbol is a weak alias, made in assembly, of a
/// function the compiler does not name `rust_eh_personality`.
#[cfg(not(allocator_std))]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "android", target_os = "freebsd")),
    unsafe(export_name = "rust_eh_personality")
)]
extern "C" fn eh_personality() {
    allocator::__artifact::panic()
}

#[cfg(all(
    not(allocator_std),
    any(target_os = "linux", target_os = "android", target_os = "freebsd")
))]
core::arch::global_asm!(
    ".weak rust_eh_personality",
    ".hidden rust_eh_personality",
    ".set rust_eh_personality, {eh_personality}",
    eh_personality = sym eh_personality,
);

#[cfg(all(not(allocator_std), target_vendor = "apple"))]
core::arch::global_asm!(
    ".private_extern _rust_eh_personality",
    ".weak_definition _rust_eh_personality"
);
