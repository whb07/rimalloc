//! C `vsnprintf` forwarding for the C ABI surface.

// Retained upstream entry point; Rust code formats through `core::fmt`.
#![allow(dead_code)]

use core::ffi::{c_char, c_int, c_void};

#[cfg(unix)]
unsafe extern "C" {
    fn vsnprintf(buf: *mut c_char, bufsize: usize, fmt: *const c_char, args: *mut c_void) -> c_int;
}

/// # Safety
///
/// `buf` must be writable for `bufsize` bytes. `fmt` must point to a readable
/// nul-terminated C format string, and `args` must be a valid varargs object
/// for that format on platforms that forward to C `vsnprintf`.
#[cfg(unix)]
#[inline(never)]
pub(crate) unsafe extern "C" fn _mi_vsnprintf(
    buf: *mut c_char,
    bufsize: usize,
    fmt: *const c_char,
    args: *mut c_void,
) -> c_int {
    if buf.is_null() || bufsize == 0 || fmt.is_null() {
        return 0;
    }
    unsafe {
        *buf.cast::<u8>().add(bufsize - 1) = 0;
    }
    let written = unsafe { vsnprintf(buf, bufsize, fmt, args) };
    unsafe {
        *buf.cast::<u8>().add(bufsize - 1) = 0;
    }
    written
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use core::ptr;

    #[test]
    fn vsnprintf_rejects_a_null_buffer() {
        // SAFETY: a null output buffer is an explicitly supported raw-boundary
        // case and returns before either the format or varargs pointers are read.
        let written =
            unsafe { _mi_vsnprintf(ptr::null_mut(), 8, c"ignored".as_ptr(), ptr::null_mut()) };
        assert_eq!(written, 0);
    }
}
