//! Architecture-specific fast paths: dedicated zero-fill (`memzero`) kernels
//! on `x86_64` and `aarch64`, and RIP-relative access to ELF statics on Linux
//! x86-64.

/// Copies `n` bytes from `src` to `dst`.
///
/// # Safety
/// For `n > 0`, `src` must point to `n` initialized readable bytes and `dst` to
/// `n` writable bytes; the regions must be disjoint. No alignment is required.
/// For `n == 0`, neither pointer is accessed and each may be null or dangling.
#[inline]
pub unsafe fn memcpy_fast<P: super::contract::Pal>(dst: *mut u8, src: *const u8, n: usize) {
    if n != 0 {
        // SAFETY: for `n > 0`, the caller provides the initialized source and
        // disjoint writable destination ranges required by `Pal::copy`.
        unsafe { P::copy(dst, src, n) };
    }
}

/// Zeroes `n` bytes starting at `dst` and returns `dst`, selecting SIMD/vector
/// or GPR/portable zeroing at compile time from `P::SIMD_ZERO`.
///
/// # Safety
/// For `n > 0`, `dst..dst + n` must be valid for writes (to ordinary cacheable
/// memory when `P::SIMD_ZERO` is true on `aarch64`). For `n == 0`, `dst` is
/// not accessed and may be null or dangling.
#[inline(always)]
pub unsafe fn memzero_fast<P: super::contract::Pal>(dst: *mut u8, n: usize) -> *mut u8 {
    if const { P::SIMD_ZERO } {
        // SAFETY: forwarded from caller.
        unsafe { zero::memzero_simd(dst, n) }
    } else {
        // SAFETY: forwarded from caller.
        unsafe { zero::memzero_gpr(dst, n) }
    }
}

/// Fills `n` bytes starting at `dst` with `val`.
///
/// Routes zero fills (`val == 0`) to [`memzero_fast`] (constant-folded at
/// inline callers) and uses `core::ptr::write_bytes` for non-zero fills.
///
/// # Safety
/// For `n > 0`, `dst..dst + n` must be valid for writes. For `n == 0`, `dst` is
/// not accessed and may be null or dangling.
#[inline]
pub unsafe fn memset_fast<P: super::contract::Pal>(dst: *mut u8, val: u8, n: usize) {
    if val == 0 {
        // SAFETY: forwarded from this function's contract.
        let _ = unsafe { memzero_fast::<P>(dst, n) };
        return;
    }
    // SAFETY: forwarded from this function's contract.
    unsafe { fill(dst, val, n) };
}

/// [`memset_fast`] for non-zero bytes and portable zero-fill fallback.
///
/// # Safety
/// As for [`memset_fast`].
#[inline(always)]
unsafe fn fill(dst: *mut u8, val: u8, n: usize) {
    if n != 0 {
        // SAFETY: for `n > 0`, the caller provides `n` writable bytes at `dst`.
        unsafe { core::ptr::write_bytes(dst, val, n) };
    }
}

/// Dedicated `x86_64` System V zero-fill kernel (AVX2 with an SSE2 fallback),
/// returning `dst` in `rax`.
///
/// - `< 32 B`: pure SSE2/GPR (`pxor xmm0, xmm0` / `xor edx, edx`), zero `vzeroupper`.
/// - `== 32 B`: single 32B `vmovdqu ymm` store (minimizing store-queue pressure on
///   cold 32B blocks), reusing EFLAGS from `cmp rsi, 32` across 0-cycle `vpxor`.
/// - `33..=64 B`: zero taken branches, 2x 32B `vmovdqu ymm`.
/// - `65..=256 B`: unrolled 32B `vmovdqu ymm`, reusing the initial `[rdi]` store
///   (4 stores to 128 B, 6 to 192 B, 8 to 256 B).
/// - `> 256 B`: 128B prefix + 32B-aligned 128B/iter `vmovdqa` loop + 128B tail,
///   each overlapping the next (no `rep stosb`, keeping L3 hot-fill bandwidth high).
///
/// Generic builds check a cached CPUID+XGETBV tier byte via a not-taken
/// fall-through branch before the AVX2 body and fall back to [`memzero_sse2`]
/// when AVX2 or OS YMM state saving is unavailable. Builds with
/// `target_feature = "avx2"` omit the check and fallback completely.
#[cfg(all(rimalloc_zero_asm, target_arch = "x86_64"))]
pub(super) mod zero {
    use core::arch::naked_asm;

    #[cfg(not(target_feature = "avx2"))]
    mod detect {
        use core::arch::asm;
        use core::arch::x86_64::{__cpuid, __cpuid_count};
        use core::sync::atomic::{AtomicI8, Ordering};

