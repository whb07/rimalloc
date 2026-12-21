//! Fast, `no_std` Rust allocator with a kernel-ready backend
//! and an optional sealed C/interposition library (`rimalloc-capi`).
//!
//! # Rust API
//!
//! The crate root deliberately exposes only five core types:
//!
//! - [`Rimalloc`]: zero-sized global allocator (`#[global_allocator]`) and
//!   inherent allocation, reallocation, ownership, collection, and lock-free
//!   `try_alloc_atomic` methods.
//! - [`Heap`]: thread-owned isolated heap whose [`Drop`] bulk-frees all
//!   belonging allocations.
//! - [`Stats`]: immutable point-in-time snapshot of process-wide allocator
//!   metrics.
//! - [`Config`]: process-wide runtime tuning controls.
//! - [`AllocError`]: allocation/reservation failure error type.
//!
//! On freestanding targets (`target_os = "none"` or `--cfg rimalloc_pal="hooks"`),
//! the crate additionally exposes `hooks` and `set_platform!` so kernels
//! and bare-metal runtimes can supply memory, per-CPU/thread contexts,
//! IRQ-safe lock hooks, and optional page decommit.
//!
//! # Zero-Export Rust Core & Separate C Artifacts
//!
//! A default `rimalloc` `rlib` exports **zero** unmangled C, libc, or C++
//! symbols. Shared/static C libraries (`include/rimalloc.h`) and drop-in
//! `LD_PRELOAD` / `DYLD_INSERT_LIBRARIES` interposition libraries are built
//! explicitly via the `rimalloc-capi` workspace crate:
//!
//! ```text
//! cargo build -p rimalloc-capi --release --features c-abi
//! cargo build -p rimalloc-capi --release --features interpose
//! ```
//!
//! # Examples
//!
//! Use [`Rimalloc`] as the global allocator:
//!
//! ```rust,no_run
//! use rimalloc::Rimalloc;
//!
//! #[global_allocator]
//! static GLOBAL: Rimalloc = Rimalloc;
//!
//! fn main() {
//!     let values = Box::new([1usize, 2, 3, 4]);
//!     assert_eq!(values.iter().sum::<usize>(), 10);
//! }
//! ```
//!
//! Allocate directly with an explicit [`Layout`](core::alloc::Layout) or an
//! isolated [`Heap`]:
//!
//! ```rust
//! use core::alloc::Layout;
//! use rimalloc::{Heap, Rimalloc};
//!
//! let layout = Layout::from_size_align(128, 16).unwrap();
//! let block = Rimalloc.allocate_zeroed(layout).unwrap();
//! assert!(block.len() >= 128);
//! unsafe { Rimalloc.deallocate(block.cast(), layout) };
//!
//! let heap = Heap::new().unwrap();
//! let scoped = heap.allocate(layout).unwrap();
//! assert!(heap.owns(scoped.as_ptr().cast()));
//! drop(heap); // bulk-frees `scoped`
//! ```
//!
//! Implementation modules stay crate-private and are never part of the public
//! API:
//!
//! ```rust,compile_fail
//! use rimalloc::{allocator, internal, pal, raw, safe};
//! ```

#![cfg_attr(rimalloc_sanitizer_runtime, feature(sanitize))]
#![cfg_attr(not(test), no_std)]
#![cfg_attr(
    not(test),
    deny(
        clippy::expect_used,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::unwrap_used
    )
)]
#![deny(rustdoc::broken_intra_doc_links)]
#![warn(missing_docs, missing_debug_implementations, rustdoc::bare_urls)]

// `build.rs` defines `rimalloc_os_process` from the flags Cargo reports. Flags that
// reach only the compiler (`RUSTDOCFLAGS` without `RUSTFLAGS`) would leave the
// two out of step and silently select a mixed configuration.
#[cfg(any(
    all(rimalloc_os_process, any(rimalloc_pal = "hooks", miri)),
    not(any(rimalloc_os_process, rimalloc_pal = "hooks", miri))
))]
compile_error!(
    "cfg `rimalloc_os_process` disagrees with `rimalloc_pal`/`miri`: pass `--cfg rimalloc_pal=\"hooks\"` in RUSTFLAGS as well as RUSTDOCFLAGS"
);

#[cfg(any(feature = "std", miri))]
extern crate std;

