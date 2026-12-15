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

/// Sets `errno` for an aligned allocation that returned null and returns null:
/// `EINVAL` for an alignment the allocator rejects (not a power of two, the
/// rule of `Alignment::new`), `ENOMEM` for overflow or exhaustion.
///
/// Classifying after the fact keeps the allocation itself on the plain
/// pointer-returning path, with no error value carried back from it.
#[cfg(mi_errno)]
#[cold]
#[inline(never)]
fn aligned_failure(alignment: usize) -> *mut core::ffi::c_void {
    let err = if crate::types::Alignment::new(alignment).is_some() {
        crate::pal::ENOMEM
    } else {
        crate::pal::EINVAL
    };
    crate::pal::set_errno(err);
    core::ptr::null_mut()
}
