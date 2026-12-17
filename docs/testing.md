# Testing and Hardening Policy

This repository combines unit tests, property/fuzz integration tests, kernel
and freestanding verification, symbol/boundary audits, sanitizers, and Miri.

## Core Rust Verification

```sh
cargo fmt --all
cargo clippy --workspace --all-targets --all-features
cargo test --workspace --all-targets --all-features
cargo test --no-default-features
```

Key integration suites under `tests/`:

- `allocation_boundary_cases.rs`, `oversize_allocations.rs`: zero-size, grow,
  shrink, oversize rejection, and ownership checks.
- `property_alloc_sequences.rs`, `property_regression.rs`, `fuzz_alloc_sequences.rs`:
  deterministic seeded allocation/reallocation/heap/alignment/config/stats
  property and byte-stream corpus tests.
- `thread_lifecycle.rs`, `thread_stats_regression.rs`, `main_thread_exit.rs`,
  `fork_safety.rs`: multithreaded teardown, `pthread_exit` destructor safety,
  and concurrent `fork()` + `collect()` deadlock resistance.
- `mimalloc_global_alloc.rs`, `mimalloc_global_allocator_std.rs`,
  `no_allocation_critical_paths.rs`: `GlobalAlloc` contract and zero-recursion
  verification.

## Freestanding, Kernel, and `no_std` Verification

- `scripts/check-hooks-backend.sh`: runs the unit suite and all 7 `hooks_*`
  integration tests (`os_alloc`, `fixed_region`, `fixed_region_edges`,
  `context_reuse`, `main_heap_owner`, `kernel_features`, `decommit`) in both
  debug and release modes with `--cfg rimalloc_pal="hooks"`.
- `scripts/check-bare-metal-qemu.sh`: builds `tests/bare_metal_kernel/` for
  `aarch64-unknown-none` (debug and release) and boots it on `qemu-system-aarch64`
  with a 4 MiB dirty RAM heap, hardware `DAIF` IRQ masking, and zero-lock
  `try_alloc_atomic`.
- `scripts/check-no-std-consumer.sh`: builds and runs `tests/no_std_consumer/`
  linking `rimalloc` into a `#![no_std]` binary with its own panic handler.
- `scripts/check-compile-matrix.py`: cross-compiles all 13 supported targets and
  confirms all 4 unsupported targets (17 targets total) fail with a single
  `compile_error!`.

## API, Symbol, and Layer Audits

```sh
scripts/check-api-inventory.py
scripts/check-symbols.py
scripts/check-ffi-boundary.py
scripts/check-layer-boundaries.py
scripts/check-strict-types.py
scripts/check-policy-boundaries.py
scripts/check-docs.sh
```

- `scripts/check-api-inventory.py`: verifies the exact 5-type crate root
  (`Rimalloc`, `Heap`, `Stats`, `Config`, `AllocError`), `hooks`/`set_platform!`,
  and runtime `[dependencies]` allowlist (`faststrings`).
- `scripts/check-symbols.py`: asserts 0 unmangled exports in the default `rlib`
  and exact export allowlists on `rimalloc-capi` shared libraries, plus a C
  consumer smoke test against `include/rimalloc.h`.
- `scripts/check-layer-boundaries.py`: enforces safe-facade import boundaries,
  0 OS/arch `cfg` predicates outside `src/pal/`, and 0 `thread_local!` in
  production code.

## C/C++ Interposition & Release Consumer Verification

- `scripts/check-macos-interpose.py`: verifies macOS `DYLD_INSERT_LIBRARIES`
  and statically linked default malloc zone interposition for C and C++
  consumers (ordinary, `secure`, and `guarded`).
- `scripts/check-release-thread-stress.py`: builds `rimalloc-capi --features c-abi --release`
  and stresses same-thread churn, cross-thread frees, heap destroy, and stats
  via a C consumer against `include/rimalloc.h`.
- Linux release artifact scripts (`scripts/build-release-artifacts.py`,
  `scripts/check-release-artifact-consumer.py`, `scripts/check-release-dlopen.py`,
  `scripts/check-release-ld-preload.py`, `scripts/check-release-cxx-artifacts.py`)
  validate Linux ELF shared/static consumers and `LD_PRELOAD` interposition.

## Sanitizers, Fuzzing, Loom, and Miri

- `scripts/check-sanitizers.sh` (`SANITIZER=address` or `SANITIZER=thread`):
  runs nightly ASan/TSan suites with `--cfg rimalloc_sanitizer_runtime`.
- `scripts/check-fuzz-smoke.sh`: runs the standalone `fuzz/` target over seed
  and generated inputs.
- `scripts/check-concurrency-models.sh`: runs Loom concurrency models for
  lock-free remote-free and ownership-claim transitions.
- `scripts/check-miri.sh` / `scripts/check-miri-all.sh`: runs Miri over
  platform-independent allocator, bitmap, page-map, and strict-type unit tests,
  and over whole-allocator runs (`src/allocator/end_to_end_tests.rs`): pages
  returning to their arena, OS-backed pages being unmapped, a heap being
  dropped, a thread exiting, and blocks freed and pages reclaimed across
  threads. Under Miri the platform layer serves OS memory from plain
  allocations (`src/pal/miri_memory.rs`), so a use of released memory, or of a
  reference that outlived what it points to, is reported.
- `scripts/verify-commit.sh <commit>` verifies a commit on a snapshot worktree
  under `target/verify/`, with the stages in parallel (tests, check scripts,
  cross-target and trace builds, release feature tests, hot-path assembly
  against the last verified commit, Miri under both borrow models, the Loom
  models, trace replay and the Lean build), so the working tree stays free.
  `--quick` checks the working tree itself in a few minutes.
- `scripts/verify-linux.sh <arm64|amd64>` runs the Linux tests and release
  artifact checks in Docker on that snapshot. A change to the layout of `Page`
  or `ThreadHeap` needs the amd64 run: the release interposition assembly that
  hard-codes their offsets only builds there.
- `scripts/check-local.sh` runs the full local validation pipeline end to end.
