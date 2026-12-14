//! Mechanical Rust translation foundation for mimalloc 3.3.2.
//!
//! This crate provides safe Rust allocation, heap, options, statistics, and
//! process-info facades over a translated mimalloc allocator. The repository's
//! `capi` crate builds the mimalloc-compatible C ABI/interposition artifacts
//! from it. Borrowed callback guards live under [`unsafe_callbacks`] because
//! they require process-global safety obligations.
//!
//! The default library build produces:
//!
//! - an `rlib` with a deliberately small Rust-facing surface.
//!
//! The C ABI/interposition artifacts are built by the repository's `capi`
//! crate, which links this one:
//!
//! ```text
//! cargo build -p rimalloc-capi --release --features interpose
//! ```
//!
//! Use [`MiMalloc`] as a global allocator when a Rust `GlobalAlloc` facade is
//! needed, [`Allocation`] for owned byte allocations, [`Heap`] for safe heap
//! ownership, [`GlobalOptions`] and [`StatsSnapshot`] for non-printing
//! allocator controls and observations, or [`raw`] for the explicit C-shaped
//! compatibility surface. Implementation modules are crate-private so internal
//! translation structure does not become an accidental SemVer contract.
//!
//! # Targets
//!
//! The crate is `no_std`. One platform backend is selected per target: Linux
//! (glibc, musl, Android), macOS, FreeBSD, Windows, or none at all. On a
//! target with no operating system the embedder supplies memory and thread
//! lifecycle through the `hooks` module, which exists only there. Any other
//! target is rejected at compile time. `docs/platforms.md` in the repository
//! lists the targets and what has been verified on each.
//!
//! # Features
//!
//! - `std`: link `std` to catch panics from user callbacks. The crate is
//!   `no_std` on every target without it; it selects no platform code.
//! - `bench`: enables Criterion benchmarks and implies `std`.
//! - `compare`: enables comparison-oriented benchmark/test code.
//! - `bench-diagnostics`: enables benchmark-only hotspot counters and implies `std`.
//! - `secure`: enables secure-mode padding and encoded free lists.
//! - `guarded`: enables guarded allocation sampling.
//! - `track-valgrind`: enables Valgrind tracking shims.
//! - `track-asan`: enables ASan tracking shims.
//! - `c-header-macros`: exposes raw mimalloc C-header compatibility macros.
//! - `c-abi`: exports the C `mi_*` API unmangled.
//! - `cxx-overrides`: compiles and links C++ operator new/delete overrides.
//! - `interpose`: `c-abi` and `cxx-overrides`, plus the C library's allocator
//!   names.
//!
//! When `track-valgrind` and `track-asan` are both enabled by aggregate tooling
//! builds, Valgrind mode takes precedence.
//!
//! # Safety
//!
//! The exported C ABI and [`raw`] facade are unsafe by design: callers must
//! uphold mimalloc's pointer ownership, layout, alignment, threading, and
//! lifetime requirements. Safe Rust APIs encode ownership, initialization, and
//! heap lifetimes at the wrapper boundary.
//!
//! # Examples
//!
//! Use the Rust `GlobalAlloc` facade:
//!
//! ```rust,no_run
//! use rimalloc::MiMalloc;
//!
//! #[global_allocator]
//! static GLOBAL: MiMalloc = MiMalloc;
//!
//! fn main() {
//!     let values = Box::new([1usize, 2, 3, 4]);
//!     assert_eq!(values.iter().sum::<usize>(), 10);
//! }
//! ```
//!
//! Use the safe owned allocation wrapper when you want a Rust `Result` instead
//! of the C API's null-on-failure convention:
//!
//! ```rust,no_run
//! use core::alloc::Layout;
//! use rimalloc::Allocation;
//!
//! let layout = Layout::from_size_align(128, 16).unwrap();
//! let allocation = Allocation::zeroed(layout).unwrap();
//! assert_eq!(allocation.len(), 128);
//! ```
//!
//! Use the raw C-shaped facade only behind an explicit unsafe boundary:
//!
//! ```rust,no_run
//! unsafe {
//!     let p = rimalloc::raw::mi_malloc(64);
//!     rimalloc::raw::mi_free(p);
//! }
//! ```
//!
//! Raw calls are intentionally not safe Rust calls:
//!
//! ```rust,compile_fail
//! let p = rimalloc::raw::mi_malloc(64);
//! rimalloc::raw::mi_free(p);
//! ```
//!
//! With `c-header-macros` enabled, typed raw allocation macros also require
//! caller-side unsafe blocks:
//!
//! ```rust,ignore
//! unsafe {
//!     let p = rimalloc::mi_malloc_tp!(u64);
//!     rimalloc::raw::mi_free(p.cast());
//! }
//! ```
//!
//! ```rust,compile_fail
//! let p = rimalloc::mi_malloc_tp!(u64);
//! rimalloc::raw::mi_free(p.cast());
//! ```
//!
//! Header override macros follow the same raw unsafe-boundary policy:
//!
//! ```rust,compile_fail
//! let p = rimalloc::malloc!(64);
//! rimalloc::_aligned_free!(p);
//! ```
//!
//! ```rust,compile_fail
//! let p = rimalloc::mi_zalloc_tp!(u64);
//! rimalloc::raw::mi_free(p.cast());
//! ```
//!
//! ```rust,compile_fail
//! let p = rimalloc::mi_calloc_tp!(u64, 2);
//! rimalloc::raw::mi_free(p.cast());
//! ```
//!
//! ```rust,compile_fail
//! let p = rimalloc::mi_mallocn_tp!(u64, 2);
//! rimalloc::raw::mi_free(p.cast());
//! ```
//!
//! ```rust,compile_fail
//! let p = core::ptr::null_mut::<u64>();
//! let p = rimalloc::mi_reallocn_tp!(u64, p, 2);
//! rimalloc::raw::mi_free(p.cast());
//! ```
//!
//! ```rust,compile_fail
//! let p = core::ptr::null_mut::<u64>();
//! let p = rimalloc::mi_reallocn_tp!(p, u64, 2);
//! rimalloc::raw::mi_free(p.cast());
//! ```
//!
//! ```rust,compile_fail
//! let heap = core::ptr::null_mut();
//! let p = rimalloc::mi_heap_malloc_tp!(u64, heap);
//! rimalloc::raw::mi_free(p.cast());
//! ```
//!
//! ```rust,compile_fail
//! let heap = core::ptr::null_mut();
//! let p = rimalloc::mi_heap_zalloc_tp!(u64, heap);
//! rimalloc::raw::mi_free(p.cast());
//! ```
//!
//! ```rust,compile_fail
//! let heap = core::ptr::null_mut();
//! let p = rimalloc::mi_heap_calloc_tp!(u64, heap, 2);
//! rimalloc::raw::mi_free(p.cast());
//! ```
//!
//! ```rust,compile_fail
//! let heap = core::ptr::null_mut();
//! let p = rimalloc::mi_heap_mallocn_tp!(u64, heap, 2);
//! rimalloc::raw::mi_free(p.cast());
//! ```
//!
//! ```rust,compile_fail
//! let heap = core::ptr::null_mut();
//! let p = core::ptr::null_mut::<u64>();
//! let p = rimalloc::mi_heap_reallocn_tp!(u64, heap, p, 2);
//! rimalloc::raw::mi_free(p.cast());
//! ```
//!
//! ```rust,compile_fail
//! let heap = core::ptr::null_mut();
//! let p = core::ptr::null_mut::<u64>();
//! let p = rimalloc::mi_heap_recalloc_tp!(u64, heap, p, 2);
//! rimalloc::raw::mi_free(p.cast());
//! ```
//!
//! Implementation modules are not part of the crate-root public API:
//!
//! ```rust,compile_fail
//! let _ = rimalloc::alloc::mi_malloc(64);
//! ```
//!
//! ```rust,compile_fail
//! use rimalloc::{heap, internal, options, os, page};
//! ```
//!
//! Internal typestate witnesses are also not public API. External users cannot
//! forge allocator-core states such as local pages, foreign pages, abandoned
//! pages, or validated free requests:
//!
//! ```rust,compile_fail
//! use rimalloc::types::{LocalPage, ForeignPage, OwnedAbandonedPage};
//! ```
//!
//! ```rust,compile_fail
//! use rimalloc::types::ValidatedFree;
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
#![warn(rustdoc::bare_urls)]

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

