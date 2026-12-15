//! A `pthread` key created on first use.

use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::{AtomicU64, Ordering};

use super::super::sys;

/// A `pthread` key created lock-free on the first non-null `set`.
///
/// `pthread_getspecific` and `pthread_setspecific` index the fixed TSD array
/// directly, so they are safe on every thread at any point of its life.
pub(super) struct LazyKey {
    key: AtomicU64,
}

impl LazyKey {
    const UNINIT: u64 = u64::MAX;

    pub(super) const fn new() -> Self {
        Self {
            key: AtomicU64::new(Self::UNINIT),
        }
    }

    #[inline]
    pub(super) fn exists(&self) -> bool {
        self.key.load(Ordering::Acquire) != Self::UNINIT
    }

    #[inline]
    pub(super) fn get(&self) -> *mut c_void {
        let key = self.key.load(Ordering::Acquire);
        if key == Self::UNINIT {
            return ptr::null_mut();
        }
        // SAFETY: `key` was created by `pthread_key_create` and remains valid.
        unsafe { sys::pthread_getspecific(key as sys::pthread_key_t) }
    }

    #[inline(never)]
    fn ensure_key(&self) -> Option<u64> {
        let existing = self.key.load(Ordering::Acquire);
        if existing != Self::UNINIT {
            return Some(existing);
        }

        let mut created: sys::pthread_key_t = 0;
        // SAFETY: `created` is writable; a `None` destructor keeps the slot
        // readable during thread teardown. Creating speculatively and racing
        // on CAS avoids holding a spin state across a concurrent `fork()`.
        if unsafe { sys::pthread_key_create(&raw mut created, None) } != 0 {
            return None;
        }
        let encoded = super::super::posix::encode_pthread_key(created);
        if encoded == Self::UNINIT {
            // SAFETY: `created` was just allocated above and is unpublished.
            let _ = unsafe { sys::pthread_key_delete(created) };
            return None;
        }
        match self
            .key
            .compare_exchange(Self::UNINIT, encoded, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => Some(encoded),
            Err(winner) => {
                // SAFETY: another thread published `winner` first; discard our
                // unpublished key.
                let _ = unsafe { sys::pthread_key_delete(created) };
                (winner != Self::UNINIT).then_some(winner)
            }
        }
    }

    #[inline]
    pub(super) fn set(&self, value: *mut c_void) {
        let key = self.key.load(Ordering::Acquire);
        let key = if key != Self::UNINIT {
            key
        } else if value.is_null() {
            return;
        } else {
            let Some(created) = self.ensure_key() else {
                return;
            };
            created
        };
        // SAFETY: `key` is a valid pthread key created by `ensure_key`.
        let _ = unsafe { sys::pthread_setspecific(key as sys::pthread_key_t, value) };
    }

    /// Releases the underlying `pthread` key at process/library teardown.
    pub(super) fn delete(&self) {
        let key = self.key.swap(Self::UNINIT, Ordering::AcqRel);
        if key != Self::UNINIT {
            // SAFETY: `key` came from `pthread_key_create` and is deleted once.
            let _ = unsafe { sys::pthread_key_delete(key as sys::pthread_key_t) };
        }
    }
}
