# ABI and Symbol Hygiene Policy

`rimalloc` separates the Rust library from C/C++ shared and static artifacts:

- **Default Rust `rlib` (`rimalloc`):** exports **0** unmangled C, libc, or C++
  symbols. Linking `rimalloc` as a normal Rust crate never leaks allocator
  symbols into the host binary or other FFI libraries.
- **Sealed C library (`rimalloc-capi --features c-abi`):** exports **only** the
  14 `rimalloc_*` symbols declared in `include/rimalloc.h`.
- **Drop-in interposition library (`rimalloc-capi --features interpose`):**
  exports the 14 `rimalloc_*` symbols plus the exact platform libc and Itanium
  C++ allocator override allowlist (or, on macOS, registers the SDK malloc zone
  and `__DATA,__interpose` table while keeping only the 14 `rimalloc_*` symbols
  globally exported).

## Sealed 14-Symbol C API (`include/rimalloc.h`)

| Symbol | Purpose |
| --- | --- |
| `rimalloc_malloc` | Allocate `size` bytes |
| `rimalloc_calloc` | Allocate zeroed `count * size` bytes (overflow-checked) |
| `rimalloc_realloc` | Resize an existing allocation |
| `rimalloc_aligned_alloc` | Allocate `size` bytes with power-of-two `alignment` |
| `rimalloc_free` | Free a pointer (null is a no-op) |
| `rimalloc_usable_size` | Query usable byte capacity of a live pointer |
| `rimalloc_owns` | Query whether a pointer belongs to `rimalloc` |
| `rimalloc_collect` | Reclaim unused pages/arenas (`force = true` purges eagerly) |
| `rimalloc_heap_new` | Create a thread-owned isolated heap |
| `rimalloc_heap_destroy` | Bulk-free all allocations in a heap and destroy it |
| `rimalloc_heap_alloc` | Allocate `size` bytes from a specific heap |
| `rimalloc_heap_alloc_aligned` | Aligned allocation from a specific heap |
| `rimalloc_stats_get` | Populate a fixed `rimalloc_stats_t` snapshot |
| `rimalloc_version` | Return allocator version integer |

## Linker Export Enforcement

`build.rs` defines three explicit symbol allowlists (`RIMALLOC_CAPI_EXPORTS`,
`LINUX_LIBC_EXPORTS`, `ITANIUM_CXX_EXPORTS`) and generates:

- Linux / ELF: `--version-script` marking only the selected allowlist `global:`
  and every other symbol `local: *;`.
- macOS / Mach-O: `-exported_symbols_list` exporting only `_rimalloc_*` (with
  C/C++ interposition routed through Mach-O `__DATA,__interpose` and libmalloc's
  default zone).

Internal statics (`__rimalloc__mi_theap_empty`, `__rimalloc_cpu_stosb_max`),
C/C++ helper shims (`src/track_shim.c`, `src/cxx_new_shim.cpp`,
`src/macos_interpose.c`), and `capi`'s `rust_eh_personality` stub are all
compiled with hidden visibility so they never leak out of shared libraries.

## Verification

```sh
scripts/check-symbols.py
scripts/check-ffi-boundary.py
```

- `scripts/check-symbols.py` inspects the default Rust `rlib` (asserting 0
  unmangled exports) and builds `rimalloc-capi` `c-abi` and `interpose` shared
  libraries to assert exact export-set equality and run a C consumer smoke test.
- `scripts/check-ffi-boundary.py` verifies that `#[unsafe(no_mangle)]`,
  `#[unsafe(export_name = ...)]`, and export assembly appear only in classified
  boundary files (`capi/src/lib.rs`, `src/raw/`, `src/pal/`, and opt-in
  `src/allocator/bench_diagnostics.rs`).
