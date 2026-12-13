//! A mutex on the kernel's wait-on-address primitive: a Linux futex, or
//! FreeBSD's `_umtx_op`.
//!
//! The word is 0 when unlocked, 1 when locked with no waiter, and 2 when
//! locked with a possible waiter. The uncontended paths are one atomic
//! exchange each and never enter the kernel. The backend's `futex_wait` and
//! `futex_wake` leave `errno` untouched.

use core::sync::atomic::{AtomicU32, Ordering};

use super::sys;
use crate::pal::contract::RawLock;

const UNLOCKED: u32 = 0;
const LOCKED: u32 = 1;
const CONTENDED: u32 = 2;

/// Rounds a waiter spins before sleeping; critical sections are short.
const SPIN_ROUNDS: u32 = 100;

#[repr(transparent)]
#[derive(Debug)]
pub(crate) struct Lock(AtomicU32);

impl Lock {
    #[cold]
    fn lock_contended(&self) {
        let mut state = self.0.load(Ordering::Relaxed);
        let mut spins = 0;
        while state == LOCKED && spins < SPIN_ROUNDS {
            core::hint::spin_loop();
            state = self.0.load(Ordering::Relaxed);
            spins += 1;
        }
        if state == UNLOCKED
            && self
                .0
                .compare_exchange(UNLOCKED, LOCKED, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
        {
            return;
        }
        // Take the lock marked contended, so the unlock that follows wakes the
        // next waiter; sleep whenever someone else still holds it.
        while self.0.swap(CONTENDED, Ordering::Acquire) != UNLOCKED {
            // SAFETY: the word outlives the call. The kernel returns at once if
            // it no longer reads `CONTENDED`, and a spurious return only
            // repeats the loop.
            unsafe { sys::futex_wait(self.0.as_ptr(), CONTENDED) };
        }
    }
}

// SAFETY: a thread owns the lock from the exchange that moved the word off
// `UNLOCKED` until its `unlock`, and the wait and wake calls neither set
// `errno` nor allocate.
unsafe impl RawLock for Lock {
    const INIT: Self = Self(AtomicU32::new(UNLOCKED));

    #[inline]
    fn lock(&self) {
        if self
            .0
            .compare_exchange(UNLOCKED, LOCKED, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            self.lock_contended();
        }
    }

    #[inline]
    fn try_lock(&self) -> bool {
        self.0
            .compare_exchange(UNLOCKED, LOCKED, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    }

    #[inline]
    unsafe fn unlock(&self) {
        if self.0.swap(UNLOCKED, Ordering::Release) == CONTENDED {
            // SAFETY: the word outlives the call.
            unsafe { sys::futex_wake(self.0.as_ptr(), 1) };
        }
    }
}