        crate::pal::elf_hidden_static! {
            /// `0` = uninitialized, `1` = AVX2 + OS YMM state available, `-1` = SSE2 only.
            pub(super) static AVX2_STATE: AtomicI8 = AtomicI8::new(0);
        }

        #[cold]
        #[inline(never)]
        #[allow(unused_unsafe)]
        pub(super) extern "C" fn detect_avx2() {
            // CPUID.1:ECX bits 27 (OSXSAVE) and 28 (AVX).
            const OSXSAVE_AVX: u32 = (1 << 27) | (1 << 28);
            // XCR0 bits 1 (SSE) and 2 (AVX).
            const XCR0_SSE_AVX: u32 = 0x6;
            // CPUID.(EAX=7, ECX=0):EBX bit 5 (AVX2).
            const AVX2_BIT: u32 = 1 << 5;

            let mut tier: i8 = -1;
            // SAFETY: CPUID is architecturally guaranteed on all x86_64 CPUs.
            let has_avx =
                unsafe { __cpuid(0).eax >= 7 && (__cpuid(1).ecx & OSXSAVE_AVX) == OSXSAVE_AVX };
            if has_avx {
                let xcr0_lo: u32;
                // SAFETY: OSXSAVE is set in CPUID.1:ECX[27], so XGETBV(0) is valid.
                unsafe {
                    asm!(
                        "xgetbv",
                        in("ecx") 0u32,
                        lateout("eax") xcr0_lo,
                        lateout("edx") _,
                        options(nomem, nostack, preserves_flags),
                    );
                }
                // SAFETY: CPUID leaf 7 is supported (`__cpuid(0).eax >= 7` above).
                let has_avx2 = unsafe { (__cpuid_count(7, 0).ebx & AVX2_BIT) != 0 };
                if (xcr0_lo & XCR0_SSE_AVX) == XCR0_SSE_AVX && has_avx2 {
                    tier = 1;
                }
            }
            AVX2_STATE.store(tier, Ordering::Relaxed);
        }
    }

    /// Pure 128-bit SSE2 fallback (`0..=∞` bytes, returns `dst` in `rax`).
    ///
    /// # Safety
    /// For `n > 0`, `dst..dst + n` must be valid for writes. For `n == 0`,
    /// `dst` is not accessed.
    #[cfg(any(not(target_feature = "avx2"), test))]
    #[unsafe(naked)]
    pub(in crate::pal) unsafe extern "C" fn memzero_sse2(_dst: *mut u8, _n: usize) -> *mut u8 {
        naked_asm!(
            "endbr64",
            "mov rax, rdi",
            "pxor xmm0, xmm0",
            "cmp rsi, 32",
            "ja 20f",
            // 16..=32 bytes: 2x 16B stores.
            "cmp rsi, 16",
            "jb 10f",
            "movups xmmword ptr [rdi], xmm0",
            "movups xmmword ptr [rdi + rsi - 16], xmm0",
            "ret",
            // < 16 bytes: pure GPR (`rdx` = 0, keeping `rax` = `dst`).
            ".p2align 4",
            "10:",
            "xor edx, edx",
            "cmp rsi, 8",
            "jb 11f",
            "mov qword ptr [rdi], rdx",
            "mov qword ptr [rdi + rsi - 8], rdx",
            "ret",
            "11:",
            "cmp rsi, 4",
            "jb 12f",
            "mov dword ptr [rdi], edx",
            "mov dword ptr [rdi + rsi - 4], edx",
            "ret",
            "12:",
            "test rsi, rsi",
            "je 13f",
            "mov rcx, rsi",
            "shr rcx, 1",
            "mov byte ptr [rdi], dl",
            "mov byte ptr [rdi + rcx], dl",
            "mov byte ptr [rdi + rsi - 1], dl",
            "13:",
            "ret",
            // 33..=64 bytes: 4x 16B stores.
            ".p2align 4",
            "20:",
            "cmp rsi, 64",
            "ja 30f",
            "movups xmmword ptr [rdi], xmm0",
            "movups xmmword ptr [rdi + 16], xmm0",
            "movups xmmword ptr [rdi + rsi - 32], xmm0",
            "movups xmmword ptr [rdi + rsi - 16], xmm0",
            "ret",
            // 65..=128 bytes: 8x 16B stores.
            ".p2align 4",
            "30:",
            "cmp rsi, 128",
            "ja 40f",
            "movups xmmword ptr [rdi], xmm0",
            "movups xmmword ptr [rdi + 16], xmm0",
            "movups xmmword ptr [rdi + 32], xmm0",
            "movups xmmword ptr [rdi + 48], xmm0",
            "movups xmmword ptr [rdi + rsi - 64], xmm0",
            "movups xmmword ptr [rdi + rsi - 48], xmm0",
            "movups xmmword ptr [rdi + rsi - 32], xmm0",
            "movups xmmword ptr [rdi + rsi - 16], xmm0",
            "ret",
            // > 128 bytes: 64B prefix + 16B-aligned 64B/iter loop + 64B tail.
            ".p2align 4",
            "40:",
            "movups xmmword ptr [rdi], xmm0",
            "movups xmmword ptr [rdi + 16], xmm0",
            "movups xmmword ptr [rdi + 32], xmm0",
            "movups xmmword ptr [rdi + 48], xmm0",
            "lea rdx, [rdi + rsi - 64]",
            "lea rcx, [rdi + 64]",
            "and rcx, -16",
            ".p2align 5",
            "41:",
            "movaps xmmword ptr [rcx], xmm0",
            "movaps xmmword ptr [rcx + 16], xmm0",
            "movaps xmmword ptr [rcx + 32], xmm0",
            "movaps xmmword ptr [rcx + 48], xmm0",
            "add rcx, 64",
            "cmp rcx, rdx",
            "jb 41b",
            "movups xmmword ptr [rdx], xmm0",
            "movups xmmword ptr [rdx + 16], xmm0",
            "movups xmmword ptr [rdx + 32], xmm0",
            "movups xmmword ptr [rdx + 48], xmm0",
            "ret",
        )
    }

