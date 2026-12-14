//! Low-level internal utilities: synchronization primitives, bitmaps, PRNG,
//! stack-formatted strings, assertions, and alignment math.

#![allow(non_camel_case_types, non_snake_case, non_upper_case_globals)]

pub(crate) mod atomic;
pub(crate) mod bitmap;
#[cfg(feature = "guarded")]
pub(crate) mod guarded;
pub(crate) mod random;
pub(crate) mod stack_str;

use core::ffi::{c_char, c_void};
use core::mem::size_of;
use core::ptr;

pub const MI_DEBUG: usize = if cfg!(debug_assertions) { 2 } else { 0 };
pub const MI_SECURE: usize = if cfg!(feature = "secure") { 4 } else { 0 };
pub const MI_TRACK_ENABLED: usize = crate::allocator::tracking::MI_TRACK_ENABLED;
pub const MI_GUARDED: usize = if cfg!(feature = "guarded") { 1 } else { 0 };
pub const MI_PAGE_META_IS_SEPARATED: usize = 1;

#[cold]
pub(crate) fn _mi_rust_assert_fail(assertion: *const c_char, fname: *const c_char, line: u32) -> ! {
    unsafe { crate::allocator::options::_mi_assert_fail(assertion, fname, line, ptr::null()) }
}

macro_rules! mi_debug_assert {
    ($expr:expr $(,)?) => {{
        if cfg!(debug_assertions) && !$expr {
            $crate::internal::_mi_rust_assert_fail(
                concat!(stringify!($expr), "\0").as_ptr().cast(),
                concat!(file!(), "\0").as_ptr().cast(),
                line!(),
            )
        }
    }};
    ($expr:expr, $msg:literal $(,)?) => {{
        if cfg!(debug_assertions) && !$expr {
            $crate::internal::_mi_rust_assert_fail(
                concat!(stringify!($expr), ": ", $msg, "\0").as_ptr().cast(),
                concat!(file!(), "\0").as_ptr().cast(),
                line!(),
            )
        }
    }};
}
pub(crate) use mi_debug_assert;

macro_rules! mi_debug_assert_eq {
    ($left:expr, $right:expr $(,)?) => {{
        if cfg!(debug_assertions) {
            let left = &$left;
            let right = &$right;
            if !(*left == *right) {
                $crate::internal::_mi_rust_assert_fail(
                    concat!(stringify!($left), " == ", stringify!($right), "\0")
                        .as_ptr()
                        .cast(),
                    concat!(file!(), "\0").as_ptr().cast(),
                    line!(),
                )
            }
        }
    }};
    ($left:expr, $right:expr, $msg:literal $(,)?) => {{
        if cfg!(debug_assertions) {
            let left = &$left;
            let right = &$right;
            if !(*left == *right) {
                $crate::internal::_mi_rust_assert_fail(
                    concat!(
                        stringify!($left),
                        " == ",
                        stringify!($right),
                        ": ",
                        $msg,
                        "\0"
                    )
                    .as_ptr()
                    .cast(),
                    concat!(file!(), "\0").as_ptr().cast(),
                    line!(),
                )
            }
        }
    }};
}
pub(crate) use mi_debug_assert_eq;

pub(crate) use mi_debug_assert as mi_assert;
pub(crate) use mi_debug_assert as mi_assert_internal;

#[inline]
pub fn _mi_is_aligned(p: *const c_void, alignment: usize) -> bool {
    crate::core_types::ptr_is_aligned(p, alignment)
}

#[inline]
pub const fn _mi_align_up(sz: usize, alignment: usize) -> usize {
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
pub const fn _mi_align_down(sz: usize, alignment: usize) -> usize {
    let mask = alignment.wrapping_sub(1);
    if alignment != 0 && (alignment & mask) == 0 {
        sz & !mask
    } else if alignment == 0 {
        sz
    } else {
        (sz / alignment) * alignment
    }
}

#[inline]
pub fn _mi_align_up_ptr(p: *const c_void, alignment: usize) -> *mut c_void {
    crate::core_types::ptr_align_up(p, alignment)
}

#[inline]
pub fn _mi_align_down_ptr(p: *const c_void, alignment: usize) -> *mut c_void {
    crate::core_types::ptr_align_down(p, alignment)
}

/// # Safety
/// `p..p + size` must be valid for reads.
#[inline]
pub unsafe fn mi_mem_is_zero(p: *const c_void, size: usize) -> bool {
    if size == 0 {
        return true;
    }
    unsafe { core::slice::from_raw_parts(p.cast::<u8>(), size) }
        .iter()
        .all(|&b| b == 0)
}

#[inline]
pub const fn _mi_wsize_from_size(size: usize) -> usize {
    size.div_ceil(size_of::<usize>())
}
