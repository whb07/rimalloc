//! A Windows slim reader/writer lock, held exclusively.

use core::cell::UnsafeCell;
use core::ptr;

use super::sys;
use crate::pal::contract::RawLock;

#[repr(transparent)]
#[derive(Debug)]
pub(crate) struct Lock(UnsafeCell<sys::SRWLOCK>);

// SAFETY: an `SRWLOCK` is an opaque synchronization primitive safe to move
// across threads when unlocked and shared by reference across threads.
#[allow(clippy::non_send_fields_in_send_ty)]
unsafe impl Send for Lock {}
// SAFETY: the kernel synchronizes every access to the lock word.
unsafe impl Sync for Lock {}

// SAFETY: an `SRWLOCK` held exclusively provides mutual exclusion, and its
// operations neither set `errno` nor allocate.
unsafe impl RawLock for Lock {
    /// `SRWLOCK_INIT`.
    const INIT: Self = Self(UnsafeCell::new(sys::SRWLOCK {
        Ptr: ptr::null_mut(),
    }));

    #[inline]
    fn lock(&self) {
        // SAFETY: the word is a live `SRWLOCK`.
        unsafe { sys::AcquireSRWLockExclusive(self.0.get()) };
    }

    #[inline]
    fn try_lock(&self) -> bool {
        // SAFETY: the word is a live `SRWLOCK`.
        unsafe { sys::TryAcquireSRWLockExclusive(self.0.get()) != 0 }
    }

    #[inline]
    unsafe fn unlock(&self) {
        // SAFETY: the caller holds this `SRWLOCK` exclusively.
        unsafe { sys::ReleaseSRWLockExclusive(self.0.get()) };
    }
}
