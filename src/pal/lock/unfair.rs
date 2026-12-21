//! Darwin's `os_unfair_lock`, the lock libmalloc uses: its waiters lend their
//! priority to the owner instead of spinning under QoS scheduling.

use super::sys;
use crate::pal::contract::{LockWord, RawLock};

/// Stateless `os_unfair_lock` operating on the leading 32 bits of [`LockWord`].
pub(crate) struct Lock;

// SAFETY: `os_unfair_lock` provides mutual exclusion on the leading 32-bit
// zero-initialized word of `LockWord` and does not set `errno` or allocate.
unsafe impl RawLock for Lock {
    #[inline]
    fn lock(word: &LockWord) {
        // SAFETY: `UnfairLock` accesses `word` exclusively as a 32-bit `os_unfair_lock`.
        unsafe { sys::os_unfair_lock_lock(word.as_atomic_u32().as_ptr()) };
    }

    #[inline]
    fn try_lock(word: &LockWord) -> bool {
        // SAFETY: `UnfairLock` accesses `word` exclusively as a 32-bit `os_unfair_lock`.
        unsafe { sys::os_unfair_lock_trylock(word.as_atomic_u32().as_ptr()) }
    }

    #[inline]
    unsafe fn unlock(word: &LockWord) {
        // SAFETY: the caller owns this `os_unfair_lock` on the current thread.
        unsafe { sys::os_unfair_lock_unlock(word.as_atomic_u32().as_ptr()) };
    }
}
