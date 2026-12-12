//! Darwin's `os_unfair_lock`, the lock libmalloc uses: its waiters lend their
//! priority to the owner instead of spinning under QoS scheduling.

use core::sync::atomic::AtomicU32;

use super::sys;
use crate::pal::contract::RawLock;

/// An `os_unfair_lock_s`: one zero-initialized 32-bit word.
#[repr(transparent)]
#[derive(Debug)]
pub(crate) struct Lock(AtomicU32);

// SAFETY: `os_unfair_lock` provides mutual exclusion on the word and does not
// set `errno` or allocate.
unsafe impl RawLock for Lock {
    const INIT: Self = Self(AtomicU32::new(0));

    #[inline]
    fn lock(&self) {
        // SAFETY: the word is a live `os_unfair_lock`.
        unsafe { sys::os_unfair_lock_lock(self.0.as_ptr()) };
    }

    #[inline]
    fn try_lock(&self) -> bool {
        // SAFETY: the word is a live `os_unfair_lock`.
        unsafe { sys::os_unfair_lock_trylock(self.0.as_ptr()) }
    }

    #[inline]
    unsafe fn unlock(&self) {
        // SAFETY: the caller owns this `os_unfair_lock` on the current thread.
        unsafe { sys::os_unfair_lock_unlock(self.0.as_ptr()) };
    }
}
