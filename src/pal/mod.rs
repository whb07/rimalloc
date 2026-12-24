//! Hosted platform backends implementing `rimalloc_core::Pal`.
//!
//! One backend module is chosen at compile time for the target; the core
//! allocator sits in `rimalloc-core` and dispatches statically to [`ActivePal`].

#[cfg(any(target_os = "linux", target_os = "android"))]
#[path = "backend/linux.rs"]
mod backend;
#[cfg(target_os = "macos")]
#[path = "backend/apple.rs"]
mod backend;
#[cfg(target_os = "freebsd")]
#[path = "backend/freebsd.rs"]
mod backend;
#[cfg(windows)]
#[path = "backend/windows.rs"]
mod backend;

#[cfg(all(not(miri), any(windows, target_os = "linux")))]
mod cpu_nodes;
#[cfg(miri)]
mod miri_memory;
#[cfg(miri)]
#[path = "tls/std_tls.rs"]
mod std_tls;

use rimalloc_core::HostHooks;

/// Hosted [`rimalloc_core::Pal`] selected at compile time for the target.
pub(crate) struct ActivePal;

// SAFETY: composes the target backend's TLS, memory, lock, thread, and service
// parts (substituting Miri-compatible TLS, memory, and spinlock under Miri).
unsafe impl rimalloc_core::Pal for ActivePal {
    #[cfg(not(miri))]
    type Tls = backend::Tls;
    #[cfg(miri)]
    type Tls = std_tls::Tls;

    #[cfg(not(miri))]
    type Memory = backend::Os;
    #[cfg(miri)]
    type Memory = miri_memory::MiriMemory;

    #[cfg(not(miri))]
    type Lock = backend::Lock;
    #[cfg(miri)]
    type Lock = rimalloc_core::parts::SpinLock<backend::Os>;

    type Threads = backend::Os;
    type Services = backend::Os;
    const SIMD_ZERO: bool = true;

    #[cfg(not(miri))]
    const HOSTED: HostHooks = backend::HOSTED;
    #[cfg(miri)]
    const HOSTED: HostHooks = HostHooks {
        random_after_init: cfg!(target_os = "macos"),
        ..HostHooks::NONE
    };

    /// Copies `n` bytes with `faststrings` where it has a native SIMD backend,
    /// and with the compiler's `memcpy` elsewhere and under Miri and the
    /// sanitizers, which cannot see into its assembly. On other architectures
    /// `faststrings` has only a portable fallback that copies byte by byte.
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
    rimalloc_core::Allocator::<ActivePal>::new().init();
}

/// # Safety
///
/// Must be called only by the process detach destructor or an equivalent
/// process teardown path.
#[cfg(not(miri))]
#[inline(never)]
pub(crate) unsafe extern "C" fn process_detach() {
    unsafe { rimalloc_core::Allocator::<ActivePal>::new().process_exit() };
}

#[cfg(test)]
pub(crate) mod tests;
