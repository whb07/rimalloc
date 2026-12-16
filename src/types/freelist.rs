//! DT-5: ThreadFreeWord domain types.

use core::ptr;

use super::constants::Block;
use super::ptr::BlockPtr;
use crate::internal::alloc_debug_assert;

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
pub(crate) struct ThreadFreeWord(*mut Block);

impl ThreadFreeWord {
    pub(crate) const OWNED_BIT: usize = 1;

    /// Rebuild a packed thread-free word from raw atomic pointer storage.
    #[inline(always)]
    pub(crate) const fn from_raw(raw: *mut Block) -> Self {
        Self(raw)
    }

    #[cfg(all(test, not(miri)))]
    #[inline(always)]
    pub(crate) const fn from_raw_addr(raw: usize) -> Self {
        Self(ptr::without_provenance_mut(raw))
    }

    #[inline(always)]
    pub(crate) const fn raw(self) -> *mut Block {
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
    pub(crate) fn head_raw(self) -> *mut Block {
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
    pub(crate) const fn owned_empty() -> Self {
        Self(ptr::without_provenance_mut(Self::OWNED_BIT))
    }

    #[inline(always)]
    pub(crate) fn from_parts(head: Option<BlockPtr>, owned: ThreadFreeOwner) -> Self {
        let base = match head {
            Some(ptr) => {
                alloc_debug_assert!((ptr.as_ptr().addr() & Self::OWNED_BIT) == 0);
                ptr.as_ptr()
            }
            None => ptr::null_mut(),
        };
        // The bit is clear in `base`, so setting it is an add, which stays one
        // instruction whichever pointer `base` takes its provenance from.
        let packed = match owned {
            ThreadFreeOwner::Owned => base.wrapping_byte_add(Self::OWNED_BIT),
            ThreadFreeOwner::Unowned => base,
        };
        Self(packed)
    }
}

#[cfg(test)]
mod tests;
