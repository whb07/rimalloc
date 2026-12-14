//! Crate-private C/C++ interposition entrypoints (`interpose` and
//! `cxx-overrides` features).

#[cfg(mi_c_malloc_fast)]
mod fast_override;
#[cfg(mi_osx_interpose)]
mod macos_interpose;
#[cfg(any(
    test,
    mi_c_malloc_fast,
    mi_cxx_shim_linked,
    mi_export_libc_aliases,
    mi_export_msvc_aliases,
    mi_export_cxx_aliases
))]
mod macros;
#[cfg(any(test, mi_export_libc_aliases, mi_osx_interpose))]
mod posix;
