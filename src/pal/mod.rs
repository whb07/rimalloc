//! Hosted platform backends implementing `rimalloc_core::Pal`.
//!
//! One backend module is chosen at compile time for the target; the core
//! allocator sits in `rimalloc-core` and dispatches statically to [`ActivePal`].

pub(crate) use rimalloc_core as contract;
#[cfg(any(
    miri,
    rimalloc_pal = "hooks",
    target_os = "none",
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd",
))]
pub(crate) use rimalloc_core::parts;

#[cfg(any(test, rimalloc_errno))]
use core::ffi::c_int;

#[cfg(all(rimalloc_os_process, any(windows, all(target_os = "linux", not(miri)))))]
mod cpu_nodes;

pub(crate) use backend::HostPal as ActivePal;
#[cfg(test)]
pub(crate) use rimalloc_core::{Memory, Pal, ThreadSlot, Tls};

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
    // Checked first so `--cfg rimalloc_pal="hooks"` can run the no-OS backend on a
    // host target as well as on bare metal (`target_os = "none"`).
    any(rimalloc_pal = "hooks", target_os = "none") => {
        #[path = "backend/hooks.rs"]
        mod backend;
        pub use backend::api as hooks;
        #[cfg(test)]
        pub(crate) use backend::set_platform_in_crate;
    }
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
#[path = "backend/hooks.rs"]
mod fmt_hooks;
#[cfg(any())]
#[path = "backend/linux.rs"]
mod fmt_linux;
#[cfg(any())]
#[path = "backend/windows.rs"]
mod fmt_windows;

/// The native `x86_64` SysV zero kernel, for the Linux `calloc` assembly fast
/// path in `src/raw/libc_unix.rs` (`rimalloc_c_malloc_fast` implies it).
#[cfg(rimalloc_c_malloc_fast)]
pub(crate) use rimalloc_core::__raw::arch::memzero_asm;

#[cfg(any(test, rimalloc_errno))]
pub(crate) use backend::{EINVAL, ENOMEM};

/// Reads the calling thread's `errno`, where there is one (`0` otherwise).
/// Hosted-only: never part of the core `Pal` contract.
#[cfg(any(test, rimalloc_errno_get))]
#[inline(always)]
pub(crate) fn get_errno() -> c_int {
    backend::get_errno()
}

/// Publishes `err` to the calling thread's `errno`, where there is one.
/// Hosted-only: never part of the core `Pal` contract.
#[cfg(any(test, rimalloc_errno))]
#[inline(always)]
pub(crate) fn set_errno(err: c_int) {
    backend::set_errno(err);
}

// Process lifecycle: the entry points a hosted backend's loader hooks call.

/// # Safety
///
/// Must be called only by the process attach constructor or an equivalent
/// process initialization path.
#[cfg(rimalloc_os_process)]
#[inline(never)]
pub(crate) unsafe extern "C" fn process_attach() {
    unsafe { rimalloc_core::__raw::init::process_init::<ActivePal>() }
}

/// # Safety
///
/// Must be called only by the process detach destructor or an equivalent
/// process teardown path.
#[cfg(rimalloc_os_process)]
#[inline(never)]
pub(crate) unsafe extern "C" fn process_detach() {
    unsafe { rimalloc_core::__raw::init::process_done::<ActivePal>() }
}

#[cfg(test)]
pub(crate) mod tests;