pub mod raw;
pub use ffi::callbacks as unsafe_callbacks;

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
pub mod __capi {
    use core::ffi::c_void;
    use core::ptr;

    pub type RawHeap = crate::types::mi_heap_t;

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

    #[inline]
    const fn clamp_nonneg_u64(v: i64) -> u64 {
        if v <= 0 { 0 } else { v as u64 }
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
                || crate::allocator::aligned::mi_malloc_satisfies_alignment(new_size, align)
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
        if p.is_null() {
            return;
        }
        unsafe {
            if align <= 1 {
                crate::allocator::free::mi_free_size(p, size);
            } else {
                crate::allocator::free::mi_free_size_aligned(p, size, align);
            }
        }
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
        let mut raw = crate::allocator::stats::mi_stats_t::default();
        unsafe { crate::allocator::stats::mi_stats_init(ptr::addr_of_mut!(raw)) };
        crate::allocator::init::mi_thread_init();
        if !unsafe { crate::allocator::stats::mi_stats_get(ptr::addr_of_mut!(raw)) } {
            return false;
        }
        unsafe {
            out.write(RawStats {
                reserved_bytes: clamp_nonneg_u64(raw.reserved.current),
                peak_reserved_bytes: clamp_nonneg_u64(raw.reserved.peak),
                committed_bytes: clamp_nonneg_u64(raw.committed.current),
                peak_committed_bytes: clamp_nonneg_u64(raw.committed.peak),
                pages_active: clamp_nonneg_u64(raw.pages.current),
                pages_abandoned: clamp_nonneg_u64(raw.pages_abandoned.current),
                arena_count: clamp_nonneg_u64(raw.arena_count.total),
            });
        }
        true
    }