    /// Defines `__rimalloc_memzero` at the entry of [`memzero`]: a hidden
    /// symbol the hosted `calloc` assembly jumps to by name. Naming the
    /// kernel by its Rust path instead would export it from this crate, and
    /// Rust calls to an exported assembly routine go through the GOT in a
    /// shared library (see [`memzero_simd`]).
    #[cfg(rimalloc_elf)]
    macro_rules! memzero_entry_label {
        () => {
            ".globl __rimalloc_memzero\n.hidden __rimalloc_memzero\n.type __rimalloc_memzero,@function\n__rimalloc_memzero:"
        };
    }
    #[cfg(not(rimalloc_elf))]
    macro_rules! memzero_entry_label {
        () => {
            ""
        };
    }

    macro_rules! x86_avx2_memzero {
        (guard = [$($guard:literal,)*], tail = [$($tail:literal,)*], syms = [$($syms:tt)*]) => {
            naked_asm!(
                memzero_entry_label!(),
                "endbr64",
                "mov rax, rdi",
                $($guard,)*
                "0:",
                "cmp rsi, 32",
                "jb 10f",
                // `vpxor` is 0-cycle and preserves EFLAGS from `cmp rsi, 32`.
                "vpxor xmm0, xmm0, xmm0",
                "vmovdqu ymmword ptr [rdi], ymm0",
                "je 21f",
                "cmp rsi, 64",
                "ja 30f",
                // 33..=64 bytes: zero taken branches.
                "vmovdqu ymmword ptr [rdi + rsi - 32], ymm0",
                "21:",
                "vzeroupper",
                "ret",
                // < 32 bytes: pure SSE2/GPR, zero vzeroupper (`rax` = `dst`).
                ".p2align 4",
                "10:",
                "cmp rsi, 16",
                "jb 11f",
                "pxor xmm0, xmm0",
                "movups xmmword ptr [rdi], xmm0",
                "movups xmmword ptr [rdi + rsi - 16], xmm0",
                "ret",
                "11:",
                "xor edx, edx",
                "cmp rsi, 8",
                "jb 12f",
                "mov qword ptr [rdi], rdx",
                "mov qword ptr [rdi + rsi - 8], rdx",
                "ret",
                "12:",
                "cmp rsi, 4",
                "jb 13f",
                "mov dword ptr [rdi], edx",
                "mov dword ptr [rdi + rsi - 4], edx",
                "ret",
                "13:",
                "test rsi, rsi",
                "je 14f",
                "mov rcx, rsi",
                "shr rcx, 1",
                "mov byte ptr [rdi], dl",
                "mov byte ptr [rdi + rcx], dl",
                "mov byte ptr [rdi + rsi - 1], dl",
                "14:",
                "ret",
                // > 64 bytes (`[rdi..rdi+32)` already zeroed above).
                ".p2align 4",
                "30:",
                "vmovdqu ymmword ptr [rdi + 32], ymm0",
                "lea rdx, [rdi + rsi]",
                "cmp rsi, 128",
                "ja 40f",
                "vmovdqu ymmword ptr [rdx - 64], ymm0",
                "vmovdqu ymmword ptr [rdx - 32], ymm0",
                "vzeroupper",
                "ret",
                // > 128 bytes (`[rdi..rdi+64)` already zeroed, `rdx` = end).
                ".p2align 4",
                "40:",
                "vmovdqu ymmword ptr [rdi + 64], ymm0",
                "cmp rsi, 192",
                "ja 45f",
                // 129..=192 bytes: 6x 32B stores in all.
                "vmovdqu ymmword ptr [rdx - 96], ymm0",
                "vmovdqu ymmword ptr [rdx - 64], ymm0",
                "vmovdqu ymmword ptr [rdx - 32], ymm0",
                "vzeroupper",
                "ret",
                // > 192 bytes: 128B prefix + aligned 128B/iter loop + 128B tail.
                "45:",
                "vmovdqu ymmword ptr [rdi + 96], ymm0",
                "sub rdx, 128",
                "cmp rsi, 256",
                "jbe 55f",
                "lea rcx, [rdi + 128]",
                "and rcx, -32",
                ".p2align 5",
                "50:",
                "vmovdqa ymmword ptr [rcx], ymm0",
                "vmovdqa ymmword ptr [rcx + 32], ymm0",
                "vmovdqa ymmword ptr [rcx + 64], ymm0",
                "vmovdqa ymmword ptr [rcx + 96], ymm0",
                "add rcx, 128",
                "cmp rcx, rdx",
                "jb 50b",
                "55:",
                "vmovdqu ymmword ptr [rdx], ymm0",
                "vmovdqu ymmword ptr [rdx + 32], ymm0",
                "vmovdqu ymmword ptr [rdx + 64], ymm0",
                "vmovdqu ymmword ptr [rdx + 96], ymm0",
                "vzeroupper",
                "ret",
                $($tail,)*
                $($syms)*
            )
        };
    }

