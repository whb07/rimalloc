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
/// runtimes) and `core::ptr::write_bytes` elsewhere. Zero fills of
/// [`zva::MIN`] bytes or more on hosted `aarch64` use `DC ZVA` (see [`zva`]).
///
/// # Safety
/// For `n > 0`, `dst..dst + n` must be valid for writes. For `n == 0`, `dst` is
/// not accessed and may be null or dangling.
#[inline]
pub(crate) unsafe fn memset_fast(dst: *mut u8, val: u8, n: usize) {
    #[cfg(all(
        target_arch = "aarch64",
        not(target_os = "none"),
        not(miri),
        not(rimalloc_sanitizer_runtime)
    ))]
    if val == 0 {
        // One call site either way, so that an inlined zeroing keeps
        // `rimalloc_zalloc` frameless; short fills still go straight to
        // `faststrings`.
        let zero: unsafe fn(*mut u8, usize) = if n >= zva::MIN {
            zva::zero
        } else {
            zva::zero_short
        };
        // SAFETY: forwarded from this function's contract.
        unsafe { zero(dst, n) };
        return;
    }
    // SAFETY: forwarded from this function's contract.
    unsafe { fill(dst, val, n) };
}

/// [`memset_fast`] without the `DC ZVA` path.
///
/// # Safety
/// As for [`memset_fast`].
#[inline(always)]
unsafe fn fill(dst: *mut u8, val: u8, n: usize) {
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

/// Zeroing with `DC ZVA`, which zeroes a whole cache-line-sized block without
/// reading it first: a large zero fill (`calloc`) then costs no memory reads,
/// as with the C library's `memset`. Hosted targets only: with the MMU off
/// (bare metal), memory is device memory, where `DC ZVA` faults.
#[cfg(all(
    target_arch = "aarch64",
    not(target_os = "none"),
    not(miri),
    not(rimalloc_sanitizer_runtime)
))]
mod zva {
    use core::sync::atomic::{AtomicU8, Ordering};

    /// Zero fills from this length up use `DC ZVA`. Shorter ones gain nothing:
    /// `faststrings` stores up to 256 bytes without a loop.
    pub(super) const MIN: usize = 256;

    const UNKNOWN: u8 = 0;
    const USABLE: u8 = 1;
    const UNUSABLE: u8 = 2;
    static BLOCK_64: AtomicU8 = AtomicU8::new(UNKNOWN);

    /// Whether this thread may use `DC ZVA` and it zeroes 64-byte blocks:
    /// `DCZID_EL0.DZP` clear and `DCZID_EL0.BS` 4 (16 four-byte words).
    #[inline]
    fn block_is_64() -> bool {
        match BLOCK_64.load(Ordering::Relaxed) {
            USABLE => true,
            UNUSABLE => false,
            _ => {
                let dczid: u64;
                // SAFETY: `DCZID_EL0` is readable at every exception level and
                // reading it has no effect.
                unsafe {
                    core::arch::asm!(
                        "mrs {dczid}, dczid_el0",
                        dczid = out(reg) dczid,
                        options(nomem, nostack, preserves_flags)
                    );
                }
                let usable = dczid & 0x1f == 4;
                BLOCK_64.store(if usable { USABLE } else { UNUSABLE }, Ordering::Relaxed);
                usable
            }
        }
    }

    /// A zero fill shorter than [`MIN`].
    ///
    /// # Safety
    /// As for `memset_fast`.
    #[inline(never)]
    pub(super) unsafe fn zero_short(dst: *mut u8, n: usize) {
        // SAFETY: forwarded from this function's contract.
        unsafe { super::fill(dst, 0, n) };
    }

    /// Zeroes `dst..dst + n`, with `DC ZVA` where it is usable. Stores cover `dst` up to the second
    /// 64-byte boundary after it and the last 64 to 128 bytes; `DC ZVA` zeroes
    /// every block in between. No store lands in a block `DC ZVA` zeroes, which
    /// would make one wait for the other (the layout of glibc's
    /// `__memset_zva64`). Every zero fill comes here, so an inlined
    /// `memset_fast` makes a single call: with a second call site,
    /// `rimalloc_zalloc` saved registers on its fast path.
    ///
    /// # Safety
    /// `dst..dst + n` must be valid for writes, to ordinary (cacheable) memory
    /// when `n >= MIN`. For `n == 0`, `dst` is not accessed.
    #[inline(never)]
    pub(super) unsafe fn zero(dst: *mut u8, n: usize) {
        if !block_is_64() {
            // SAFETY: forwarded from this function's contract.
            unsafe { super::fill(dst, 0, n) };
            return;
        }
        // SAFETY: with `a` the 64-byte boundary at or below `dst` and `end` =
        // `dst + n`, the head stores cover `dst..dst + 64` and `a + 64..a + 128`,
        // inside the range as `n >= MIN = 256`. `count` starts at
        // `end - a - 256 >= 0`; the loop zeroes blocks from `a + 128` until
        // `count` reaches zero or below, so the last block ends at most at
        // `end - 64` and the bytes left, from `block` to `end`, number 64 to
        // 128: the two tail pairs at `block` and at `end - 64` cover them
        // without passing `end`. The caller makes the range writable ordinary
        // memory.
        unsafe {
            core::arch::asm!(
                "movi v0.16b, #0",
                "add {end}, {dst}, {n}",
                "stp q0, q0, [{dst}]",
                "stp q0, q0, [{dst}, #32]",
                "and {block}, {dst}, #-64",
                "stp q0, q0, [{block}, #64]",
                "stp q0, q0, [{block}, #96]",
                "sub {count}, {end}, {block}",
                "sub {count}, {count}, #256",
                "add {block}, {block}, #128",
                "2:",
                "dc zva, {block}",
                "add {block}, {block}, #64",
                "subs {count}, {count}, #64",
                "b.hi 2b",
                "stp q0, q0, [{block}]",
                "stp q0, q0, [{block}, #32]",
                "stp q0, q0, [{end}, #-64]",
                "stp q0, q0, [{end}, #-32]",
                dst = in(reg) dst,
                n = in(reg) n,
                end = out(reg) _,
                block = out(reg) _,
                count = out(reg) _,
                out("v0") _,
                options(nostack)
            );
        }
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
