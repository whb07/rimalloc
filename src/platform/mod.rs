//! What is left of the pre-PAL platform layer: `os`, the translation of
//! upstream `os.c`, and the legacy backends not yet ported onto `src/pal/`.

// `os` retains translated helpers that not every build uses.
#![allow(dead_code, non_camel_case_types, non_upper_case_globals)]

pub(crate) mod os;

#[cfg(mi_osx_interpose)]
mod macos;
