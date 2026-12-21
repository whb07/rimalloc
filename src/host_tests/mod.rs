//! Hosted-only unit tests that exercise real OS virtual memory (`reserve`,
//! `commit`, `decommit`, `protect`, guard pages), `errno` preservation, raw
//! `pthread_create`, ELF TLS, and `crate::__capi`.

mod alloc;
mod init;
mod os;
