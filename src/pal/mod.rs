//! Platform abstraction layer: the only code that knows which operating system
//! or CPU it is built for (PAL_SPEC.md section 6).
//!
//! One backend is selected here, once. The allocator core calls the functions
//! and reads the constants below and contains no target predicates.

pub(crate) mod contract;

pub(crate) use contract::ThreadSlot;
use contract::Tls;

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

cfg_select! {
    all(
        target_os = "linux",
        any(target_env = "gnu", target_env = "musl"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ) => {
        #[path = "backend/linux.rs"]
        mod backend;
    }
    all(target_os = "macos", any(target_arch = "x86_64", target_arch = "aarch64")) => {
        #[path = "backend/apple.rs"]
        mod backend;
    }
    _ => {
        compile_error!(
            "rimalloc does not support this target: no platform backend claims it (PAL_SPEC.md section 5)"
        );
    }
}

/// See [`Tls::INIT_AS_NULL`].
pub(crate) const TLS_INIT_AS_NULL: bool = <backend::Tls as Tls>::INIT_AS_NULL;
/// See [`Tls::LAZY_COLD_SLOTS`].
pub(crate) const TLS_LAZY_COLD_SLOTS: bool = <backend::Tls as Tls>::LAZY_COLD_SLOTS;

/// Reads the calling thread's slot `SLOT`, a [`ThreadSlot`] index.
#[inline(always)]
pub(crate) fn tls_get<const SLOT: usize>() -> *mut core::ffi::c_void {
    <backend::Tls as Tls>::get::<SLOT>()
}

/// Writes the calling thread's slot `SLOT`, a [`ThreadSlot`] index.
#[inline(always)]
pub(crate) fn tls_set<const SLOT: usize>(value: *mut core::ffi::c_void) {
    <backend::Tls as Tls>::set::<SLOT>(value);
}

/// See [`Tls::slot_exists`].
#[inline(always)]
pub(crate) fn tls_slot_exists<const SLOT: usize>() -> bool {
    <backend::Tls as Tls>::slot_exists::<SLOT>()
}

/// The calling thread's id; see [`Tls::thread_id`].
#[inline(always)]
pub(crate) fn _mi_prim_thread_id() -> crate::types::mi_threadid_t {
    <backend::Tls as Tls>::thread_id()
}

#[cfg(test)]
mod tests;
