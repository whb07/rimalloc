# Feature Policy

Default features are intentionally empty (`#![no_std]` on every target, zero
runtime dependencies, no C compiler required).

## Features

- `std`: links `std` (needed by examples, tests, and benchmarks; selects no
  platform backend code).
- `bench`: Criterion benchmarks; implies `std`.
- `compare`: comparison benchmark code against the system allocator.
- `bench-diagnostics`: benchmark-only hotspot counters and page-batch fixture
  hooks for local profiling; implies `std`.
- `secure`: secure-mode guard/padding checks and encoded free lists.
- `guarded`: guarded allocation sampling (places trailing `PROT_NONE` guard
  pages on sampled allocations).
- `track-valgrind`: Valgrind tracking shims.
- `track-asan`: ASan tracking shims.
- `c-abi`: enables the sealed 14-symbol `rimalloc_*` C API (`include/rimalloc.h`)
  when building `rimalloc-capi`.
- `cxx-overrides`: enables C++ `operator new` / `operator delete` override shims;
  implies `c-abi`. Note: on non-Apple ELF targets this exports global Itanium
  C++ allocator symbols (`_Znwm`, `_ZdlPv`, etc.).
- `interpose`: enables `c-abi`, `cxx-overrides`, and platform libc allocator
  interposition (`LD_PRELOAD` on Linux, default malloc zone + DYLD interpose on
  macOS). Because `interpose` and `cxx-overrides` intentionally emit global
  process-wide allocator override symbols/constructors, pure-Rust consumers
  should leave default features empty (or enable only `std` / `secure` /
  `guarded`) rather than building with `--all-features`.

On macOS, `interpose` builds use the SDK malloc-zone shim and libc++ allocation
semantics instead of exporting raw libc/C++ symbols from Rust (Mach-O two-level
namespaces would otherwise bind them inconsistently). See
[macOS DYLD interposition](ffi-linking.md#macos-dyld-interposition). Without
`interpose`, use `Rimalloc` or the `rimalloc_*` C API directly.

When `track-valgrind` and `track-asan` are both enabled by aggregate tooling
builds, Valgrind mode takes precedence.

## Feature Sweep

Run `scripts/check-features.sh` to validate individual features, `rimalloc-capi`
interpose builds, the hosted `cargo-hack` feature powerset, and the freestanding
(`x86_64-unknown-none`, `aarch64-unknown-none`) pure-Rust powerset (`secure`,
`guarded`).