// Target support: a target is claimed by exactly one platform backend or
// rejected here with one error; `supported_target!` keeps the rest of the crate
// out of the build so that error is the only one. The claimed set repeats the
// backend selection in `src/pal/mod.rs`.
macro_rules! supported_target {
    (@emit $claimed:meta; $($item:item)*) => {
        #[cfg(not(target_pointer_width = "64"))]
        compile_error!(
            "rimalloc does not support this target: only 64-bit targets are supported"
        );
        #[cfg(all(target_pointer_width = "64", not($claimed)))]
        compile_error!(
            "rimalloc does not support this target: no platform backend claims it"
        );
        $(
            #[cfg(all(target_pointer_width = "64", $claimed))]
            $item
        )*
    };
    ($($item:item)*) => {
        supported_target! {
            @emit all(
                target_endian = "little",
                target_has_atomic = "64",
                any(
                    rimalloc_pal = "hooks",
                    target_os = "none",
                    all(
                        target_os = "linux",
                        any(target_env = "gnu", target_env = "musl"),
                        any(target_arch = "x86_64", target_arch = "aarch64")
                    ),
                    all(target_os = "linux", target_env = "gnu", target_arch = "riscv64"),
                    all(target_os = "android", target_arch = "aarch64"),
                    all(target_os = "freebsd", target_arch = "x86_64"),
                    all(
                        target_os = "macos",
                        any(target_arch = "x86_64", target_arch = "aarch64")
                    ),
                    all(
                        windows,
                        target_env = "msvc",
                        not(target_vendor = "uwp"),
                        any(target_arch = "x86_64", target_arch = "aarch64")
                    )
                )
            );
            $($item)*
        }
    };
}

// rustfmt does not look inside the `supported_target!` invocation below, so
// `cargo fmt` would never reach the module tree. These declarations show it to
// rustfmt, which follows `mod` items without evaluating `cfg`; `cfg(any())` is
// never true, so they compile to nothing and the real ones stay in the macro.
#[cfg(any())]
mod host_tests;
#[cfg(any())]
mod pal;
#[cfg(any())]
mod raw;
#[cfg(any())]
mod safe;

