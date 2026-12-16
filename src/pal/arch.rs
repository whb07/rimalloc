//! Architecture-specific fast paths: `faststrings` SIMD copy/fill on supported
//! targets and RIP-relative access to ELF statics on Linux x86-64.

/// True on targets where `faststrings` dispatches to a native straight-assembly
/// SIMD backend rather than its volatile byte-by-byte portable fallback.
const USE_FASTSTRINGS: bool = cfg!(all(
    not(miri),
    not(rimalloc_sanitizer_runtime),
    target_endian = "little",
    target_pointer_width = "64",
    any(
        all(target_arch = "aarch64", target_feature = "neon"),
        all(
            target_arch = "x86_64",
            target_feature = "sse2",
            not(windows)
        )
    )
));

/// Copies `n` bytes from `src` to `dst`.
///
/// Uses `faststrings`'s native SIMD assembly on supported targets (`x86_64`
/// SysV with SSE2 and `aarch64` with NEON, outside Miri and sanitizer
/// runtimes) and `core::ptr::copy_nonoverlapping` elsewhere.
///
/// # Safety
/// For `n > 0`, `src` must point to `n` initialized readable bytes and `dst` to
/// `n` writable bytes; the regions must be disjoint. No alignment is required.
/// For `n == 0`, neither pointer is accessed and each may be null or dangling.
#[inline]
pub(crate) unsafe fn memcpy_fast(dst: *mut u8, src: *const u8, n: usize) {
    if USE_FASTSTRINGS {
        // SAFETY: forwarded from this function's contract; `faststrings::memcpy`
        // does not dereference either pointer when `n == 0`.
        unsafe {
            let _ = faststrings::memcpy(dst, src, n);
        }
    } else if n != 0 {
        // SAFETY: for `n > 0`, the caller provides the initialized source and
        // disjoint writable destination ranges required by `copy_nonoverlapping`.
        unsafe { core::ptr::copy_nonoverlapping(src, dst, n) };
    }
}

/// Fills `n` bytes starting at `dst` with `val`.
///
/// Uses `faststrings`'s native SIMD assembly on supported targets (`x86_64`
/// SysV with SSE2 and `aarch64` with NEON, outside Miri and sanitizer
/// runtimes) and `core::ptr::write_bytes` elsewhere.
///
/// # Safety
/// For `n > 0`, `dst..dst + n` must be valid for writes. For `n == 0`, `dst` is
/// not accessed and may be null or dangling.
#[inline]
pub(crate) unsafe fn memset_fast(dst: *mut u8, val: u8, n: usize) {
    if USE_FASTSTRINGS {
        // SAFETY: forwarded from this function's contract; `faststrings::memset`
        // does not dereference `dst` when `n == 0`.
        unsafe {
            let _ = faststrings::memset(dst, i32::from(val), n);
        }
    } else if n != 0 {
        // SAFETY: for `n > 0`, the caller provides `n` writable bytes at `dst`.
        unsafe { core::ptr::write_bytes(dst, val, n) };
    }
}

/// The address of an unmangled `static` given hidden visibility, as a
/// `*mut u8`. On Linux x86-64 ELF this is one RIP-relative `lea`, where the
/// compiler would load the address from the GOT.
#[cfg(all(target_arch = "x86_64", target_os = "linux", not(miri)))]
macro_rules! static_addr {
    ($static:path) => {{
        let address: *mut u8;
        // SAFETY: a RIP-relative address calculation that accesses no memory.
        unsafe {
            core::arch::asm!(
                "lea {address}, [rip + {symbol}]",
                address = lateout(reg) address,
                symbol = sym $static,
                options(nomem, nostack, preserves_flags)
            );
        }
        address
    }};
}
#[cfg(not(all(target_arch = "x86_64", target_os = "linux", not(miri))))]
macro_rules! static_addr {
    ($static:path) => {
        core::ptr::addr_of!($static).cast::<u8>().cast_mut()
    };
}
pub(crate) use static_addr;