    /// Zeroes `n` bytes at `dst` and returns `dst` in `rax` (compile-time AVX2).
    ///
    /// # Safety
    /// For `n > 0`, `dst..dst + n` must be valid for writes. For `n == 0`,
    /// `dst` is not accessed.
    #[cfg(target_feature = "avx2")]
    #[unsafe(naked)]
    pub(crate) unsafe extern "C" fn memzero(_dst: *mut u8, _n: usize) -> *mut u8 {
        x86_avx2_memzero!(guard = [], tail = [], syms = [])
    }

    /// Zeroes `n` bytes at `dst` and returns `dst` in `rax` (runtime AVX2
    /// check with inline fall-through and cold SSE2 fallback).
    ///
    /// # Safety
    /// For `n > 0`, `dst..dst + n` must be valid for writes. For `n == 0`,
    /// `dst` is not accessed.
    #[cfg(not(target_feature = "avx2"))]
    #[unsafe(naked)]
    pub(crate) unsafe extern "C" fn memzero(_dst: *mut u8, _n: usize) -> *mut u8 {
        x86_avx2_memzero!(
            guard = ["cmp byte ptr [rip + {state}], 0", "jle 80f",],
            tail = [
                // Cold: SSE2 fallback (`state < 0`) or one-time CPUID+XGETBV probe (`state == 0`).
                ".p2align 4",
                "80:",
                "jl {sse2}",
                "push rdi",
                "push rsi",
                "sub rsp, 8",
                "call {detect}",
                "add rsp, 8",
                "pop rsi",
                "pop rdi",
                "mov rax, rdi",
                "cmp byte ptr [rip + {state}], 0",
                "jg 0b",
                "jmp {sse2}",
            ],
            syms = [
                state = sym detect::AVX2_STATE,
                sse2 = sym memzero_sse2,
                detect = sym detect::detect_avx2,
            ]
        )
    }

    /// The only Rust reference to [`memzero`] outside Apple targets.
    ///
    /// Generic callers are compiled into other crates. Were they to name the
    /// kernel themselves it would count as exported, and in an `x86_64` ELF
    /// shared library every Rust call to it would be `call *slot(%rip)`
    /// through the GOT. This function is not inlined, so the kernel stays
    /// private to the crate and this compiles to one direct `jmp`.
    ///
    /// # Safety
    /// As for [`memzero`].
    #[cfg(not(target_vendor = "apple"))]
    #[inline(never)]
    pub(crate) unsafe fn memzero_simd(dst: *mut u8, n: usize) -> *mut u8 {
        // SAFETY: forwarded from caller.
        unsafe { memzero(dst, n) }
    }
    // Mach-O binds calls within an image directly, so no detour is needed.
    #[cfg(target_vendor = "apple")]
    pub(crate) use memzero as memzero_simd;

    /// Portable non-SIMD zeroing when `Pal::SIMD_ZERO == false` on `x86_64`.
    ///
    /// # Safety
    /// As for [`memzero`].
    #[inline]
    pub(crate) unsafe fn memzero_gpr(dst: *mut u8, n: usize) -> *mut u8 {
        // SAFETY: forwarded from caller.
        unsafe { super::fill(dst, 0, n) };
        dst
    }
}

