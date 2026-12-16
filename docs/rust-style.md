# Rust Style Guide

This guide defines the Rust-facing style for `rimalloc`.

## Boundary Rule

- **Public Rust API (`src/safe/mod.rs`, `src/lib.rs`):** idiomatic, minimalist
  Rust (`Rimalloc`, `Heap`, `Stats`, `Config`, `AllocError`). Never leak
  `mi_*`, `_mi_*`, C errno codes, or raw allocator metadata pointers into the
  public Rust surface.
- **Sealed C API (`capi/src/lib.rs`, `include/rimalloc.h`):** clean `rimalloc_*`
  C signatures with explicit nullability and opaque handles (`rimalloc_heap_t`).
- **Opt-in interposition (`src/raw/`):** crate-private libc and C++ override
  shims, exported only when `interpose` or `cxx-overrides` is enabled.
- **Platform Abstraction Layer (`src/pal/`):** the sole place where OS/arch
  `cfg` predicates and raw OS declarations live.
- **Allocator Core (`src/allocator/`, `src/internal/`):**
  crate-private implementation using strict transparent wrapper types
  co-located in their owning `src/allocator/` domains to enforce invariants
  without adding hot-path overhead.

## Naming & Error Handling

- Fallible operations return `Result<T, AllocError>` (or `Option<NonNull<u8>>`
  when failure is expected non-error absence such as `try_alloc_atomic`).
- Unchecked invariant constructors use `unsafe fn new_unchecked(...)`.
- Avoid broad `unsafe` blocks; keep each `unsafe` block focused on the exact
  operation requiring it.
- Public `unsafe fn` items document caller obligations in a `# Safety` section.
  Local `// SAFETY:` comments explain non-obvious operation-specific invariants.

## Hot Paths

New wrappers on allocator hot paths must be `#[repr(transparent)]`, inline, and
zero-cost: no hidden allocation, formatting, panics, locks, syscalls, or dynamic
dispatch. Verify hot-path changes against [docs/performance.md](performance.md)
and [docs/strict-types.md](strict-types.md).

## Macros & Traits

- Keep `#[macro_export]` restricted to `set_platform!` (enforced by
  `scripts/check-api-inventory.py`).
- Prefer inherent methods on crate-owned types (`Rimalloc`, `Heap`, `Stats`,
  `Config`) over speculative public traits.
