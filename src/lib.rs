//! Fast, `no_std`, zero-dependency Rust allocator with a kernel-ready backend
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
//! On freestanding targets (`target_os = "none"` or `--cfg mi_pal="hooks"`),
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
//! use rimalloc::{allocator, internal, pal, raw, types};
//! ```

#![cfg_attr(mi_sanitizer_runtime, feature(sanitize))]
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

#[cfg(any(feature = "std", miri))]
extern crate std;

// Target support, see `docs/platforms.md`. A target is claimed by exactly one
// platform backend or rejected here with one error; `supported_target!` keeps
// the rest of the crate out of the build so that error is the only one. The
// claimed set repeats the backend selection in `src/pal/mod.rs`.
macro_rules! supported_target {
    (@emit $claimed:meta; $($item:item)*) => {
        #[cfg(not(target_pointer_width = "64"))]
        compile_error!(
            "rimalloc does not support this target: only 64-bit targets are supported (see docs/platforms.md)"
        );
        #[cfg(all(target_pointer_width = "64", not($claimed)))]
        compile_error!(
            "rimalloc does not support this target: no platform backend claims it (see docs/platforms.md)"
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
                    mi_pal = "hooks",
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

supported_target! {

/// What the crate that builds the C artifact needs from the allocator to
/// define that artifact's panic behavior. Not part of the API.
#[doc(hidden)]
pub mod __artifact {
    /// Reports a Rust panic as a failed internal assertion and ends the
    /// process.
    pub fn panic() -> ! {
        crate::internal::_mi_rust_assert_fail(c"panic".as_ptr(), c"rust".as_ptr(), 0)
    }
}

/// Internal bridge consumed solely by `rimalloc-capi` to implement the minimal
/// `rimalloc_*` C ABI. Not part of the Rust public API.
#[doc(hidden)]
#[allow(missing_docs)]
pub mod __capi {
    use core::ffi::c_void;
    use core::ptr;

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

    /// # Safety
    /// Returned pointer must be released through `free` or `free_sized`.
    #[inline]
    pub unsafe fn alloc(size: usize, align: usize) -> *mut c_void {
        let Some(align) = valid_align(align) else {
            return ptr::null_mut();
        };
        unsafe {
            if align == 1 || crate::allocator::aligned::mi_malloc_satisfies_alignment(size, align) {
                crate::allocator::alloc::mi_malloc(size)
            } else {
                crate::allocator::aligned::mi_malloc_aligned(size, align)
            }
        }
    }

    /// # Safety
    /// Returned pointer must be released through `free` or `free_sized`.
    #[inline]
    pub unsafe fn zalloc(size: usize, align: usize) -> *mut c_void {
        let Some(align) = valid_align(align) else {
            return ptr::null_mut();
        };
        unsafe {
            if align == 1 || crate::allocator::aligned::mi_malloc_satisfies_alignment(size, align) {
                crate::allocator::alloc::mi_zalloc(size)
            } else {
                crate::allocator::aligned::mi_zalloc_aligned(size, align)
            }
        }
    }

    /// # Safety
    /// `p` must be null or a live allocation returned by this allocator.
    #[inline]
    pub unsafe fn realloc(p: *mut c_void, new_size: usize, align: usize) -> *mut c_void {
        let Some(align) = valid_align(align) else {
            return ptr::null_mut();
        };
        unsafe {
            if align == 1
                || (crate::allocator::aligned::mi_malloc_satisfies_alignment(new_size, align)
                    && (p.is_null() || (p as usize).is_multiple_of(align)))
            {
                crate::allocator::alloc::mi_realloc(p, new_size)
            } else {
                crate::allocator::aligned::mi_realloc_aligned(p, new_size, align)
            }
        }
    }

    /// # Safety
    /// `p` must be null or a live allocation returned by this allocator.
    #[inline]
    pub unsafe fn free(p: *mut c_void) {
        unsafe { crate::allocator::free::mi_free(p) }
    }

    /// # Safety
    /// `p` must be null or a live allocation returned by this allocator with
    /// matching `size` and `align`.
    #[inline]
    pub unsafe fn free_sized(p: *mut c_void, size: usize, align: usize) {
        unsafe { crate::allocator::free::mi_free_size_aligned(p, size, align.max(1)) }
    }

    /// # Safety
    /// `p` must be null or a live allocation returned by this allocator.
    #[inline]
    pub unsafe fn usable_size(p: *const c_void) -> usize {
        unsafe { crate::allocator::free::mi_usable_size(p) }
    }

    /// # Safety
    /// `p` may be null or arbitrary.
    #[inline]
    pub unsafe fn owns(p: *const c_void) -> bool {
        unsafe { crate::allocator::heap::mi_check_owned(p) }
    }

    /// # Safety
    /// Must not race with allocator teardown.
    #[inline]
    pub unsafe fn collect(force: bool) {
        unsafe { crate::allocator::thread_heap::mi_collect(force) }
    }

    /// # Safety
    /// `out` may be null (returns false) or point to writable `RawStats`.
    #[inline]
    pub unsafe fn stats(out: *mut RawStats) -> bool {
        if out.is_null() {
            return false;
        }
        let s = crate::Stats::capture();
        unsafe {
            out.write(RawStats {
                reserved_bytes: s.reserved_bytes,
                peak_reserved_bytes: s.peak_reserved_bytes,
                committed_bytes: s.committed_bytes,
                peak_committed_bytes: s.peak_committed_bytes,
                pages_active: s.pages_active,
                pages_abandoned: s.pages_abandoned,
                arena_count: s.arena_count,
            });
        }
        true
    }

    /// # Safety
    /// Must not race with allocator teardown.
    #[inline]
    pub unsafe fn heap_new() -> *mut RawHeap {
        unsafe { crate::allocator::heap::mi_heap_new().cast::<RawHeap>() }
    }

    /// # Safety
    /// `heap` must be null or a live heap returned by `heap_new`, with no
    /// concurrent operations on `heap`.
    #[inline]
    pub unsafe fn heap_destroy(heap: *mut RawHeap) {
        unsafe { crate::allocator::heap::mi_heap_destroy(heap.cast::<crate::types::mi_heap_t>()) }
    }

    /// # Safety
    /// `heap` must be null or a live heap returned by `heap_new`.
    #[inline]
    pub unsafe fn heap_alloc(heap: *mut RawHeap, size: usize, align: usize) -> *mut c_void {
        let Some(align) = valid_align(align) else {
            return ptr::null_mut();
        };
        let heap = heap.cast::<crate::types::mi_heap_t>();
        unsafe {
            if align == 1 || crate::allocator::aligned::mi_malloc_satisfies_alignment(size, align) {
                crate::allocator::alloc::mi_heap_malloc(heap, size)
            } else {
                crate::allocator::aligned::mi_heap_malloc_aligned(heap, size, align)
            }
        }
    }

    /// # Safety
    /// `heap` must be null or a live heap returned by `heap_new`.
    #[inline]
    pub unsafe fn heap_zalloc(heap: *mut RawHeap, size: usize, align: usize) -> *mut c_void {
        let Some(align) = valid_align(align) else {
            return ptr::null_mut();
        };
        let heap = heap.cast::<crate::types::mi_heap_t>();
        unsafe {
            if align == 1 || crate::allocator::aligned::mi_malloc_satisfies_alignment(size, align) {
                crate::allocator::alloc::mi_heap_zalloc(heap, size)
            } else {
                crate::allocator::aligned::mi_heap_zalloc_aligned(heap, size, align)
            }
        }
    }

    /// # Safety
    /// `heap` must be null or a live heap returned by `heap_new`, and `p` must
    /// be null or a live allocation from that heap.
    #[inline]
    pub unsafe fn heap_realloc(
        heap: *mut RawHeap,
        p: *mut c_void,
        new_size: usize,
        align: usize,
    ) -> *mut c_void {
        let Some(align) = valid_align(align) else {
            return ptr::null_mut();
        };
        let heap = heap.cast::<crate::types::mi_heap_t>();
        unsafe {
            if align == 1
                || (crate::allocator::aligned::mi_malloc_satisfies_alignment(new_size, align)
                    && (p.is_null() || (p as usize).is_multiple_of(align)))
            {
                crate::allocator::alloc::mi_heap_realloc(heap, p, new_size)
            } else {
                crate::allocator::aligned::mi_heap_realloc_aligned(heap, p, new_size, align)
            }
        }
    }
}

/// The embedder interface of the no-OS backend, selected on `target_os =
/// "none"` targets or with `--cfg mi_pal="hooks"`. See `docs/platforms.md`.
#[cfg(any(mi_pal = "hooks", target_os = "none"))]
pub use pal::hooks;

mod allocator;
mod internal;
mod pal;
mod raw;
mod safe;
pub(crate) mod types;

/// Hidden helpers for Criterion benches only. Not part of the public API.
#[cfg(feature = "bench")]
#[doc(hidden)]
#[allow(missing_docs, missing_debug_implementations)]
pub mod __bench {
    pub use crate::allocator::aligned::{
        mi_malloc_aligned, mi_realloc_aligned, mi_zalloc_aligned,
    };
    pub use crate::allocator::alloc::{mi_malloc, mi_realloc, mi_zalloc};
    pub use crate::allocator::free::mi_free;
    pub use crate::internal::_mi_memcpy;
    #[cfg(feature = "bench-diagnostics")]
    pub use crate::allocator::bench_diagnostics::{
        mi_bench_page_batch_fixture_destroy, mi_bench_page_batch_fixture_new,
        mi_bench_page_batch_fixture_prepare, mi_bench_page_batch_fixture_run,
    };

    #[inline(always)]
    pub const fn satisfies_alignment(size: usize, alignment: usize) -> bool {
        crate::allocator::aligned::mi_malloc_satisfies_alignment(size, alignment)
    }
}

pub(crate) use internal::{atomic, bitmap, bits, random};
pub(crate) use pal as prim;
pub(crate) use allocator::os;
pub(crate) use types as core_types;

pub use safe::{AllocError, Config, Heap, Rimalloc, Stats};

}