/// Dedicated `aarch64` zero-fill kernels (`memzero`), returning `dst` in `x0`
/// (never modified) without touching `x18`. All share a GPR `<= 64 B` front end
/// (`stp xzr, xzr`, `tbz` sub-16 B tiers); above it:
///
/// - `Pal::SIMD_ZERO` platforms (every hosted backend): `65..=255 B` with 4, 6 or 8 NEON
///   `stp q0, q0`, and `>= 256 B` with 64-byte `DC ZVA`. On Apple
///   (`apple_else!`), `65..=128 B` and `193 B..1 KiB` take GPR stores
///   instead, the latter the GPR store loop (`memzero_gpr_large`), as Apple
///   cores retire them faster than NEON pairs or `DC ZVA` there.
/// - Other platforms (the default for an embedder or bare metal): GPR only.
///   Memory there may be device memory, where `DC ZVA` faults, and FP/SIMD
///   may be disabled.
///
/// `DC ZVA` runs where `DCZID_EL0` permits it with 64-byte blocks (probed once,
/// cached in `ZVA64_STATE`); otherwise the GPR store loop. Below 1.5 KiB (on
/// Apple at every size) ordinary stores cover only the first and the last line
/// (two lines at an unaligned end), written before the `DC ZVA` loop, so the
/// caller's first accesses to the block (the free-list link, its head and its
/// tail) do not wait for a `DC ZVA`. From 1.5 KiB on other cores, glibc's
/// `__memset_zva64` layout (two stored lines at each end, one `DC ZVA` per
/// iteration, the tail last) measured faster in `calloc` on Neoverse N3.
#[cfg(all(rimalloc_zero_asm, target_arch = "aarch64"))]
pub(super) mod zero {
    use core::arch::naked_asm;

    /// The shared `0..=64 B` GPR front end (`x0 = dst`, `x1 = n`, `x2 = dst +
    /// n`). `n > 64` continues at label `30:` with `$gt64`.
    macro_rules! aarch64_memzero {
        (gt64 = [$($gt64:expr,)*], syms = [$($syms:tt)*]) => {
            core::arch::naked_asm!(
                "hint #34", // bti c
                "add x2, x0, x1",
                "cmp x1, #64",
                "b.hi 30f",
                "cmp x1, #32",
                "b.hi 20f",
                // 16..=32 bytes: zero taken branches, 2x 16B `stp xzr, xzr`.
                "cmp x1, #16",
                "b.lo 10f",
                "stp xzr, xzr, [x0]",
                "stp xzr, xzr, [x2, #-16]",
                "ret",
                // < 16 bytes: single-instruction `tbz` tiering.
                ".p2align 4",
                "10:",
                "tbz w1, #3, 11f",
                "str xzr, [x0]",
                "stur xzr, [x2, #-8]",
                "ret",
                "11:",
                "tbz w1, #2, 12f",
                "str wzr, [x0]",
                "stur wzr, [x2, #-4]",
                "ret",
                "12:",
                "cbz x1, 13f",
                "lsr x3, x1, #1",
                "strb wzr, [x0]",
                "strb wzr, [x0, x3]",
                "sturb wzr, [x2, #-1]",
                "13:",
                "ret",
                // 33..=64 bytes: 4x 16B `stp xzr, xzr`.
                ".p2align 4",
                "20:",
                "stp xzr, xzr, [x0]",
                "stp xzr, xzr, [x0, #16]",
                "stp xzr, xzr, [x2, #-32]",
                "stp xzr, xzr, [x2, #-16]",
                "ret",
                ".p2align 4",
                "30:",
                $($gt64,)*
                $($syms)*
            )
        };
    }