supported_target! {

/// What the crate that builds the C artifact needs from the allocator to
/// define that artifact's panic behavior. Not part of the API.
#[doc(hidden)]
pub mod __artifact {
    /// Reports a Rust panic as a failed internal assertion and ends the
    /// process.
    pub fn panic() -> ! {
        rimalloc_core::__raw::options::assert_fail::<crate::pal::ActivePal>(
            "panic",
            "rust",
            0,
            None,
        )
    }
}

/// Internal bridge consumed solely by `rimalloc-capi` to implement the minimal
/// `rimalloc_*` C ABI. Not part of the Rust public API.
#[doc(hidden)]
#[allow(missing_docs)]
pub mod __capi {
    use core::ffi::c_void;
    use core::ptr;

    use crate::pal::ActivePal as P;

    #[repr(C)]
    #[derive(Debug)]
    pub struct RawHeap {
        _private: [u8; 0],
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct RawStats {
        pub reserved_bytes: u64,
        pub peak_reserved_bytes: u64,
        pub committed_bytes: u64,
        pub peak_committed_bytes: u64,
        pub pages_active: u64,
        pub pages_abandoned: u64,
        pub arena_count: u64,
    }

    #[inline]
    fn valid_align(align: usize) -> Option<usize> {
        if align <= 1 {
            Some(1)
        } else if align.is_power_of_two() {
            Some(align)
        } else {
            None
        }
    }

    type Heap<'a> = Option<rimalloc_core::__raw::heap::HeapRef<'a>>;

    #[inline]
    unsafe fn alloc_in(heap: Heap, size: usize, align: usize, zero: bool) -> *mut c_void {
        let Some(align) = valid_align(align) else {
            return ptr::null_mut();
        };
        unsafe { rimalloc_core::__raw::alloc::alloc_routed::<P, *mut c_void>(heap, size, align, zero) }
    }

    #[inline]
    unsafe fn realloc_in(heap: Heap, p: *mut c_void, new_size: usize, align: usize) -> *mut c_void {
        let Some(align) = valid_align(align) else {
            return ptr::null_mut();
        };
        let ptr_aligned = (p.addr() & (align - 1)) == 0;
        unsafe {
            rimalloc_core::__raw::alloc::realloc_in::<P>(
                heap,
                p.cast(),
                new_size,
                align,
                rimalloc_core::__raw::layout::Zeroed::No,
                rimalloc_core::__raw::layout::ShrinkPolicy::MayShrink,
                ptr_aligned,
            )
        }
        .map_or(
            ptr::null_mut(),
            rimalloc_core::__raw::layout::ReallocOutcome::as_c_void,
        )
    }

    /// # Safety
    /// Returned pointer must be released through `free` or `free_sized`.
    pub unsafe fn alloc(size: usize, align: usize) -> *mut c_void {
        unsafe { alloc_in(None, size, align, false) }
    }

    /// # Safety
    /// Returned pointer must be released through `free` or `free_sized`.
    pub unsafe fn zalloc(size: usize, align: usize) -> *mut c_void {
        unsafe { alloc_in(None, size, align, true) }
    }

    /// # Safety
    /// `p` must be null or a live allocation returned by this allocator.
    pub unsafe fn realloc(p: *mut c_void, new_size: usize, align: usize) -> *mut c_void {
        unsafe { realloc_in(None, p, new_size, align) }
    }

    /// # Safety
    /// `p` must be null or a live allocation returned by this allocator.
    pub unsafe fn free(p: *mut c_void) {
        unsafe { rimalloc_core::__raw::free::free::<P>(p) }
    }

    /// # Safety
    /// `p` must be null or a live allocation returned by this allocator with
    /// matching `size` and `align`.
    pub unsafe fn free_sized(p: *mut c_void, size: usize, align: usize) {
        unsafe { rimalloc_core::__raw::free::free_size_aligned::<P>(p, size, align.max(1)) }
    }

    /// # Safety
    /// `p` must be null or a live allocation returned by this allocator.
    pub unsafe fn usable_size(p: *const c_void) -> usize {
        unsafe { rimalloc_core::__raw::free::usable_size::<P>(p) }
    }

    /// # Safety
    /// `p` may be null or arbitrary.
    pub unsafe fn owns(p: *const c_void) -> bool {
        unsafe { rimalloc_core::__raw::heap::check_owned::<P>(p) }
    }

    /// # Safety
    /// Must not race with allocator teardown.
    pub unsafe fn collect(force: bool) {
        unsafe { rimalloc_core::__raw::thread_heap::collect::<P>(force) }
    }

    impl From<crate::Stats> for RawStats {
        #[inline]
        fn from(s: crate::Stats) -> Self {
            Self {
                reserved_bytes: s.reserved_bytes,
                peak_reserved_bytes: s.peak_reserved_bytes,
                committed_bytes: s.committed_bytes,
                peak_committed_bytes: s.peak_committed_bytes,
                pages_active: s.pages_active,
                pages_abandoned: s.pages_abandoned,
                arena_count: s.arena_count,
            }
        }
    }

    /// # Safety
    /// `out` may be null (returns false) or point to writable `RawStats`.
    pub unsafe fn stats(out: *mut RawStats) -> bool {
        if out.is_null() {
            return false;
        }
        unsafe { out.write(RawStats::from(crate::Stats::capture())) };
        true
    }

    /// # Safety
    /// Must not race with allocator teardown.
    pub unsafe fn heap_new() -> *mut RawHeap {
        unsafe { rimalloc_core::__raw::heap::create::<P>().cast::<RawHeap>() }
    }

    /// # Safety
    /// `heap` must be null or a live heap returned by `heap_new`, with no
    /// concurrent operations on `heap`.
    pub unsafe fn heap_destroy(heap: *mut RawHeap) {
        unsafe {
            rimalloc_core::__raw::heap::destroy::<P>(
                heap.cast::<rimalloc_core::__raw::heap::HeapMeta>(),
            )
        }
    }

    /// # Safety
    /// `heap` must be null or a live heap returned by `heap_new`, live for `'a`.
    #[inline(always)]
    unsafe fn heap_ref<'a>(
        heap: *mut RawHeap,
    ) -> Option<rimalloc_core::__raw::heap::HeapRef<'a>> {
        rimalloc_core::__raw::heap::HeapPtr::new(heap.cast())
            .map(|heap| unsafe { rimalloc_core::__raw::heap::HeapRef::new_unchecked(heap) })
    }

    /// # Safety
    /// `heap` must be null or a live heap returned by `heap_new`.
    pub unsafe fn heap_alloc(heap: *mut RawHeap, size: usize, align: usize) -> *mut c_void {
        match unsafe { heap_ref(heap) } {
            Some(heap) => unsafe { alloc_in(Some(heap), size, align, false) },
            None => ptr::null_mut(),
        }
    }

    /// # Safety
    /// `heap` must be null or a live heap returned by `heap_new`.
    pub unsafe fn heap_zalloc(heap: *mut RawHeap, size: usize, align: usize) -> *mut c_void {
        match unsafe { heap_ref(heap) } {
            Some(heap) => unsafe { alloc_in(Some(heap), size, align, true) },
            None => ptr::null_mut(),
        }
    }

    /// # Safety
    /// `heap` must be null or a live heap returned by `heap_new`, and `p` must
    /// be null or a live allocation from that heap.
    pub unsafe fn heap_realloc(
        heap: *mut RawHeap,
        p: *mut c_void,
        new_size: usize,
        align: usize,
    ) -> *mut c_void {
        match unsafe { heap_ref(heap) } {
            Some(heap) => unsafe { realloc_in(Some(heap), p, new_size, align) },
            None => ptr::null_mut(),
        }
    }
}

