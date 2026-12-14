//! A test-and-test-and-set spinlock, for targets with nothing to block on.

use core::sync::atomic::{AtomicU32, Ordering};

use crate::pal::contract::RawLock;

#[repr(transparent)]
#[derive(Debug)]
pub(crate) struct Lock(AtomicU32);

// SAFETY: the word is 1 exactly while one thread owns the lock, and only
// atomic operations touch it.
unsafe impl RawLock for Lock {
    const INIT: Self = Self(AtomicU32::new(0));

    #[inline]
    fn lock(&self) {
        while self
            .0
            .compare_exchange_weak(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            // Waiters spin on a shared read, not on the exchange.
            while self.0.load(Ordering::Relaxed) != 0 {
                #[cfg(any(mi_pal = "hooks", target_os = "none"))]
                super::relax();
                #[cfg(not(any(mi_pal = "hooks", target_os = "none")))]
                core::hint::spin_loop();
            }
        }
    }

    #[inline]
    fn try_lock(&self) -> bool {
        self.0
            .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    }

    #[inline]
    unsafe fn unlock(&self) {
        self.0.store(0, Ordering::Release);
    }
}