    /// GPR `stp xzr, xzr` store loop for `n >= 128`: a 128B prefix, a
    /// 32B-aligned 128B/iter loop and a 128B tail, each overlapping the next.
    /// Preserves `x0` (`dst`).
    ///
    /// # Safety
    /// `n >= 128` and `dst..dst + n` must be valid for writes.
    #[unsafe(naked)]
    pub(in crate::pal) unsafe extern "C" fn memzero_gpr_large(_dst: *mut u8, _n: usize) -> *mut u8 {
        naked_asm!(
            "hint #34", // bti c
            "add x2, x0, x1",
            "stp xzr, xzr, [x0]",
            "stp xzr, xzr, [x0, #16]",
            "stp xzr, xzr, [x0, #32]",
            "stp xzr, xzr, [x0, #48]",
            "stp xzr, xzr, [x0, #64]",
            "stp xzr, xzr, [x0, #80]",
            "stp xzr, xzr, [x0, #96]",
            "stp xzr, xzr, [x0, #112]",
            "sub x2, x2, #128",
            "add x3, x0, #128",
            "and x3, x3, #-32",
            "cmp x3, x2",
            "b.hs 77f",
            ".p2align 5",
            "76:",
            "stp xzr, xzr, [x3]",
            "stp xzr, xzr, [x3, #16]",
            "stp xzr, xzr, [x3, #32]",
            "stp xzr, xzr, [x3, #48]",
            "stp xzr, xzr, [x3, #64]",
            "stp xzr, xzr, [x3, #80]",
            "stp xzr, xzr, [x3, #96]",
            "stp xzr, xzr, [x3, #112]",
            "add x3, x3, #128",
            "cmp x3, x2",
            "b.lo 76b",
            "77:",
            "stp xzr, xzr, [x2]",
            "stp xzr, xzr, [x2, #16]",
            "stp xzr, xzr, [x2, #32]",
            "stp xzr, xzr, [x2, #48]",
            "stp xzr, xzr, [x2, #64]",
            "stp xzr, xzr, [x2, #80]",
            "stp xzr, xzr, [x2, #96]",
            "stp xzr, xzr, [x2, #112]",
            "ret",
        )
    }

    #[cfg(target_feature = "neon")]
    mod hosted {
        use core::sync::atomic::{AtomicU8, Ordering};

        crate::pal::elf_hidden_static! {
            /// `0` = uninitialized, `1` = 64-byte EL0 `dc zva` permitted, `2` = unavailable.
            static ZVA64_STATE: AtomicU8 = AtomicU8::new(0);
        }

        #[cold]
        #[inline(never)]
        extern "C" fn detect_zva64() -> u32 {
            let dczid: u64;
            // SAFETY: `DCZID_EL0` is readable at EL0 on all ARMv8-A CPUs and has no side effects.
            unsafe {
                core::arch::asm!(
                    "mrs {dczid}, dczid_el0",
                    dczid = out(reg) dczid,
                    options(nomem, nostack, preserves_flags),
                );
            }
            let state = if (dczid & 0x1f) == 4 { 1 } else { 2 };
            ZVA64_STATE.store(state, Ordering::Relaxed);
            u32::from(state)
        }

        /// The Apple or the other hosted variant of one template piece. Apple
        /// cores retire plain stores faster than NEON pairs or `DC ZVA` below
        /// about 1 KiB, and Mach-O spells page-relative addresses differently.
        #[cfg(target_vendor = "apple")]
        macro_rules! apple_else {
            ($apple:expr, $other:expr $(,)?) => {
                $apple
            };
        }
        #[cfg(not(target_vendor = "apple"))]
        macro_rules! apple_else {
            ($apple:expr, $other:expr $(,)?) => {
                $other
            };
        }

