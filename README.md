# rimalloc

`#![no_std]` Rust allocator with a freestanding kernel backend (`rimalloc::hooks`)
and an optional sealed C / libc-interposition library (`rimalloc-capi`).

## Usage

```rust
use rimalloc::Rimalloc;

#[global_allocator]
static GLOBAL: Rimalloc = Rimalloc;
```

See rustdoc (`cargo doc --open --features std`) and `examples/` for `Heap`,
`Stats`, `Config`, and freestanding `hooks::Platform` usage.

## C API & Interposition (`rimalloc-capi`)

```sh
# Sealed 14-symbol C API (include/rimalloc.h)
cargo build -p rimalloc-capi --release --features c-abi

# Drop-in libc + C++ interposition (LD_PRELOAD / DYLD_INSERT_LIBRARIES)
cargo build -p rimalloc-capi --release --features interpose
```

## Verification

```sh
scripts/check-local.sh
```
