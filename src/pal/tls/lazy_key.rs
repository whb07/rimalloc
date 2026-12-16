//! A `pthread` key created on first use.

use core::ffi::c_void;
use core::ptr;

use super::super::posix::PthreadKey;
use super::super::sys;

/// A `pthread` key created lock-free on the first non-null `set`.
///
/// `pthread_getspecific` and `pthread_setspecific` index the fixed TSD array
/// directly, so they are safe on every thread at any point of its life.
pub(super) struct LazyKey(PthreadKey);

impl LazyKey {
    pub(super) const fn new() -> Self {
        Self(PthreadKey::uninit())
    }

    #[inline]
    pub(super) fn exists(&self) -> bool {
        self.0.load().is_some()
    }

    #[inline]
    pub(super) fn get(&self) -> *mut u8 {
        let Some(key) = self.0.load() else {
            return ptr::null_mut();
        };
        // SAFETY: `key` was created by `pthread_key_create` and remains valid.
        unsafe { sys::pthread_getspecific(key) }.cast()
    }

    #[inline]
    pub(super) fn set(&self, value: *mut u8) {
        let key = if let Some(key) = self.0.load() {
            key
        } else if value.is_null() {
            return;
        } else {
            let Some(created) = self.0.create_with(None) else {
                return;
            };
            created
        };
        // SAFETY: `key` is a valid pthread key created by `PthreadKey::create_with`.
        let _ = unsafe { sys::pthread_setspecific(key, value.cast::<c_void>()) };
    }

    /// Releases the underlying `pthread` key at process/library teardown.
    pub(super) fn delete(&self) {
        self.0.delete();
    }
}
