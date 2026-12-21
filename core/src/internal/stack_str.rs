//! Fixed-capacity stack-allocated UTF-8 string formatter.
//!
//! Used by diagnostics and stats rendering so formatting never allocates and
//! never needs raw `c_char` buffers or `unsafe`.

use core::fmt;

/// A bounded stack-allocated UTF-8 string buffer that truncates cleanly on
/// character boundaries and implements [`core::fmt::Write`].
#[derive(Clone, Debug)]
pub struct StackStr<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> Default for StackStr<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> StackStr<N> {
    #[inline]
    pub const fn new() -> Self {
        Self {
            buf: [0; N],
            len: 0,
        }
    }

    #[inline]
    pub fn format(args: fmt::Arguments<'_>) -> Self {
        let mut s = Self::new();
        let _ = fmt::write(&mut s, args);
        s
    }

    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(self.as_bytes()).unwrap_or("")
    }
}

impl<const N: usize> fmt::Write for StackStr<N> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if s.is_empty() {
            return Ok(());
        }
        let remaining = N.saturating_sub(self.len);
        let n = s.floor_char_boundary(remaining.min(s.len()));
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        if n < s.len() { Err(fmt::Error) } else { Ok(()) }
    }
}

#[cfg(test)]
mod tests {
    use super::StackStr;

    #[test]
    fn truncates_cleanly_on_capacity_and_utf8_boundaries() {
        let s = StackStr::<4>::format(format_args!("abcdef"));
        assert_eq!(s.as_str(), "abcd");
        assert_eq!(s.as_bytes(), b"abcd");

        let zero = StackStr::<0>::format(format_args!("ignored"));
        assert_eq!(zero.as_str(), "");

        // 3-byte UTF-8 character (`€`) must not split mid-sequence.
        let utf8 = StackStr::<4>::format(format_args!("a€b"));
        assert_eq!(utf8.as_str(), "a€");
        let utf8_trunc = StackStr::<3>::format(format_args!("a€b"));
        assert_eq!(utf8_trunc.as_str(), "a");
        // Separate format segments after a truncated multibyte char must stop
        // rather than silently dropping the middle character and appending "b".
        let utf8_split = StackStr::<3>::format(format_args!("a{}b", "€"));
        assert_eq!(utf8_split.as_str(), "a");
    }
}