        /// Zeroes `n` bytes at `dst` and returns `dst` in `x0`.
        ///
        /// # Safety
        /// For `n > 0`, `dst..dst + n` must be valid for writes to ordinary
        /// cacheable memory. For `n == 0`, `dst` is not accessed.
        #[unsafe(naked)]
        pub unsafe extern "C" fn memzero(_dst: *mut u8, _n: usize) -> *mut u8 {
            aarch64_memzero!(
                gt64 = [
                    "cmp x1, #128",
                    "b.hi 35f",
                    // 65..=128 bytes: 4x 32B `stp q0, q0` (Apple: 8x 16B `stp xzr, xzr`).
                    apple_else!(
                        concat!(
                            "stp xzr, xzr, [x0]\n",
                            "stp xzr, xzr, [x0, #16]\n",
                            "stp xzr, xzr, [x0, #32]\n",
                            "stp xzr, xzr, [x0, #48]\n",
                            "stp xzr, xzr, [x2, #-64]\n",
                            "stp xzr, xzr, [x2, #-48]\n",
                            "stp xzr, xzr, [x2, #-32]\n",
                            "stp xzr, xzr, [x2, #-16]",
                        ),
                        concat!(
                            "movi v0.16b, #0\n",
                            "stp q0, q0, [x0]\n",
                            "stp q0, q0, [x0, #32]\n",
                            "stp q0, q0, [x2, #-64]\n",
                            "stp q0, q0, [x2, #-32]",
                        ),
                    ),
                    "ret",
                    // `DC ZVA` from 256 B (Apple: from 1 KiB).
                    ".p2align 4",
                    "35:",
                    apple_else!("cmp x1, #1024", "cmp x1, #256"),
                    "b.hs 60f",
                    "cmp x1, #192",
                    "b.hi 40f",
                    // 129..=192 bytes: 6x 32B `stp q0, q0`.
                    "movi v0.16b, #0",
                    "stp q0, q0, [x0]",
                    "stp q0, q0, [x0, #32]",
                    "stp q0, q0, [x0, #64]",
                    "stp q0, q0, [x2, #-96]",
                    "stp q0, q0, [x2, #-64]",
                    "stp q0, q0, [x2, #-32]",
                    "ret",
                    // 193..=255 bytes: 8x 32B `stp q0, q0` (Apple, to 1 KiB: the GPR
                    // store loop).
                    "40:",
                    apple_else!(
                        "b {gpr}",
                        concat!(
                            "movi v0.16b, #0\n",
                            "stp q0, q0, [x0]\n",
                            "stp q0, q0, [x0, #32]\n",
                            "stp q0, q0, [x0, #64]\n",
                            "stp q0, q0, [x0, #96]\n",
                            "stp q0, q0, [x2, #-128]\n",
                            "stp q0, q0, [x2, #-96]\n",
                            "stp q0, q0, [x2, #-64]\n",
                            "stp q0, q0, [x2, #-32]\n",
                            "ret",
                        ),
                    ),
                    // `DC ZVA` range: cached `ZVA64_STATE` (`1` = usable).
                    ".p2align 4",
                    "60:",
                    apple_else!("adrp x3, {state}@PAGE", "adrp x3, {state}"),
                    apple_else!("ldrb w4, [x3, {state}@PAGEOFF]", "ldrb w4, [x3, :lo12:{state}]"),
                    "cmp w4, #1",
                    "b.ne 70f",
                    "61:",
                    "movi v0.16b, #0",
                    // The two-line layout from 1.5 KiB (Apple: from 16 MiB).
                    apple_else!("cmp x1, #4095, lsl #12", "cmp x1, #1536"),
                    "b.hs 80f",
                    "orr x6, x0, x2",
                    "tst x6, #63",
                    "b.ne 66f",
                    // Both ends 64-byte aligned (slab blocks): store the first and the last
                    // line, then `DC ZVA` the lines between.
                    "stp q0, q0, [x0]",
                    "stp q0, q0, [x0, #32]",
                    "sub x4, x2, #64",
                    "stp q0, q0, [x4]",
                    "stp q0, q0, [x4, #32]",
                    "add x3, x0, #64",
                    // `DC ZVA` every line in `[x3, x4)`, two per iteration.
                    "63:",
                    "sub x5, x4, #64",
                    "cmp x3, x5",
                    "b.hs 65f",
                    "64:",
                    "dc zva, x3",
                    "add x6, x3, #64",
                    "dc zva, x6",
                    "add x3, x3, #128",
                    "cmp x3, x5",
                    "b.lo 64b",
                    "65:",
                    "cmp x3, x4",
                    "b.hs 68f",
                    "dc zva, x3",
                    "68:",
                    "ret",
                    // An unaligned end: store `[x0, x3)` (one or two lines) and `[x4, x2)`
                    // (64 to 127 bytes), disjoint from the `DC ZVA` lines. For `n >= 256`,
                    // `x3 <= x0 + 128 <= x2 - 128 < x4`.
                    ".p2align 4",
                    "66:",
                    "tst x0, #63",
                    "and x3, x0, #-64",
                    "stp q0, q0, [x0]",
                    "stp q0, q0, [x0, #32]",
                    "add x3, x3, #64",
                    "b.eq 67f",
                    "stp q0, q0, [x3]",
                    "stp q0, q0, [x3, #32]",
                    "add x3, x3, #64",
                    "67:",
                    "tst x2, #63",
                    "sub x4, x2, #64",
                    "b.eq 69f",
                    "and x4, x2, #-64",
                    "sub x4, x4, #64",
                    "stp q0, q0, [x4]",
                    "stp q0, q0, [x4, #32]",
                    "69:",
                    "stp q0, q0, [x2, #-64]",
                    "stp q0, q0, [x2, #-32]",
                    "b 63b",
                    // From the split: stores cover `x0` up to the second 64-byte boundary
                    // after it and the last 64 to 128 bytes, `DC ZVA` one line per iteration
                    // in between (the layout of glibc's `__memset_zva64`).
                    ".p2align 4",
                    "80:",
                    "stp q0, q0, [x0]",
                    "stp q0, q0, [x0, #32]",
                    "and x3, x0, #-64",
                    "stp q0, q0, [x3, #64]",
                    "stp q0, q0, [x3, #96]",
                    "sub x4, x2, x3",
                    "sub x4, x4, #256",
                    "add x3, x3, #128",
                    "81:",
                    "dc zva, x3",
                    "add x3, x3, #64",
                    "subs x4, x4, #64",
                    "b.hi 81b",
                    "stp q0, q0, [x3]",
                    "stp q0, q0, [x3, #32]",
                    "stp q0, q0, [x2, #-64]",
                    "stp q0, q0, [x2, #-32]",
                    "ret",
                    // Cold: one-time `DCZID_EL0` probe (`w4 == 0`) or the
                    // GPR store loop (`w4 == 2`).
                    ".p2align 4",
                    "70:",
                    "cbnz w4, 75f",
                    "stp x0, x1, [sp, #-32]!",
                    "str x30, [sp, #16]",
                    "bl {detect}",
                    "mov w4, w0",
                    "ldr x30, [sp, #16]",
                    "ldp x0, x1, [sp], #32",
                    "add x2, x0, x1",
                    "cmp w4, #1",
                    "b.eq 61b",
                    "75:",
                    "b {gpr}",
                ],
                syms = [
                    state = sym ZVA64_STATE,
                    detect = sym detect_zva64,
                    gpr = sym super::memzero_gpr_large,
                ]
            )
        }
    }

