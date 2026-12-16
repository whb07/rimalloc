# rimalloc

Fast, `no_std` Rust allocator with a kernel-ready freestanding
backend and an optional sealed C/interposition library (`rimalloc-capi`).

## Highlights

- **Minimalist Rust API (5 types):** `Rimalloc`, `Heap`, `Stats`, `Config`,
  `AllocError`. Single `#![no_std]` runtime dependency (`faststrings`).
- **Zero-export Rust core `rlib`:** A default `rimalloc` Rust library exports
  **0** unmangled C, libc, or C++ symbols.
- **Sealed 14-symbol C API (`include/rimalloc.h`):** Built explicitly via
  `rimalloc-capi`, with strict ELF `--version-script` and Mach-O
  `-exported_symbols_list` allowlists.
- **Drop-in C/C++ interposition:** `LD_PRELOAD` on Linux and
  `DYLD_INSERT_LIBRARIES` / default malloc zone on macOS via
  `rimalloc-capi --features interpose`.
- **Kernel-ready freestanding backend (`rimalloc::hooks`):** IRQ/preemption-safe
  `lock_enter`/`lock_exit`, configurable arenas down to 2 MiB, opt-in
  `os_decommit`/`os_commit`, lock-free `try_alloc_atomic`, and a bare-metal
  AArch64 kernel test booted in QEMU.

## Usage

### 1. Rust Global Allocator

```rust
use rimalloc::Rimalloc;

#[global_allocator]
static GLOBAL: Rimalloc = Rimalloc;
```

### 2. Direct Allocation, Isolated Heaps, Stats, and Config

```rust
use core::alloc::Layout;
use rimalloc::{Config, Heap, Rimalloc, Stats};

let layout = Layout::from_size_align(128, 16).unwrap();
let block = Rimalloc.allocate_zeroed(layout).unwrap();
assert!(Rimalloc.owns(block.as_ptr().cast::<u8>()));
unsafe { Rimalloc.deallocate(block.cast(), layout) };

// Isolated heap: dropping `heap` bulk-frees all surviving allocations at once.
let heap = Heap::new().unwrap();
let _tmp = heap.allocate_zeroed(layout).unwrap();
drop(heap);

let _purge_ms = Config::purge_delay_ms();
let stats = Stats::capture();
assert!(stats.peak_committed_bytes >= stats.committed_bytes);
```

### 3. Bare-Metal / Kernel Embedder (`target_os = "none"` or `--cfg rimalloc_pal="hooks"`)

On freestanding targets, `rimalloc` exposes `rimalloc::hooks` and
`rimalloc::set_platform!`. Implement `hooks::Platform` (per-CPU/thread context,
optional `os_alloc`/`os_free`/`os_decommit`/`os_commit`, `lock_enter`/`lock_exit`
for IRQ/preemption masking, and `MIN_ARENA_SIZE` down to 2 MiB), register it
with `set_platform!`, and donate memory with `hooks::add_region` (or supply
`os_alloc`). Use `Rimalloc::try_alloc_atomic` / `hooks::try_alloc_atomic` for
lock-free allocations from an already-warmed `ThreadContext` (giving IRQ
handlers a dedicated per-CPU `ThreadContext` rather than interrupting an
in-progress allocator call on the same context).

See `tests/bare_metal_kernel/src/main.rs` for a complete EL1 AArch64 kernel
booted on QEMU (`scripts/check-bare-metal-qemu.sh`).

### 4. Sealed C API & Drop-in Interposition (`rimalloc-capi`)

Build the 14-symbol C library (`include/rimalloc.h`) or the drop-in
`LD_PRELOAD` / `DYLD_INSERT_LIBRARIES` interposition library explicitly via
the workspace `rimalloc-capi` crate:

```sh
# Sealed 14-symbol C API (rimalloc_*)
cargo build -p rimalloc-capi --release --features c-abi

# Drop-in libc + C++ interposition + rimalloc_* C API
cargo build -p rimalloc-capi --release --features interpose
```

Artifacts are written to `target/release/` (`librimalloc.so` / `librimalloc.dylib`
and `librimalloc.a`). See [docs/abi.md](docs/abi.md),
[docs/ffi-linking.md](docs/ffi-linking.md), and
[docs/c-mimalloc-migration.md](docs/c-mimalloc-migration.md).

## Features

Default features are empty (`#![no_std]` on every target, zero C compiler
required). See [docs/features.md](docs/features.md) for the full feature table
(`std`, `secure`, `guarded`, `track-valgrind`, `track-asan`, `c-abi`,
`cxx-overrides`, `interpose`, `bench`, `compare`, `bench-diagnostics`).

## Supported Targets

The crate is `#![no_std]` on every target. `src/pal/` selects one backend per
target (`linux`, `apple`, `freebsd`, `windows`, or `hooks` for freestanding
`target_os = "none"`). See [docs/platforms.md](docs/platforms.md) for the target
matrix and validation status.

## Verification

```sh
# Full local verification suite
scripts/check-local.sh

# Direct Rust checks
cargo fmt --all
cargo clippy --workspace --all-targets --all-features
cargo test --workspace --all-targets --all-features

# Symbol hygiene, hooks backend, and bare-metal QEMU kernel
scripts/check-symbols.py
scripts/check-hooks-backend.sh
scripts/check-bare-metal-qemu.sh
```

Examples live under `examples/`:

```sh
cargo run --example global_allocator --features std
cargo run --example heap --features std
cargo run --example stats --features std
```

See [ARCHITECTURE.md](ARCHITECTURE.md), [docs/api-inventory.md](docs/api-inventory.md),
[docs/rust-safety-model.md](docs/rust-safety-model.md),
[docs/performance.md](docs/performance.md), and [docs/testing.md](docs/testing.md).
