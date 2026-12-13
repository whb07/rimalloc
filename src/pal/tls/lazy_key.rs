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
    const INITIALIZING: u64 = u64::MAX - 1;

    pub(super) const fn new() -> Self {
        Self {
            key: AtomicU64::new(Self::UNINIT),
        }
    }

    #[inline]
    pub(super) fn exists(&self) -> bool {
        self.key.load(Ordering::Acquire) < Self::INITIALIZING
    }

    #[inline]
    pub(super) fn get(&self) -> *mut c_void {
        let key = self.key.load(Ordering::Acquire);
        if key >= Self::INITIALIZING {
            return ptr::null_mut();
        }
        // SAFETY: `key` was created by `pthread_key_create` and remains valid.
        unsafe { sys::pthread_getspecific(key as sys::pthread_key_t) }
    }

    #[inline(never)]
    fn ensure_key(&self) -> Option<u64> {
        loop {
            let key = self.key.load(Ordering::Acquire);
            if key < Self::INITIALIZING {
                return Some(key);
            }
            if key == Self::UNINIT {
                if self
                    .key
                    .compare_exchange(
                        Self::UNINIT,
                        Self::INITIALIZING,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
                {
                    let mut created: sys::pthread_key_t = 0;
                    // SAFETY: `created` is writable; a `None` destructor keeps
                    // the slot readable during thread teardown.
                    let ok = unsafe { sys::pthread_key_create(&raw mut created, None) } == 0;
                    #[allow(clippy::unnecessary_cast)] // The key's width is the C library's.
                    let created = created as u64;
                    if ok && created < Self::INITIALIZING {
                        if self
                            .key
                            .compare_exchange(
                                Self::INITIALIZING,
                                created,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            )
                            .is_ok()
                        {
                            return Some(created);
                        }
                        // SAFETY: `delete()` raced with key creation; drop the
                        // unpublished key instead of overwriting a newer one.
                        let _ = unsafe { sys::pthread_key_delete(created as sys::pthread_key_t) };
                        continue;
                    }
                    let _ = self.key.compare_exchange(
                        Self::INITIALIZING,
                        Self::UNINIT,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    );
                    return None;
                }
                continue;
            }
            core::hint::spin_loop();
        }
    }

    #[inline]
    pub(super) fn set(&self, value: *mut c_void) {
        let key = self.key.load(Ordering::Acquire);
        let key = if key < Self::INITIALIZING {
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
        if key < Self::INITIALIZING {
            // SAFETY: `key` came from `pthread_key_create` and is deleted once.
            let _ = unsafe { sys::pthread_key_delete(key as sys::pthread_key_t) };
        }
    }
}
