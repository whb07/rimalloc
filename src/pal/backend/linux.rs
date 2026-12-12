//! Linux: ELF thread-local storage defined in assembly.

#[cfg(not(miri))]
#[path = "../tls/elf.rs"]
mod tls;
#[cfg(miri)]
#[path = "../tls/std_tls.rs"]
mod tls;

pub(crate) use tls::Tls;
