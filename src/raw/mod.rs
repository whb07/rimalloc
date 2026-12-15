//! Crate-private C/C++ interposition entrypoints (`interpose` and
//! `cxx-overrides` features).

#[cfg(all(
    mi_os_process,
    not(mi_c_malloc_fast),
    any(test, all(mi_export_libc_aliases, not(mi_sanitizer_runtime)))
))]
mod bootstrap;
#[cfg(mi_export_cxx_aliases)]
mod cxx;
#[cfg(any(test, mi_c_malloc_fast, mi_export_libc_aliases))]
mod libc_unix;
#[cfg(mi_osx_interpose)]
mod macos_interpose;
#[cfg(mi_export_msvc_aliases)]
mod msvc;
#[cfg(any(test, mi_export_libc_aliases, mi_osx_interpose))]
mod posix;
