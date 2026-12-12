//! macOS: Darwin thread-specific data slots.

#[cfg(not(miri))]
#[path = "../sys/apple.rs"]
mod sys;

#[cfg(not(miri))]
#[path = "../tls/darwin_tsd.rs"]
mod tls;
#[cfg(miri)]
#[path = "../tls/std_tls.rs"]
mod tls;

pub(crate) use tls::Tls;
