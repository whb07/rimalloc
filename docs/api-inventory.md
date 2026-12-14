# Public API Inventory

`rimalloc` intentionally keeps its public surface minimal, sealed, and free of
C-mimalloc parity baggage. All allocator internals (`allocator`, `internal`,
`pal`, `raw`, `safe`, `types`) are crate-private.

Checked automatically by `scripts/check-api-inventory.py` against
`docs/api-snapshots/tier-s-u.txt`.

## Crate Root (All Targets)

Exactly five core types are exported at the crate root:

- `Rimalloc`: zero-sized global allocator implementing `core::alloc::GlobalAlloc`
  (`Copy`, `Clone`, `Debug`, `Default`, `Send`, `Sync`), plus inherent
  `Allocator`-style methods (`allocate`, `allocate_zeroed`, `deallocate`,
  `grow`, `grow_zeroed`, `shrink`), lock-free `try_alloc_atomic` /
  `try_alloc_zeroed_atomic`, `usable_size`, `owns`, and `collect`.
- `Heap`: thread-owned isolated heap (`!Send`, `!Sync`, `Debug`, `Drop`).
  Provides `new`, `allocate`, `allocate_zeroed`, `deallocate`, `grow`,
  `grow_zeroed`, `shrink`, `owns`, `collect`, and `abandon`. Dropping a `Heap`
  bulk-frees all surviving allocations belonging to it in O(pages); calling
  `abandon` transfers surviving allocations to the main heap.
- `Stats`: immutable `#[non_exhaustive]` point-in-time snapshot (`Copy`,
  `Clone`, `Debug`, `Default`, `PartialEq`, `Eq`, `Hash`) captured via
  `Stats::capture()`, exposing `reserved_bytes`, `peak_reserved_bytes`,
  `committed_bytes`, `peak_committed_bytes`, `pages_active`, `pages_abandoned`,
  `arena_count`, and `active_threads`.
- `Config`: process-wide runtime tuning controls (`purge_delay_ms`,
  `eager_commit`, `allow_large_os_pages`, `allow_thp`, `show_errors`,
  `show_stats_on_exit`, and `reserve_os_memory`).
- `AllocError`: allocation or reservation failure error (`Copy`, `Clone`,
  `Debug`, `PartialEq`, `Eq`, `Hash`, `Display`, `core::error::Error`).

## Freestanding / Kernel Embedder (`target_os = "none"` or `--cfg mi_pal="hooks"`)

When the `hooks` backend is selected, the crate root additionally exports:

- `hooks`: embedder interface module containing:
  - `hooks::Platform`: unsafe trait implemented by the kernel/runtime
    (`thread_context`, `PAGE_SIZE`, `MIN_ARENA_SIZE`, `ADDRESS_BASE`,
    `VIRTUAL_ADDRESS_BITS`, `CAN_DECOMMIT`, `os_alloc`, `os_free`,
    `os_decommit`, `os_commit`, `lock_enter`, `lock_exit`, `relax`, `clock_ms`,
    `entropy`, `diagnostic`, `abort`).
  - `hooks::ThreadContext`: opaque per-CPU/thread allocator state.
  - `hooks::OsAllocation`: page-aligned allocation descriptor returned by
    `Platform::os_alloc`.
  - `hooks::SingleThreaded`: convenience static context for single-core images.
  - `hooks::init`, `hooks::add_region`, `hooks::thread_exit`,
    `hooks::try_alloc_atomic`, `hooks::try_alloc_zeroed_atomic`.
  - `hooks::MAX_VIRTUAL_ADDRESS_BITS`, `hooks::MIN_ARENA_SIZE_FLOOR`,
    `hooks::MAX_ARENA_SIZE_FLOOR`.
- `set_platform!`: the sole `#[macro_export]` macro in the crate; wires the
  embedder's `hooks::Platform` implementation to the allocator backend.

## Hidden Internal Bridges

Three `#[doc(hidden)]` crate-root modules exist strictly for workspace glue and
are not public API:

- `__artifact`: internal panic-abort bridge for `#![no_std]` `rimalloc-capi`
  artifacts.
- `__capi`: internal bridge consumed by the workspace `rimalloc-capi` crate.
- `__bench`: benchmark fixture hooks gated on `feature = "bench"` (and
  `bench-diagnostics` for page-batch fixtures).

## Sealed C ABI (`rimalloc-capi` + `include/rimalloc.h`)

The optional `rimalloc-capi` workspace crate exports the 14-symbol `rimalloc_*`
C API (`include/rimalloc.h`) under `--features c-abi`, and adds libc + C++
interposition symbols under `--features interpose`. See [docs/abi.md](abi.md).
