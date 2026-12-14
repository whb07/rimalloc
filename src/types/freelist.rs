//! DT-5: ThreadFreeWord domain types.

use core::ptr;

use super::constants::mi_block_t;
use super::ptr::BlockPtr;

/// Represents ownership state of a thread-free word.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ThreadFreeOwner {
    Owned,
    Unowned,
}

/// Represents the `xthread_free` atomic field.
/// Packs an aligned block pointer and an ownership bit while preserving strict
/// pointer provenance through `map_addr`.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct ThreadFreeWord(*mut mi_block_t);

impl ThreadFreeWord {
    pub(crate) const OWNED_BIT: usize = 1;

    /// Rebuild a packed thread-free word from raw atomic pointer storage.
    #[inline(always)]
    pub(crate) const fn from_raw(raw: *mut mi_block_t) -> Self {
        Self(raw)
    }

    #[cfg(all(test, not(miri)))]
    #[inline(always)]
    pub(crate) const fn from_raw_addr(raw: usize) -> Self {
        Self(ptr::without_provenance_mut(raw))
    }

    #[inline(always)]
    pub(crate) const fn raw(self) -> *mut mi_block_t {
        self.0
    }

    #[cfg(test)]
    #[inline(always)]
    pub(crate) fn raw_addr(self) -> usize {
        self.0.addr()
    }

    /// Return the nullable raw block head stored in the thread-free word,
    /// preserving the head's original provenance.
    #[inline(always)]
    pub(crate) fn head_raw(self) -> *mut mi_block_t {
        self.0.map_addr(|a| a & !Self::OWNED_BIT)
    }

    #[inline(always)]
    pub(crate) fn head(self) -> Option<BlockPtr> {
        BlockPtr::new(self.head_raw())
    }

    #[inline(always)]
    pub(crate) fn is_owned(self) -> bool {
        (self.0.addr() & Self::OWNED_BIT) != 0
    }

    #[inline(always)]
    pub(crate) fn with_owner(self, owned: ThreadFreeOwner) -> Self {
        let bit = match owned {
            ThreadFreeOwner::Owned => Self::OWNED_BIT,
            ThreadFreeOwner::Unowned => 0,
        };
        Self(self.0.map_addr(|a| (a & !Self::OWNED_BIT) | bit))
    }

    #[inline(always)]
    pub(crate) fn without_head(self) -> Self {
        Self(ptr::without_provenance_mut(self.0.addr() & Self::OWNED_BIT))
    }

    #[inline(always)]
    pub(crate) fn from_parts(head: Option<BlockPtr>, owned: ThreadFreeOwner) -> Self {
        let base = match head {
            Some(ptr) => {
                crate::internal::mi_assert_internal!((ptr.as_ptr().addr() & Self::OWNED_BIT) == 0);
                ptr.as_ptr()
            }
            None => ptr::null_mut(),
        };
        let packed = match owned {
            ThreadFreeOwner::Owned => base.map_addr(|a| a | Self::OWNED_BIT),
            ThreadFreeOwner::Unowned => base,
        };
        Self(packed)
    }
}

#[cfg(test)]
mod tests;
