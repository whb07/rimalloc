//! Platform abstraction layer.
//!
//! One backend module is chosen at compile time for the target; the rest of the
//! crate talks to it only through the composed traits in [`contract`]. The
//! allocator core sits above this module and never tests a target OS or
//! architecture.

pub(crate) mod contract;
pub(crate) mod parts;

#[cfg(any(test, rimalloc_errno))]
use core::ffi::c_int;

pub(crate) use backend::HostPal as ActivePal;
#[cfg(rimalloc_os_process)]
pub(crate) use contract::ProcessInfo;
pub(crate) use contract::{
    CommitMode, DecommitOutcome, LargePageRequest, LockWord, MemConfig, Memory, NumaNodeMask,
    OsAllocRequest, OsError, PageAccess, Pal, RawLock, Services, ThreadSlot, Threads, Tls,
};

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

mod arch;
pub(crate) mod probe;

#[cfg(all(debug_assertions, not(test)))]
pub(crate) use arch::trap_abort;
/// The native `x86_64` SysV zero kernel, for the Linux `calloc` assembly fast
/// path in `src/raw/libc_unix.rs` (`rimalloc_c_malloc_fast` implies it).
#[cfg(rimalloc_c_malloc_fast)]
pub(crate) use arch::zero::memzero as memzero_asm;
pub(crate) use arch::{memcpy_fast, memset_fast, memzero_fast, static_addr};

/// Highest virtual address bits of a user-space pointer: x86-64 canonical
/// user addresses end at 47 bits (even on `x86_64-unknown-none` without SSE2).
pub(crate) const MAX_VABITS: usize = if cfg!(target_arch = "x86_64") { 47 } else { 48 };

/// Defines a `static` with hidden visibility and a crate-private link name
/// on ELF targets (Linux, FreeBSD) so `static_addr!` and the ELF TLS block
/// bind directly to this image's copy without exporting a symbol. On other
/// targets it expands to an ordinary Rust static.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
macro_rules! elf_hidden_static {
    ($(#[$meta:meta])* $vis:vis static $name:ident: $ty:ty = $init:expr;) => {
        $(#[$meta])*
        #[unsafe(export_name = concat!("__rimalloc_", stringify!($name)))]
        $vis static $name: $ty = $init;
        core::arch::global_asm!(concat!(".hidden __rimalloc_", stringify!($name)));
    };
}
#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
macro_rules! elf_hidden_static {
    ($(#[$meta:meta])* $vis:vis static $name:ident: $ty:ty = $init:expr;) => {
        $(#[$meta])*
        $vis static $name: $ty = $init;
    };
}
pub(crate) use elf_hidden_static;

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
    unsafe { crate::allocator::init::process_init::<ActivePal>() }
}

/// # Safety
///
/// Must be called only by the process detach destructor or an equivalent
/// process teardown path.
#[cfg(rimalloc_os_process)]
#[inline(never)]
pub(crate) unsafe extern "C" fn process_detach() {
    unsafe { crate::allocator::init::process_done::<ActivePal>() }
}

#[cfg(test)]
pub(crate) mod tests;
