# Migration Guide from C mimalloc

`rimalloc` does not mirror mimalloc's 200+ `mi_*` C symbol surface. Instead,
it ships a five-type Rust API (`Rimalloc`, `Heap`, `Stats`, `Config`,
`AllocError`), a sealed 14-symbol `rimalloc_*` C API (`include/rimalloc.h`), and
drop-in `LD_PRELOAD` / `DYLD_INSERT_LIBRARIES` libc + C++ interposition via
`rimalloc-capi`.

## Rust Migration

| C mimalloc / old pattern | `rimalloc` Rust API |
| --- | --- |
| `#[global_allocator]` | `#[global_allocator] static GLOBAL: Rimalloc = Rimalloc;` |
| `mi_malloc` / `mi_zalloc` / `mi_malloc_aligned` | `Rimalloc.allocate(layout)` / `Rimalloc.allocate_zeroed(layout)` |
| `mi_realloc` / `mi_rezalloc` / `mi_realloc_aligned` | `Rimalloc.grow(...)` / `Rimalloc.grow_zeroed(...)` / `Rimalloc.shrink(...)` |
| `mi_free` | `Rimalloc.deallocate(ptr, layout)` |
| `mi_usable_size` / `mi_is_in_heap_region` | `Rimalloc.usable_size(ptr)` / `Rimalloc.owns(ptr)` |
| `mi_collect` | `Rimalloc.collect(force)` |
| `mi_heap_new` / `mi_heap_destroy` / `mi_heap_delete` | `Heap::new()` / `drop(heap)` / `heap.abandon()` |
| `mi_option_get` / `mi_option_set` / `mi_reserve_os_memory` | `Config::*` typed getters/setters and `Config::reserve_os_memory(...)` |
| `mi_stats_get` | `Stats::capture()` |
| Lock-free IRQ / atomic fast-path allocation | `Rimalloc.try_alloc_atomic(layout)` / `Rimalloc.try_alloc_zeroed_atomic(layout)` |

## C & C++ Migration (`rimalloc-capi` + `include/rimalloc.h`)

Build the C library explicitly via `rimalloc-capi`:

```sh
# 14-symbol sealed C API (rimalloc_*)
cargo build -p rimalloc-capi --release --features c-abi

# Drop-in libc malloc/calloc/realloc/free + C++ operator new/delete interposition
cargo build -p rimalloc-capi --release --features interpose
```

| C mimalloc call | `include/rimalloc.h` (`rimalloc-capi`) |
| --- | --- |
| `mi_malloc` / `mi_calloc` / `mi_realloc` / `mi_free` | `rimalloc_malloc` / `rimalloc_calloc` / `rimalloc_realloc` / `rimalloc_free` |
| `mi_malloc_aligned` | `rimalloc_aligned_alloc` |
| `mi_usable_size` / `mi_is_in_heap_region` | `rimalloc_usable_size` / `rimalloc_owns` |
| `mi_collect` | `rimalloc_collect` |
| `mi_heap_new` / `mi_heap_destroy` / `mi_heap_malloc` / `mi_heap_malloc_aligned` | `rimalloc_heap_new` / `rimalloc_heap_destroy` / `rimalloc_heap_alloc` / `rimalloc_heap_alloc_aligned` |
| `mi_stats_get` / `mi_version` | `rimalloc_stats_get` / `rimalloc_version` |

For drop-in replacement of standard `malloc`/`free` and C++ `new`/`delete`
without code changes, use the `interpose` artifact with `LD_PRELOAD` (Linux) or
`DYLD_INSERT_LIBRARIES` / static linking (macOS). See [docs/abi.md](abi.md) and
[docs/ffi-linking.md](ffi-linking.md).
