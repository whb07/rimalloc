# Feature Policy

Default features are intentionally empty. The crate is `no_std` on every target
outside test builds; the `std` feature links `std` and selects no platform
code.

## Features

- `std`: links `std`, which lets the unsafe callback guards catch a panicking
  callback. Examples and tooling require it. This is opt-in.
- `bench`: Criterion benchmarks; implies `std`.
- `compare`: comparison benchmark/test code.
- `bench-diagnostics`: benchmark-only hotspot counters for local profiling; implies `std`.
- `secure`: secure-mode padding and encoded free lists.
- `guarded`: guarded allocation sampling.
- `track-valgrind`: Valgrind tracking shims.
- `track-asan`: ASan tracking shims.
- `c-header-macros`: Rust macro translations of mimalloc C header
  convenience macros. This is Tier R raw compatibility surface and is off by
  default.
- `c-abi`: build-script setup for C ABI artifacts.
- `cxx-overrides`: C++ operator new/delete override shim; implies `c-abi`.
- `interpose`: aggregate C ABI/interposition artifact mode; implies `c-abi`
  and `cxx-overrides`.

On macOS, `interpose` builds use the SDK malloc-zone shim and libc++
allocation semantics instead of the Linux C++ override shim. See
[macOS DYLD interposition](ffi-linking.md#macos-dyld-interposition). Apple
targets never export libc or C++ allocator names from Rust: Mach-O two-level
namespaces would bind them only to the defining image's own calls, so a
program would free and reallocate libSystem buffers with the wrong allocator.
Without `interpose`, use `MiMalloc` or the `mi_*` API directly.

When `track-valgrind` and `track-asan` are both enabled by aggregate tooling
builds, Valgrind mode takes precedence.

## Feature Sweep

Run tracking features separately and in the aggregate all-features combination:

```sh
cargo check
cargo check --lib --no-default-features
cargo check --features std
cargo check --features secure
cargo check --features guarded
cargo check --features compare
cargo check --features track-valgrind
cargo check --features track-asan
cargo check --features "track-valgrind track-asan"
cargo check --features "secure guarded std"
cargo check --features "std c-header-macros"
cargo check --features "std c-abi"
cargo check --examples --features std
cargo doc --no-deps --no-default-features
cargo rustc --features interpose --lib --release --crate-type cdylib
cargo check --benches --features bench
cargo check --benches --features "bench compare"
cargo hack check --feature-powerset --exclude-features bench,compare,default,interpose --no-dev-deps
```

The powerset check covers the library/runtime feature combinations. `bench` and
`compare` stay in explicit benchmark-target checks because they exercise
benchmark-only code paths, `interpose` is checked with the explicit cdylib build
command, and `default` is intentionally empty.

Repository examples are `std`-only executable targets and each Rust example in
`Cargo.toml` uses `required-features = ["std"]`. The default no-std contract is
checked through the library build and no-default rustdoc generation, while
doctests and examples are checked explicitly under `std`.
