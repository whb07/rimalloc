//! Hosted platform backends implementing `rimalloc_core::Pal`.
//!
//! One backend module is chosen at compile time for the target; the core
//! allocator sits in `rimalloc-core` and dispatches statically to [`ActivePal`].

#[cfg(all(not(miri), any(windows, target_os = "linux")))]
mod cpu_nodes;

pub(crate) use backend::HostPal as ActivePal;

/// Expands the items of the first arm whose predicate holds, like the unstable
/// `core::cfg_select!`. Arms cannot overlap and the `_` arm catches the rest.
macro_rules! cfg_select {
    (@arms $seen:tt) => {};
    (@arms $seen:tt _ => { $($item:item)* }) => {
        $( #[cfg(not(any $seen))] $item )*
    };
    (@arms ($($seen:meta,)*) $predicate:meta => { $($item:item)* } $($rest:tt)*) => {
        cfg_select! { @emit ($($seen,)*) $predicate { $($item)* } }
        cfg_select! { @arms ($($seen,)* $predicate,) $($rest)* }
    };
    (@emit $seen:tt $predicate:meta { $($item:item)* }) => {
        $( #[cfg(all($predicate, not(any $seen)))] $item )*
    };
    ($($arms:tt)*) => {
        cfg_select! { @arms () $($arms)* }
    };
}

// Each arm names one target backend. Adding a target means adding a backend
// module that implements the contract traits and a single arm here.
cfg_select! {
    any(
        all(
            target_os = "linux",
            any(target_env = "gnu", target_env = "musl"),
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
        all(target_os = "linux", target_env = "gnu", target_arch = "riscv64"),
        all(target_os = "android", target_arch = "aarch64")
    ) => {
        #[path = "backend/linux.rs"]
        mod backend;
    }
    all(target_os = "macos", any(target_arch = "x86_64", target_arch = "aarch64")) => {
        #[path = "backend/apple.rs"]
        mod backend;
    }
    all(target_os = "freebsd", target_arch = "x86_64") => {
        #[path = "backend/freebsd.rs"]
        mod backend;
    }
    all(
        windows,
        target_env = "msvc",
        not(target_vendor = "uwp"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ) => {
        #[path = "backend/windows.rs"]
        mod backend;
    }
    _ => {
        compile_error!("rimalloc has no platform backend for this target");
    }
}

// rustfmt does not look inside `cfg_select!`, so `cargo fmt` would skip every
// backend and the files they include by `#[path]`. These declarations show
// them to rustfmt, which follows `mod` items without evaluating `cfg`;
// `cfg(any())` is never true, so they compile to nothing.
#[cfg(any())]
#[path = "backend/apple.rs"]
mod fmt_apple;
#[cfg(any())]
#[path = "backend/freebsd.rs"]
mod fmt_freebsd;
#[cfg(any())]
#[path = "backend/linux.rs"]
mod fmt_linux;
#[cfg(any())]
#[path = "backend/windows.rs"]
mod fmt_windows;

/// Copies `n` bytes with `faststrings` where it has a native SIMD backend, and
/// with the compiler's `memcpy` elsewhere and under Miri and the sanitizers,
/// which cannot see into its assembly. On other architectures `faststrings`
/// has only a portable fallback that copies byte by byte.
///
/// # Safety
/// As for `rimalloc_core::Pal::copy`.
#[inline(always)]
unsafe fn copy(dst: *mut u8, src: *const u8, n: usize) {
    if cfg!(all(
        not(miri),
        not(rimalloc_sanitizer_runtime),
        any(
            all(target_arch = "aarch64", target_feature = "neon"),
            all(target_arch = "x86_64", target_feature = "sse2")
        )
    )) {
        // SAFETY: forwarded from this function's contract.
        let _ = unsafe { faststrings::memcpy(dst, src, n) };
    } else {
        // SAFETY: forwarded from this function's contract.
        unsafe { core::ptr::copy_nonoverlapping(src, dst, n) };
    }
}

#[cfg(any(test, rimalloc_errno_get))]
pub(crate) use backend::get_errno;
#[cfg(any(test, rimalloc_errno))]
pub(crate) use backend::{EINVAL, ENOMEM, set_errno};

// Process lifecycle: the entry points a hosted backend's loader hooks call.

/// # Safety
///
/// Must be called only by the process attach constructor or an equivalent
/// process initialization path.
#[cfg(not(miri))]
#[inline(never)]
pub(crate) unsafe extern "C" fn process_attach() {
    unsafe { rimalloc_core::__raw::init::process_init::<ActivePal>() }
}

/// # Safety
///
/// Must be called only by the process detach destructor or an equivalent
/// process teardown path.
#[cfg(not(miri))]
#[inline(never)]
pub(crate) unsafe extern "C" fn process_detach() {
    unsafe { rimalloc_core::__raw::init::process_done::<ActivePal>() }
}

#[cfg(test)]
pub(crate) mod tests;
