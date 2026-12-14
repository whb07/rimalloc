//! Crate-private C/C++ interposition entrypoints (`interpose` and
//! `cxx-overrides` features).

#[cfg(mi_c_malloc_fast)]
mod fast_override;
#[cfg(mi_osx_interpose)]
mod macos_interpose;
pub(crate) mod macros;
pub(crate) mod posix;