    #[cfg(target_feature = "neon")]
    pub(crate) use hosted::memzero as memzero_simd;
    #[cfg(not(target_feature = "neon"))]
    pub(crate) use memzero_gpr as memzero_simd;

    /// GPR-only zeroing for platforms with `Pal::SIMD_ZERO == false` (or
    /// `aarch64` targets without NEON). Preserves `x0` (`dst`).
    ///
    /// # Safety
    /// For `n > 0`, `dst..dst + n` must be valid for writes. For `n == 0`,
    /// `dst` is not accessed.
    #[unsafe(naked)]
    pub(crate) unsafe extern "C" fn memzero_gpr(_dst: *mut u8, _n: usize) -> *mut u8 {
        aarch64_memzero!(
            gt64 = [
                // 65..=128 bytes: 8x 16B `stp xzr, xzr`.
                "cmp x1, #128",
                "b.hi 35f",
                "stp xzr, xzr, [x0]",
                "stp xzr, xzr, [x0, #16]",
                "stp xzr, xzr, [x0, #32]",
                "stp xzr, xzr, [x0, #48]",
                "stp xzr, xzr, [x2, #-64]",
                "stp xzr, xzr, [x2, #-48]",
                "stp xzr, xzr, [x2, #-32]",
                "stp xzr, xzr, [x2, #-16]",
                "ret",
                "35:",
                "b {gpr}",
            ],
            syms = [gpr = sym memzero_gpr_large,]
        )
    }
}

/// Portable zero-fill fallback (Miri, sanitizers, Windows `x86_64`, `riscv64`).
#[cfg(not(rimalloc_zero_asm))]
mod zero {
    #[inline(always)]
    pub(crate) unsafe fn memzero_simd(dst: *mut u8, n: usize) -> *mut u8 {
        // SAFETY: forwarded from `memzero_fast`'s contract.
        unsafe { super::fill(dst, 0, n) };
        dst
    }

    #[inline(always)]
    pub(crate) unsafe fn memzero_gpr(dst: *mut u8, n: usize) -> *mut u8 {
        // SAFETY: forwarded from `memzero_fast`'s contract.
        unsafe { super::fill(dst, 0, n) };
        dst
    }
}

/// The address of an unmangled `static` given hidden visibility, as a
/// `*mut u8`. On Linux x86-64 ELF this is one RIP-relative `lea`, where the
/// compiler would load the address from the GOT.
#[cfg(all(target_arch = "x86_64", rimalloc_elf))]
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
#[cfg(not(all(target_arch = "x86_64", rimalloc_elf)))]
macro_rules! static_addr {
    ($static:path) => {
        core::ptr::addr_of!($static).cast::<u8>().cast_mut()
    };
}
pub(crate) use static_addr;

/// Fallback trap if a debug assertion trips before `process_init` latches the
/// platform failure handler.
#[cfg(all(debug_assertions, not(test)))]
#[cold]
pub(crate) fn trap_abort() -> ! {
    #[cfg(all(target_arch = "x86_64", not(miri)))]
    // SAFETY: intentional illegal instruction trap for unrecoverable debug failure.
    unsafe {
        core::arch::asm!("ud2", options(noreturn));
    }
    #[cfg(all(target_arch = "aarch64", not(miri)))]
    // SAFETY: intentional software breakpoint trap for unrecoverable debug failure.
    unsafe {
        core::arch::asm!("brk #1", options(noreturn));
    }
    #[cfg(all(target_arch = "riscv64", not(miri)))]
    // SAFETY: intentional illegal instruction trap for unrecoverable debug failure.
    unsafe {
        core::arch::asm!("unimp", options(noreturn));
    }
    #[cfg(any(
        miri,
        not(any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "riscv64"
        ))
    ))]
    loop {
        core::hint::spin_loop();
    }
}
