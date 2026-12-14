//! Atomic helpers for the page `xthread_id` tagged owner word.
//!
//! This module owns the page thread-id word protocol: relaxed flag updates,
//! owner stores, and release CAS transitions over `PageThreadId`.

use core::sync::atomic::{AtomicUsize, Ordering};

use crate::types::{PageFlags, PageOwnerId, PageThreadId};

#[repr(transparent)]
pub(crate) struct AtomicPageThreadId(AtomicUsize);

impl AtomicPageThreadId {
    #[inline(always)]
    pub(crate) const fn new(raw: usize) -> Self {
        Self(AtomicUsize::new(raw))
    }

    /// Load the page's tagged thread-id word (thread id + flag bits) as a typed
    /// `PageThreadId`.
    #[inline(always)]
    pub(crate) fn load(&self) -> PageThreadId {
        PageThreadId::new(self.0.load(Ordering::Relaxed))
    }

    /// Store a raw tagged thread-id word with relaxed ordering (used in tests).
    #[cfg(test)]
    #[inline(always)]
    pub(crate) fn store_raw(&self, raw: usize) {
        self.0.store(raw, Ordering::Relaxed);
    }

    /// Set or clear the given flag bits in the page's `xthread_id` field using a
    /// relaxed `fetch_or` / `fetch_and`. Returns the previous `PageThreadId`.
    ///
    /// Mirrors `mi_page_flags_set`: a single relaxed atomic RMW on `xthread_id`.
    #[inline(always)]
    pub(crate) fn set_flags(&self, flags: PageFlags, set: bool) -> PageThreadId {
        let old = if set {
            self.0.fetch_or(flags.bits(), Ordering::Relaxed)
        } else {
            self.0.fetch_and(!flags.bits(), Ordering::Relaxed)
        };
        PageThreadId::new(old)
    }

    /// Update the owner encoding of `xthread_id` while atomically preserving
    /// any concurrently updated flag bits (such as `HAS_INTERIOR_POINTERS`).
    #[inline(always)]
    pub(crate) fn store_owner(&self, owner: PageOwnerId) {
        let mut raw_current = self.0.load(Ordering::Relaxed);
        loop {
            // `with_owner` preserves the existing flag bits from the observed
            // word; retrying on mismatch avoids clobbering concurrent `set_flags`
            // read-modify-writes.
            let new = PageThreadId::new(raw_current).with_owner(owner);
            match self.0.compare_exchange_weak(
                raw_current,
                new.raw(),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => raw_current = actual,
            }
        }
    }

    /// Release-CAS the page's tagged thread id from `expected` to `new`.
    /// On failure, updates `expected` with the observed typed value.
    #[inline(always)]
    pub(crate) fn compare_exchange_owner(
        &self,
        expected: &mut PageThreadId,
        new: PageThreadId,
    ) -> bool {
        match self.0.compare_exchange_weak(
            expected.raw(),
            new.raw(),
            Ordering::Release,
            Ordering::Relaxed,
        ) {
            Ok(_) => true,
            Err(observed) => {
                *expected = PageThreadId::new(observed);
                false
            }
        }
    }
}
