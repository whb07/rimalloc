//! Zero-cost `NonNull` pointer-wrapper macro and shared address primitives.
//!
//! Domain-specific pointer wrappers (`PagePtr`, `BlockPtr`, `ArenaPtr`,
//! `HeapPtr`, `ThreadHeapPtr`, `TldPtr`, `SubprocPtr`, `PageQueuePtr`) live
//! alongside their owning structs and are defined with [`define_ptr_wrapper!`].
//! None of them implement `Deref` or `DerefMut`.

use core::ptr::NonNull;

macro_rules! define_ptr_wrapper {
    (@cap $name:ident, $raw_type:ty, new_unchecked) => {
        impl $name {
            /// # Safety
            /// `ptr` must be non-null. This constructor does not establish
            /// pointee validity, initialization, liveness, or ownership.
            #[inline(always)]
            pub(crate) unsafe fn new_unchecked(ptr: *mut $raw_type) -> Self {
                // SAFETY: the caller proves `ptr` is non-null; constructing the
                // wrapper neither dereferences it nor creates a reference.
                Self(unsafe { core::ptr::NonNull::new_unchecked(ptr) })
            }
        }
    };
    (@cap $name:ident, $raw_type:ty, new) => {
        impl $name {
            #[inline(always)]
            pub(crate) fn new(ptr: *mut $raw_type) -> Option<Self> {
                core::ptr::NonNull::new(ptr).map(Self)
            }
        }
    };
    (@cap $name:ident, $raw_type:ty, from_non_null) => {
        impl $name {
            #[inline(always)]
            pub(crate) const fn from_non_null(ptr: core::ptr::NonNull<$raw_type>) -> Self {
                Self(ptr)
            }
        }
    };
    (@cap $name:ident, $raw_type:ty, as_non_null) => {
        impl $name {
            #[inline(always)]
            pub(crate) const fn as_non_null(self) -> core::ptr::NonNull<$raw_type> {
                self.0
            }
        }
    };
    ($name:ident, $raw_type:ty, $doc:expr $(, $cap:ident)* $(,)?) => {
        #[doc = $doc]
        #[repr(transparent)]
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
        pub(crate) struct $name(core::ptr::NonNull<$raw_type>);

        impl $name {
            #[inline(always)]
            pub(crate) fn as_ptr(self) -> *mut $raw_type {
                self.0.as_ptr()
            }
        }

        $(crate::allocator::ptr::define_ptr_wrapper!(@cap $name, $raw_type, $cap);)*
    };
}
pub(crate) use define_ptr_wrapper;

#[inline(always)]
pub(crate) fn ptr_is_aligned<T>(ptr: *const T, alignment: usize) -> bool {
    alignment == 0 || ptr.addr().is_multiple_of(alignment)
}

#[inline(always)]
pub(crate) fn ptr_align_up<T>(ptr: *const T, alignment: usize) -> *mut T {
    ptr.map_addr(|addr| crate::internal::align_up(addr, alignment))
        .cast_mut()
}

#[inline(always)]
pub(crate) fn ptr_align_down<T>(ptr: *const T, alignment: usize) -> *mut T {
    ptr.map_addr(|addr| crate::internal::align_down(addr, alignment))
        .cast_mut()
}

define_ptr_wrapper!(
    UserPtr,
    u8,
    "Non-null pointer returned to/from user",
    new_unchecked,
    as_non_null
);
define_ptr_wrapper!(
    SliceStart,
    u8,
    "Aligned arena slice start",
    new_unchecked,
    as_non_null
);
define_ptr_wrapper!(
    OsMemPtr,
    u8,
    "OS allocation base",
    new,
    from_non_null,
    as_non_null
);

const _: () = {
    assert!(core::mem::size_of::<UserPtr>() == core::mem::size_of::<NonNull<u8>>());
};