    /// # Safety
    /// Must not race with allocator teardown.
    #[inline]
    pub unsafe fn heap_new() -> *mut RawHeap {
        unsafe { crate::allocator::heap::mi_heap_new() }
    }

    /// # Safety
    /// `heap` must be null or a live heap returned by `heap_new`.
    #[inline]
    pub unsafe fn heap_destroy(heap: *mut RawHeap) {
        if !heap.is_null() {
            unsafe { crate::allocator::heap::mi_heap_destroy(heap) };
        }
    }

    /// # Safety
    /// `heap` must be null or a live current-thread heap returned by `heap_new`.
    #[inline]
    pub unsafe fn heap_alloc(heap: *mut RawHeap, size: usize, align: usize) -> *mut c_void {
        let Some(align) = valid_align(align) else {
            return ptr::null_mut();
        };
        unsafe {
            if align == 1 || crate::allocator::aligned::mi_malloc_satisfies_alignment(size, align) {
                crate::allocator::alloc::mi_heap_malloc(heap, size)
            } else {
                crate::allocator::aligned::mi_heap_malloc_aligned(heap, size, align)
            }
        }
    }

    /// # Safety
    /// `heap` must be null or a live current-thread heap returned by `heap_new`.
    #[inline]
    pub unsafe fn heap_zalloc(heap: *mut RawHeap, size: usize, align: usize) -> *mut c_void {
        let Some(align) = valid_align(align) else {
            return ptr::null_mut();
        };
        unsafe {
            if align == 1 || crate::allocator::aligned::mi_malloc_satisfies_alignment(size, align) {
                crate::allocator::alloc::mi_heap_zalloc(heap, size)
            } else {
                crate::allocator::aligned::mi_heap_zalloc_aligned(heap, size, align)
            }
        }
    }

