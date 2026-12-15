//! Per-thread state in a context the embedder supplies.
//!
//! With no operating system there is no thread pointer convention to build
//! on, so the embedder tells the allocator where the calling thread's
//! [`ThreadContext`] is. The context's address doubles as the thread id.

use core::cell::Cell;
use core::ffi::c_void;
use core::ptr::{self, NonNull};

use super::platform;
use crate::pal::contract::{self, ThreadSlot};
use crate::types::ThreadId;

/// Words in a context: the five slots, the armed exit heap, and two spare.
const WORDS: usize = 8;
/// The thread heap `thread_exit` must tear down, set when a thread gets one.
pub(super) const EXIT_HEAP: usize = ThreadSlot::COUNT;

const _: () = assert!(EXIT_HEAP < WORDS);

/// Per-thread allocator state.
///
/// A context is one cache line. All-zero is the valid initial state, which is
/// what [`ThreadContext::new`] and zeroed static storage give. The allocator
/// identifies a thread by the address of its context, so a context must not
/// move while its thread can allocate.
#[repr(C, align(64))]
pub struct ThreadContext {
    words: [Cell<*mut c_void>; WORDS],
}

// SAFETY: the allocator reads and writes a context only on the thread whose
// `Platform::thread_context` returns it; the embedder upholds that.
unsafe impl Sync for ThreadContext {}

// SAFETY: the words are plain addresses the allocator only touches from the
// owning thread. `Send` lets embedders move an unallocated or exited context
// (or migrate an owning pointer such as `Box<Task>` whose `ThreadContext`
// address stays fixed) across threads; while a thread can allocate, its
// `ThreadContext` must remain at a fixed address (`Platform` obligation 1).
unsafe impl Send for ThreadContext {}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ThreadContext>();
};

impl ThreadContext {
    /// A context for a thread that has not allocated yet.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            words: [const { Cell::new(ptr::null_mut()) }; WORDS],
        }
    }
}

impl Default for ThreadContext {
    fn default() -> Self {
        Self::new()
    }
}

impl core::fmt::Debug for ThreadContext {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ThreadContext").finish_non_exhaustive()
    }
}

#[inline(always)]
fn current() -> NonNull<ThreadContext> {
    // SAFETY: `set_platform!` defines this symbol from the embedder's
    // `Platform::thread_context`.
    unsafe { platform::__rimalloc_hooks_v1_thread_context() }
}

/// Reads pointer slot `index` of the calling thread's context.
#[inline(always)]
pub(super) fn word(index: usize) -> *mut c_void {
    // SAFETY: the embedder returns the calling thread's live context, which
    // only this thread accesses.
    unsafe { current().as_ref() }.words[index].get()
}

/// Writes pointer slot `index` of the calling thread's context.
#[inline(always)]
pub(super) fn set_word(index: usize, value: *mut c_void) {
    // SAFETY: as in `word`.
    unsafe { current().as_ref() }.words[index].set(value);
}

/// Returns the calling thread's context to its initial all-null state.
#[inline]
pub(super) fn clear() {
    // SAFETY: as in `word`.
    for cell in &unsafe { current().as_ref() }.words {
        cell.set(ptr::null_mut());
    }
}

pub(crate) struct Tls;

impl contract::Tls for Tls {
    const INIT_AS_NULL: bool = true;

    #[inline(always)]
    fn get<const SLOT: usize>() -> *mut c_void {
        word(SLOT)
    }

    #[inline(always)]
    fn set<const SLOT: usize>(value: *mut c_void) {
        set_word(SLOT, value);
    }

    /// The address of the thread's context.
    #[inline(always)]
    fn thread_id() -> ThreadId {
        // SAFETY: `ThreadContext` is 64-byte aligned and non-null, so its
        // address exceeds 1 with its low two bits clear.
        unsafe { ThreadId::new_unchecked(current().as_ptr().addr()) }
    }
}
