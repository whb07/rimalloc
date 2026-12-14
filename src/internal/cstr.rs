//! C string and fixed-buffer formatting helpers.

#![allow(non_camel_case_types, non_upper_case_globals)]

use core::cmp::min;
use core::ffi::CStr;
use core::ffi::c_char;
use core::fmt;
use core::ptr;

#[inline(never)]
// `c_char` is `u8` on some targets, such as aarch64 Linux.
#[allow(clippy::unnecessary_cast)]
pub(crate) extern "C" fn _mi_toupper(c: c_char) -> c_char {
    let b = c as u8;
    if b.is_ascii_lowercase() {
        (b - b'a' + b'A') as c_char
    } else {
        c
    }
}

/// # Safety
///
/// `s` and `t`, when non-null, must point to readable C strings for at least
/// `n` bytes or until their first nul byte.
#[inline(never)]
#[allow(clippy::many_single_char_names)]
pub(crate) unsafe extern "C" fn _mi_strnicmp(s: *const c_char, t: *const c_char, n: usize) -> i32 {
    if s.is_null() || t.is_null() || n == 0 {
        return 0;
    }
    let mut i = 0usize;
    while i < n {
        let a = unsafe { *s.cast::<u8>().add(i) };
        let b = unsafe { *t.cast::<u8>().add(i) };
        if _mi_toupper(a as c_char) != _mi_toupper(b as c_char) {
            return (a as i32) - (b as i32);
        }
        if a == 0 || b == 0 {
            return 0;
        }
        i += 1;
    }
    0
}

/// # Safety
///
/// `dest` must be writable for `dest_size` bytes when non-null. `src`, when
/// non-null, must point to a readable nul-terminated C string.
#[inline(never)]
pub(crate) unsafe extern "C" fn _mi_strlcpy(
    dest: *mut c_char,
    src: *const c_char,
    dest_size: usize,
) {
    if dest.is_null() || src.is_null() || dest_size == 0 {
        return;
    }
    let src_bytes = unsafe { CStr::from_ptr(src) }.to_bytes();
    let n = min(src_bytes.len(), dest_size - 1);
    unsafe { ptr::copy_nonoverlapping(src_bytes.as_ptr(), dest.cast::<u8>(), n) };
    unsafe { *dest.cast::<u8>().add(n) = 0 };
}

/// # Safety
///
/// `s`, when non-null, must be readable for `max_len` bytes or until its first
/// nul byte.
#[inline(never)]
pub(crate) unsafe extern "C" fn _mi_strnlen(s: *const c_char, max_len: usize) -> usize {
    if s.is_null() {
        return 0;
    }
    let mut len = 0usize;
    while len < max_len && unsafe { *s.cast::<u8>().add(len) } != 0 {
        len += 1;
    }
    len
}

/// # Safety
///
/// `s` must point to a readable nul-terminated C string when non-null.
#[inline(never)]
pub(crate) unsafe extern "C" fn _mi_strlen(s: *const c_char) -> usize {
    unsafe { _mi_strnlen(s, usize::MAX) }
}

/// # Safety
///
/// `name` must point to a readable nul-terminated C string. `result` must be
/// writable for `result_size` bytes.
#[inline(never)]
pub(crate) unsafe extern "C" fn _mi_getenv(
    name: *const c_char,
    result: *mut c_char,
    result_size: usize,
) -> bool {
    if name.is_null() || result.is_null() || result_size < 64 {
        return false;
    }
    if !crate::pal::GETENV_DURING_PRELOAD && crate::allocator::init::_mi_preloading() {
        return false;
    }
    let name = unsafe { CStr::from_ptr(name) };
    let buf = unsafe { core::slice::from_raw_parts_mut(result.cast::<u8>(), result_size - 1) };
    match crate::pal::getenv(name, buf) {
        Some(len) => {
            // SAFETY: `len <= result_size - 1`, so `result + len` is in bounds.
            unsafe { *result.add(len) = 0 };
            true
        }
        None => false,
    }
}

pub(crate) fn mi_vsnprintf_args(buf: &mut [c_char], args: fmt::Arguments<'_>) -> i32 {
    if buf.is_empty() {
        return 0;
    }

    struct FixedBuffer {
        ptr: *mut u8,
        cap: usize,
        used: usize,
    }

    impl fmt::Write for FixedBuffer {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            let available = self.cap.saturating_sub(self.used);
            let n = min(s.len(), available);
            if n > 0 {
                unsafe {
                    ptr::copy_nonoverlapping(s.as_ptr(), self.ptr.add(self.used), n);
                }
                self.used += n;
            }
            Ok(())
        }
    }

    let mut out = FixedBuffer {
        ptr: buf.as_mut_ptr().cast::<u8>(),
        cap: buf.len() - 1,
        used: 0,
    };
    let _ = fmt::write(&mut out, args);

    // SAFETY: `out.ptr` came from `buf`, which remains exclusively borrowed,
    // and `out.used <= buf.len() - 1`.
    unsafe {
        *out.ptr.add(out.used) = 0;
    }
    out.used as i32
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::ptr;

    fn c_bytes(buf: &[c_char]) -> &[u8] {
        unsafe { CStr::from_ptr(buf.as_ptr()).to_bytes() }
    }

    #[test]
    fn string_helpers_handle_null_and_truncation() {
        let mut copied = [b'X' as c_char; 5];
        unsafe { _mi_strlcpy(copied.as_mut_ptr(), c"abcdef".as_ptr(), copied.len()) };
        assert_eq!(c_bytes(&copied), b"abcd");
        assert_eq!(copied[4], 0);

        let mut unchanged = [b'X' as c_char; 4];
        unsafe { _mi_strlcpy(unchanged.as_mut_ptr(), ptr::null(), unchanged.len()) };
        assert_eq!(unchanged, [b'X' as c_char; 4]);

        let bounded = [
            b'a' as c_char,
            b'b' as c_char,
            b'c' as c_char,
            0,
            b'z' as c_char,
        ];
        unsafe {
            assert_eq!(_mi_strnlen(bounded.as_ptr(), 2), 2);
            assert_eq!(_mi_strnlen(bounded.as_ptr(), bounded.len()), 3);
            assert_eq!(_mi_strlen(bounded.as_ptr()), 3);
            assert_eq!(_mi_strnlen(ptr::null(), bounded.len()), 0);
        }
    }

    #[test]
    fn fixed_buffer_formatting_truncates_and_always_terminates() {
        let mut truncated = [b'X' as c_char; 5];
        let written = mi_vsnprintf_args(&mut truncated, format_args!("abcdef"));
        assert_eq!(written, 4);
        assert_eq!(c_bytes(&truncated), b"abcd");
        assert_eq!(truncated[4], 0);

        let mut one_byte = [b'X' as c_char; 1];
        let written = mi_vsnprintf_args(&mut one_byte, format_args!("abcdef"));
        assert_eq!(written, 0);
        assert_eq!(one_byte[0], 0);

        let written = mi_vsnprintf_args(&mut [], format_args!("ignored"));
        assert_eq!(written, 0);
    }
}