    /// # Safety
    /// `heap` must be null or a live current-thread heap returned by `heap_new`,
    /// and `p` must be null or a live allocation from that heap.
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
        unsafe {
            if align == 1
                || crate::allocator::aligned::mi_malloc_satisfies_alignment(new_size, align)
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
mod ffi;
mod internal;
mod pal;
mod safe;
pub(crate) mod types;

/// Hidden helpers for Criterion benches only. Not part of the public API.
#[cfg(feature = "bench")]
#[doc(hidden)]
pub mod __bench {
    pub use crate::internal::_mi_memcpy;
}

// Raw and translated compatibility code retain these FFI module names.
pub(crate) use ffi::{abi, headers, mimalloc};

// Translated atomic/bitmap/bit/random helpers retain their upstream module
// vocabulary. New Rust-native helpers should use owning `internal` paths.
pub(crate) use internal::{atomic, bitmap, bits, random};

// Platform compatibility code mirrors upstream `prim` and `os` names.
pub(crate) use pal as prim;
pub(crate) use allocator::os;

// Internal interposition code retains the translated override-macro path.
#[allow(unused_imports)] // Used only by target-specific override expansions.
pub(crate) use raw::macros as alloc_override;

// Mechanical code uses `core_types` as the typed invariant namespace; new
// Rust-native code should depend on the owning `types` module.
pub(crate) use types as core_types;

pub use safe::{
    AllocError, Allocation, GlobalOptions, Heap, HeapAllocation, HeapError, HeapRef,
    InitializedAllocation, InitializedHeapAllocation, LayoutError, MainHeap, OptionError,
    OptionKey, ProcessInfo, ResizeError, ResizeErrorKind, StatCount, StatTotal, StatsError,
    StatsSnapshot, TryAllocError,
};

/// Rust [`GlobalAlloc`](core::alloc::GlobalAlloc) facade backed by the crate's
/// mimalloc implementation.
///
/// This wrapper is intentionally small and process-wide. Use [`Heap`] for
/// heap-scoped allocation ownership, [`GlobalOptions`] for supported
/// process-global safe options, and [`StatsSnapshot`] for non-printing
/// statistics.
///
/// # `GlobalAlloc` scope
///
/// `MiMalloc` implements Rust's process-wide global allocator interface. When
/// declared with `#[global_allocator]`, Rust allocation APIs such as `Box`,
/// `Vec`, and `String` allocate through this facade after the static allocator
/// has been selected.
///
/// # Zero-size layouts
///
/// The [`GlobalAlloc`](core::alloc::GlobalAlloc) contract requires callers to pass non-zero-size layouts
/// to `alloc` and `alloc_zeroed`; zero-size allocation behavior is therefore
/// inherited from the unsafe trait contract. Safe wrappers in this crate handle
/// zero-size layouts separately.
///
/// # Alignment
///
/// Layouts with alignment up to mimalloc's default maximum alignment use the
/// normal allocation path. Over-aligned layouts use mimalloc's aligned
/// allocation and reallocation paths.
///
/// # Allocation failure
///
/// Allocation and reallocation return a null pointer on failure, matching the
/// [`GlobalAlloc`](core::alloc::GlobalAlloc) contract. The facade does not panic on allocation failure.
///
/// # Deallocation layouts
///
/// `dealloc` expects the pointer and layout to describe a live allocation that
/// came from this allocator, as required by [`GlobalAlloc`](core::alloc::GlobalAlloc). Passing any other
/// pointer, an already-freed pointer, or a mismatched layout is caller UB under
/// Rust's allocator contract.
///
/// # Reallocation
///
/// `realloc` preserves the old contents up to `min(old_size, new_size)` on
/// success, following mimalloc's reallocation behavior. If reallocation fails,
/// it returns null and leaves the original allocation valid for the caller to
/// free.
///
/// # Panic and unwind behavior
///
/// The facade itself does not intentionally panic. The crate defines no panic
/// handler; a Rust binary that depends on it supplies its own, or uses the
/// standard library's.
///
/// # Thread behavior
///
/// `MiMalloc` is a zero-sized facade over mimalloc's process allocator and is
/// safe to use as a global allocator from multiple threads. Thread-local
/// allocator state remains internal to mimalloc.
///
/// # Feature interactions
///
/// The `secure`, `guarded`, `track-valgrind`, and `track-asan` features may
/// change allocator hardening or diagnostics, but they do not change the
/// `GlobalAlloc` ownership, alignment, failure, or deallocation contracts.
/// The `std` feature affects documentation, examples, and tests, not the
/// `GlobalAlloc` contract.
///
/// ```rust,no_run
/// use rimalloc::MiMalloc;
///
/// #[global_allocator]
/// static GLOBAL: MiMalloc = MiMalloc;
/// ```
#[derive(Clone, Copy, Debug, Default)]
pub struct MiMalloc;

unsafe impl core::alloc::GlobalAlloc for MiMalloc {
    unsafe fn alloc(&self, layout: core::alloc::Layout) -> *mut u8 {
        unsafe {
            if allocator::aligned::mi_malloc_satisfies_alignment(layout.size(), layout.align()) {
                allocator::alloc::mi_malloc(layout.size()).cast()
            } else {
                allocator::aligned::mi_malloc_aligned(layout.size(), layout.align()).cast()
            }
        }
    }

    unsafe fn alloc_zeroed(&self, layout: core::alloc::Layout) -> *mut u8 {
        unsafe {
            if allocator::aligned::mi_malloc_satisfies_alignment(layout.size(), layout.align()) {
                allocator::alloc::mi_zalloc(layout.size()).cast()
            } else {
                allocator::aligned::mi_zalloc_aligned(layout.size(), layout.align()).cast()
            }
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, _layout: core::alloc::Layout) {
        unsafe { allocator::free::mi_free(ptr.cast()) }
    }

    unsafe fn realloc(
        &self,
        ptr: *mut u8,
        layout: core::alloc::Layout,
        new_size: usize,
    ) -> *mut u8 {
        unsafe {
            if allocator::aligned::mi_malloc_satisfies_alignment(new_size, layout.align()) {
                allocator::alloc::mi_realloc(ptr.cast(), new_size).cast()
            } else {
                allocator::aligned::mi_realloc_aligned(ptr.cast(), new_size, layout.align()).cast()
            }
        }
    }
}

}