/// The embedder interface of the no-OS backend, selected on `target_os =
/// "none"` targets or with `--cfg rimalloc_pal="hooks"`.
#[cfg(any(rimalloc_pal = "hooks", target_os = "none"))]
pub use pal::hooks;

#[cfg(test)]
mod host_tests;
mod pal;
mod raw;
mod safe;

/// Hidden helpers for Criterion benches only. Not part of the public API.
#[cfg(feature = "bench")]
#[doc(hidden)]
#[allow(missing_docs, missing_debug_implementations)]
pub mod __bench {
    use core::ffi::c_void;

    use crate::pal::ActivePal as P;

    #[inline(always)]
    pub fn malloc(size: usize) -> *mut c_void {
        rimalloc_core::__raw::alloc::malloc::<P>(size)
    }

    #[inline(always)]
    pub fn zalloc(size: usize) -> *mut c_void {
        rimalloc_core::__raw::alloc::zalloc::<P>(size)
    }

    #[inline(always)]
    pub unsafe fn realloc(p: *mut c_void, newsize: usize) -> *mut c_void {
        unsafe { rimalloc_core::__raw::alloc::realloc::<P>(p, newsize) }
    }

    #[inline(always)]
    pub unsafe fn alloc_aligned(size: usize, alignment: usize) -> *mut c_void {
        unsafe { rimalloc_core::__raw::alloc::aligned::alloc_aligned::<P>(size, alignment) }
    }

    #[inline(always)]
    pub unsafe fn zalloc_aligned(size: usize, alignment: usize) -> *mut c_void {
        unsafe { rimalloc_core::__raw::alloc::aligned::zalloc_aligned::<P>(size, alignment) }
    }

    #[inline(always)]
    pub unsafe fn realloc_aligned(
        p: *mut c_void,
        newsize: usize,
        alignment: usize,
    ) -> *mut c_void {
        unsafe {
            rimalloc_core::__raw::alloc::aligned::realloc_aligned::<P>(p, newsize, alignment)
        }
    }

    #[inline(always)]
    pub unsafe fn free(p: *mut c_void) {
        unsafe { rimalloc_core::__raw::free::free::<P>(p) }
    }

    #[cfg(feature = "bench-diagnostics")]
    pub use crate::raw::bench_diagnostics::{
        rimalloc_bench_page_batch_fixture_destroy, rimalloc_bench_page_batch_fixture_new,
        rimalloc_bench_page_batch_fixture_prepare, rimalloc_bench_page_batch_fixture_run,
    };

    #[inline(always)]
    pub const fn satisfies_alignment(size: usize, alignment: usize) -> bool {
        rimalloc_core::__raw::alloc::aligned::malloc_satisfies_alignment(size, alignment)
    }
}

/// Recording of the Lean model's steps for `formal/`'s trace replay. Exists only
/// in builds with `--cfg rimalloc_model_trace`; not part of the API.
#[cfg(rimalloc_model_trace)]
#[doc(hidden)]
pub mod __model_trace {
    pub use rimalloc_core::__raw::model_trace::{TraceError, write};
}

pub use safe::{AllocError, Config, Heap, Rimalloc, Stats};

}
