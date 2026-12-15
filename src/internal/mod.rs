//! Low-level internal utilities: synchronization primitives, bitmaps, PRNG,
//! stack-formatted strings, assertions, and alignment math.

pub(crate) mod atomic;
pub(crate) mod bitmap;
#[cfg(feature = "guarded")]
pub(crate) mod guarded;
pub(crate) mod intrusive;
pub(crate) mod random;
pub(crate) mod stack_str;

use core::ffi::c_void;
use core::mem::size_of;

pub const DEBUG_MODE: bool = cfg!(debug_assertions);
pub const SECURE_MODE: bool = cfg!(feature = "secure");
pub const TRACK_ENABLED: bool = crate::allocator::tracking::TRACK_ENABLED;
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
    let mask = alignment.wrapping_sub(1);
    if alignment != 0 && (alignment & mask) == 0 {
        (sz + mask) & !mask
    } else if alignment == 0 {
        sz
    } else {
        ((sz + mask) / alignment) * alignment
    }
}

#[inline]
pub(crate) const fn align_down(sz: usize, alignment: usize) -> usize {
    let mask = alignment.wrapping_sub(1);
    if alignment != 0 && (alignment & mask) == 0 {
        sz & !mask
    } else if alignment == 0 {
        sz
    } else {
        (sz / alignment) * alignment
    }
}

/// # Safety
/// `p..p + size` must be valid for reads.
#[inline]
pub(crate) unsafe fn mem_is_zero(p: *const c_void, size: usize) -> bool {
    if size == 0 {
        return true;
    }
    unsafe { core::slice::from_raw_parts(p.cast::<u8>(), size) }
        .iter()
        .all(|&b| b == 0)
}

#[inline]
pub(crate) const fn words_for_bytes(size: usize) -> usize {
    size.div_ceil(size_of::<usize>())
}
