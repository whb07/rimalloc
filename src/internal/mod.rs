//! Low-level internal utilities: synchronization primitives, bitmaps, PRNG,
//! stack-formatted strings, assertions, and alignment math.

pub(crate) mod atomic;
pub(crate) mod bitmap;
pub(crate) mod intrusive;
pub(crate) mod random;
pub(crate) mod stack_str;

use core::mem::size_of;

pub const DEBUG_MODE: bool = cfg!(debug_assertions);
pub const SECURE_MODE: bool = cfg!(feature = "secure");
// Valgrind takes precedence when both tracking features are enabled.
pub const TRACK_VALGRIND: bool = cfg!(feature = "track-valgrind");
pub const TRACK_ASAN: bool = cfg!(all(feature = "track-asan", not(feature = "track-valgrind")));
pub const TRACK_ENABLED: bool = TRACK_VALGRIND || TRACK_ASAN;
// At most one tracking tool is active (checked by the all-features build).
const _: () = assert!(!(TRACK_VALGRIND && TRACK_ASAN));
pub const GUARDED_MODE: bool = cfg!(feature = "guarded");

#[cold]
pub(crate) fn assert_fail_impl(assertion: &str, fname: &str, line: u32) -> ! {
    crate::allocator::options::assert_fail(assertion, fname, line, None)
}

macro_rules! alloc_debug_assert {
    ($expr:expr $(,)?) => {{
        if cfg!(debug_assertions) && !$expr {
            $crate::internal::assert_fail_impl(stringify!($expr), file!(), line!())
        }
    }};
    ($expr:expr, $msg:literal $(,)?) => {{
        if cfg!(debug_assertions) && !$expr {
            $crate::internal::assert_fail_impl(
                concat!(stringify!($expr), ": ", $msg),
                file!(),
                line!(),
            )
        }
    }};
}
pub(crate) use alloc_debug_assert;

#[inline]
pub(crate) const fn align_up(sz: usize, alignment: usize) -> usize {
    if alignment == 0 {
        sz
    } else if alignment.is_power_of_two() {
        let mask = alignment - 1;
        (sz + mask) & !mask
    } else {
        sz.next_multiple_of(alignment)
    }
}

#[inline]
pub(crate) const fn align_down(sz: usize, alignment: usize) -> usize {
    if alignment == 0 {
        sz
    } else if alignment.is_power_of_two() {
        sz & !(alignment - 1)
    } else {
        (sz / alignment) * alignment
    }
}

/// # Safety
/// `p..p + size` must be valid for reads.
#[inline]
pub(crate) unsafe fn mem_is_zero(p: *const u8, size: usize) -> bool {
    if size == 0 {
        return true;
    }
    unsafe { core::slice::from_raw_parts(p, size) }
        .iter()
        .all(|&b| b == 0)
}

#[inline]
pub(crate) const fn words_for_bytes(size: usize) -> usize {
    size.div_ceil(size_of::<usize>())
}
