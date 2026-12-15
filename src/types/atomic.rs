//! Atomic field wrappers for page thread-id and remote free-list protocols.

use super::ptr::BlockPtr;

mod page_thread;
mod thread_free;
pub(crate) use page_thread::AtomicPageThreadId;
pub(crate) use thread_free::{
    AtomicThreadFree, DetachedRemoteList, PublishedRemoteHead, RemotePushResult,
};

#[cfg(test)]
mod tests;

#[cfg(all(test, not(miri)))]
mod concurrency_models;
