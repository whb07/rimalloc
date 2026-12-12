//! The contract between the allocator core and a platform backend
//! (PAL_SPEC.md section 7).
//!
//! Each capability is a trait that a backend implements on a zero-sized type.
//! Dispatch is static; the traits exist so that a backend missing an operation
//! fails to compile instead of falling through to a default.

use core::ffi::c_void;

use crate::types::mi_threadid_t;

/// The words of per-thread allocator state, as `Tls` slot indices.
pub(crate) struct ThreadSlot;

impl ThreadSlot {
    /// Default thread heap. Starts as the empty-heap sentinel unless
    /// [`Tls::INIT_AS_NULL`].
    pub(crate) const THEAP_DEFAULT: usize = 0;
    /// Most recently used thread heap. Starts like `THEAP_DEFAULT`.
    pub(crate) const THEAP_CACHED: usize = 1;
    /// This thread's heap in the main heap. Starts null.
    pub(crate) const THEAP_MAIN: usize = 2;
    /// Dynamic thread-local table. Starts as the empty table unless
    /// [`Tls::INIT_AS_NULL`].
    pub(crate) const THREAD_LOCALS: usize = 3;
    /// Diagnostic output recursion flag. Starts zero.
    pub(crate) const RECURSE: usize = 4;
    /// Not every backend sizes a block from this.
    #[allow(dead_code)]
    pub(crate) const COUNT: usize = 5;
}

/// Per-thread state and thread identity.
///
/// `get` and `set` move raw words: they never map null to a sentinel, never
/// allocate, never take a lock and never re-enter the allocator, including on
/// a thread's first access and during its teardown. `SLOT` is a [`ThreadSlot`]
/// index.
pub(crate) trait Tls {
    /// True if every slot starts null. When false, `THEAP_DEFAULT`,
    /// `THEAP_CACHED` and `THREAD_LOCALS` start as their sentinels and the
    /// core never stores null in them.
    const INIT_AS_NULL: bool;

    /// True if a cold slot (`THEAP_MAIN`, `THREAD_LOCALS`, `RECURSE`) is
    /// backed by a key the backend creates on the first non-null `set`. The
    /// core then avoids touching cold slots it can derive another way.
    const LAZY_COLD_SLOTS: bool = false;

    fn get<const SLOT: usize>() -> *mut c_void;
    fn set<const SLOT: usize>(value: *mut c_void);

    /// False only while a lazy cold slot has never been set on any thread.
    fn slot_exists<const SLOT: usize>() -> bool {
        true
    }

    /// Unique among live threads, stable for the thread's life, greater than
    /// one, with its low two bits clear, and never
    /// `MI_THREADID_ABANDONED_MAPPED`.
    fn thread_id() -> mi_threadid_t;
}
