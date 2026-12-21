//! A Windows slim reader/writer lock, held exclusively, stored inside [`LockWord`].

use super::sys;
use crate::pal::contract::{LockWord, RawLock};

const _: () = {
    assert!(core::mem::size_of::<sys::SRWLOCK>() <= core::mem::size_of::<LockWord>());
    assert!(core::mem::align_of::<sys::SRWLOCK>() <= core::mem::align_of::<LockWord>());
};

/// Stateless Windows `SRWLOCK` operating on [`LockWord`].
pub(crate) struct Lock;

// SAFETY: an `SRWLOCK` held exclusively in the zero-initialized 8-byte
// `LockWord` provides mutual exclusion, and its operations neither set
// `LastError` nor allocate.
unsafe impl RawLock for Lock {
    #[inline]
    fn lock(word: &LockWord) {
        // SAFETY: `word` is 8-byte aligned and zero-initialized (`SRWLOCK_INIT`).
        unsafe { sys::AcquireSRWLockExclusive(word.as_mut_ptr().cast::<sys::SRWLOCK>()) };
    }

    #[inline]
    fn try_lock(word: &LockWord) -> bool {
        // SAFETY: `word` is 8-byte aligned and zero-initialized (`SRWLOCK_INIT`).
        unsafe { sys::TryAcquireSRWLockExclusive(word.as_mut_ptr().cast::<sys::SRWLOCK>()) != 0 }
    }

    #[inline]
    unsafe fn unlock(word: &LockWord) {
        // SAFETY: the caller holds this `SRWLOCK` exclusively.
        unsafe { sys::ReleaseSRWLockExclusive(word.as_mut_ptr().cast::<sys::SRWLOCK>()) };
    }
}
