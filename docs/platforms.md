# Platform Support

The maintained target for release FFI artifacts is Linux x86_64 GNU.

## Target Matrix

Every target the crate builds for is claimed by exactly one backend of the
Platform Abstraction Layer in `src/pal/`; any other target fails with a single
`compile_error!`.

| Target | Backend | Status |
| --- | --- | --- |
| `x86_64-unknown-linux-gnu` | `linux` | Maintained |
| `aarch64-unknown-linux-gnu`, `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl` | `linux` | Builds and passes the test suite |
| `aarch64-apple-darwin`, `x86_64-apple-darwin` | `apple` | Builds; `aarch64` passes Rust suite, `rimalloc-capi` symbol hygiene, and DYLD interposition |
| `aarch64-unknown-none`, `x86_64-unknown-none` | `hooks` | Builds and links; `aarch64-unknown-none` boots and passes a real bare-metal EL1 kernel in QEMU (`scripts/check-bare-metal-qemu.sh`); full `hooks` suite runs on host via `scripts/check-hooks-backend.sh` |
| `x86_64-pc-windows-msvc`, `aarch64-pc-windows-msvc` | `windows` | Builds; bindings checked against `windows-sys` |
| `riscv64gc-unknown-linux-gnu` | `linux` | Builds; unit tests pass under user-mode emulation |
| `aarch64-linux-android` | `linux` | Builds |
| `x86_64-unknown-freebsd` | `freebsd` | Builds |
| 32-bit targets, WASI, Emscripten, everything else | none | Rejected at compile time |

`scripts/check-compile-matrix.py` compiles every target above and verifies that
unsupported targets are rejected with a single `compile_error!`.

## arm64 Linux: ARMv8.1 Atomics (LSE)

Builds for `aarch64` Linux (GNU and musl) made in this repository, including
the release libraries, use the ARMv8.1 atomic instructions (LSE) inline:
`.cargo/config.toml` adds `-C target-feature=+lse`, as C mimalloc's default
build adds `-march=armv8.1-a`. Without it every atomic read-modify-write is a
call into a helper that picks LSE or the older instructions at run time; on
Google Axion that cost page-heavy workloads 2-7% (`malloc-large` 3.9%).

Such a library needs an ARMv8.1 or later CPU (every Graviton, Ampere, Axion,
Apple, and Cortex-A55/A76 or later). On an ARMv8.0 CPU (Raspberry Pi 3 and 4,
Cortex-A53/A72) it stops when it initializes, with a message saying how to
rebuild, instead of faulting later. To build for ARMv8.0, set `RUSTFLAGS`,
which replaces the configured flags:

```bash
RUSTFLAGS="-C target-feature=-lse" cargo build --release -p rimalloc-capi --features interpose
```

Any `RUSTFLAGS` setting drops the configured flag, so a build that sets it
for another reason (`MIMALLOC_BENCH_BOLT=1`, sanitizers) gets the run-time
helpers unless it adds `-C target-feature=+lse` too. A crate that depends on
rimalloc is built with its own configuration; it gets LSE inline only from its
own target settings (for example `-C target-cpu=neoverse-v2`). Android keeps the
generic baseline.

## Freestanding / Kernel Backend (`hooks`)

On `target_os = "none"` targets (or on a hosted target with `--cfg rimalloc_pal="hooks"`),
the crate selects the `hooks` backend and exports `rimalloc::hooks` and
`rimalloc::set_platform!`.

Key kernel capabilities on `hooks::Platform`:

- **IRQ / preemption-safe spinlocks:** `lock_enter() -> usize` and
  `unsafe fn lock_exit(state: usize)` wrap every internal spinlock (releasing
  the saved IRQ/preemption state while spinning on contention and restoring
  tokens LIFO).
- **Configurable small arenas:** `Platform::MIN_ARENA_SIZE` defaults to **2 MiB**
  (any 64 KiB multiple in `[2 MiB, 32 MiB]`), enabling fixed-region kernel heaps
  as small as 4 MiB (vs. the 32 MiB hosted arena floor).
- **Opt-in virtual memory reclaim:** set `Platform::CAN_DECOMMIT = true` and
  implement `os_decommit` / `os_commit` to unmap idle 64 KiB arena slices and
  recommit them on demand.
- **Lock-free atomic fast path:** `Rimalloc::try_alloc_atomic` /
  `hooks::try_alloc_atomic` (and zeroed variants) serve small allocations from
  the calling CPU/thread's local page free list with zero locks and zero
  `os_alloc` calls.
- **Bare-metal QEMU verification:** `tests/bare_metal_kernel/` boots an EL1
  AArch64 kernel on QEMU `virt` (`-m 32M`) with a 4 MiB dirty RAM heap, real
  hardware `DAIF` IRQ masking, `alloc::{Box, Vec, String, BTreeMap}`, aligned
  zeroed allocations, and zero-lock `try_alloc_atomic`
  (`scripts/check-bare-metal-qemu.sh`).

`scripts/check-hooks-backend.sh` runs the host-emulated `hooks` unit and
integration suite in debug and release modes.

## macOS ARM64 Validation

Validated locally on `aarch64-apple-darwin` (16 KiB OS pages) covering default
and `--all-features` tests, `Rimalloc`/`Heap` aligned allocations, symbol
hygiene (`scripts/check-symbols.py`), release thread stress
(`scripts/check-release-thread-stress.py`), and C/C++ DYLD and static malloc
zone interposition (`scripts/check-macos-interpose.py`).

As on Darwin libmalloc, the default and cached thread heaps live in Darwin TSD
slots 108 and 109 and the thread id is read from slot 0, avoiding re-entrant
dyld lazy TLS initialization during allocation.

## no_std & Build Tools

The crate is `#![no_std]` outside test builds on every target and never defines
a panic handler (the `rimalloc-capi` crate owns the panic handler for C
artifacts). `scripts/check-no-std-consumer.sh` verifies linking a `#![no_std]`
binary against `rimalloc`.

Default Rust builds invoke no C compiler. C/C++ shims (`interpose`,
`cxx-overrides`, `track-valgrind`, `track-asan`) invoke `CC`, `CXX`, and `AR`
directly via `build.rs` (`scripts/check-build-tools.sh`).
