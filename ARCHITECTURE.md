# Architecture

`rimalloc` pairs a five-type, zero-export, `#![no_std]` Rust public API with a
high-performance page/arena allocator core, a single-seam Platform Abstraction
Layer (`src/pal/`), and a separate C/interposition artifact crate (`capi/`).

## Layers

- **Public Rust API (`src/safe/mod.rs`, re-exported by `src/lib.rs`):**
  Exposes exactly five core types: `Rimalloc`, `Heap`, `Stats`, `Config`, and
  `AllocError`. Minimal runtime `[dependencies]` (`faststrings` only) and zero
  unmangled C exports in default `rlib` builds.
- **Embedder Interface (`src/pal/backend/hooks.rs`):**
  On `target_os = "none"` or `--cfg rimalloc_pal="hooks"`, the crate root also exports
  `rimalloc::hooks` and `rimalloc::set_platform!` so kernels and bare-metal
  runtimes can supply per-CPU/thread contexts, memory regions or page
  allocators, IRQ/preemption-safe `lock_enter`/`lock_exit` hooks, and optional
  `os_decommit`/`os_commit`.
- **Sealed C API & Interposition (`capi/` + `src/raw/`):**
  `capi/src/lib.rs` builds `librimalloc.{so,dylib,a}` with a 14-symbol
  `rimalloc_*` C API (`include/rimalloc.h`) routed through crate-root
  `#[doc(hidden)] pub mod __capi`. Crate-private `src/raw/` holds opt-in
  libc/C++ interposition shims (`interpose`, `cxx-overrides`) that are only
  exported when explicitly enabled. `build.rs` emits strict ELF
  `--version-script` and Mach-O `-exported_symbols_list` allowlists.
- **Allocator Core (`src/allocator/`, `src/internal/`):**
  Crate-private domain-organized page/arena/thread-heap implementation, strict
  invariant-carrying wrapper types (co-located in their owning `src/allocator/`
  domains), atomics, bitmaps, and statistics. Contains zero OS/arch `cfg`
  predicates (`scripts/check-layer-boundaries.py` enforces a ceiling of 0).
- **Platform Abstraction Layer (`src/pal/`):**
  The sole layer that knows the target OS or CPU. Selects one backend (`linux`,
  `apple`, `freebsd`, `windows`, or `hooks`) and exposes it to the core through
  `src/pal/contract.rs`.

## Boundary Rules

- `src/safe/mod.rs` may call allocator internals only through the narrow set of
  reviewed backend modules enforced by `scripts/check-layer-boundaries.py`.
- `scripts/check-api-inventory.py` locks the crate-root public surface to the
  five core types (`Rimalloc`, `Heap`, `Stats`, `Config`, `AllocError`) plus
  `hooks`/`set_platform!` on freestanding targets, with `faststrings` as the
  sole runtime dependency.
- `scripts/check-ffi-boundary.py` restricts `#[unsafe(no_mangle)]`,
  `#[unsafe(export_name = ...)]`, and inline export assembly to classified
  boundary files.
- `scripts/check-symbols.py` verifies 0 unmangled exports in the default `rlib`
  and exact export allowlists on built `rimalloc-capi` shared libraries.

## Maintainer Map

| Concern | Owning code |
|---|---|
| Public Rust API (`Rimalloc`, `Heap`, `Stats`, `Config`, `AllocError`) | `src/safe/mod.rs`, `src/lib.rs` |
| Sealed 14-symbol C API & header | `include/rimalloc.h`, `capi/src/lib.rs`, `src/lib.rs` (`__capi`) |
| Opt-in libc / C++ interposition shims | `src/raw/` (`libc_unix.rs` with the x86_64 fast-path assembly, `posix.rs`, `bootstrap.rs`, `cxx.rs`, `macos_interpose.rs`, `msvc.rs`), `build.rs` |
| Allocation & aligned allocation | `src/allocator/alloc.rs`, `src/allocator/alloc/` (`aligned.rs`, `guarded.rs`, `realloc.rs`) |
| Free routing & abandoned reclaim | `src/allocator/free.rs`, `src/allocator/free/` (`abandoned.rs`, `padding.rs`, `validation.rs`) |
| Blocks & atomic free-list protocol | `src/allocator/block.rs`, `src/allocator/block/` (`atomic.rs`, `padding.rs`) |
| Page lifecycle, queues & state model | `src/allocator/page.rs` and `src/allocator/page/` |
| Arena lifecycle, purge & OS memory | `src/allocator/arena.rs` and `src/allocator/arena/` |
| Heaps & thread-local heaps | `src/allocator/heap.rs`, `src/allocator/thread_heap.rs`, `src/allocator/thread_local.rs` |
| Process, thread, TLS & subprocess init | `src/allocator/init.rs` and `src/allocator/init/` |
| Options (typed readers in `options/typed.rs`; raw storage private to `options/`) & statistics internals | `src/allocator/options.rs`, `src/allocator/options/`, `src/allocator/stats.rs` |
| OS memory policy & page map | `src/allocator/os.rs`, `src/allocator/page_map.rs` |
| Shared scalar, layout, pointer & memid types | `src/allocator/{config,layout,memid,ptr,scalar}.rs` |
| Platform abstraction & kernel hooks | `src/pal/contract.rs`, `src/pal/backend/`, `src/pal/sys/` |

See [docs/api-inventory.md](docs/api-inventory.md), [docs/abi.md](docs/abi.md),
[docs/performance.md](docs/performance.md), and [docs/platforms.md](docs/platforms.md).
