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
| `mi_heap_new` / `mi_heap_destroy` | `Heap::new()` / `drop(heap)` |
| `mi_heap_delete` | None: allocate what must outlive a heap from `Rimalloc` |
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
| `mi_malloc(n)` / `mi_malloc_aligned(n, a)` | `rimalloc_alloc(n, 0)` / `rimalloc_alloc(n, a)` |
| `mi_zalloc(n)` / `mi_zalloc_aligned(n, a)` | `rimalloc_zalloc(n, 0)` / `rimalloc_zalloc(n, a)` |
| `mi_realloc(p, n)` / `mi_realloc_aligned(p, n, a)` | `rimalloc_realloc(p, n, 0)` / `rimalloc_realloc(p, n, a)` |
| `mi_free(p)` / `mi_free_size_aligned(p, n, a)` | `rimalloc_free(p)` / `rimalloc_free_sized(p, n, a)` |
| `mi_usable_size(p)` / `mi_check_owned(p)` | `rimalloc_usable_size(p)` / `rimalloc_owns(p)` |
| `mi_collect(force)` / `mi_stats_get(...)` | `rimalloc_collect(force)` / `rimalloc_stats(&out)` |
| `mi_heap_new()` / `mi_heap_destroy(h)` | `rimalloc_heap_new()` / `rimalloc_heap_destroy(h)` |
| `mi_heap_malloc(h, n)` / `mi_heap_malloc_aligned(h, n, a)` | `rimalloc_heap_alloc(h, n, 0)` / `rimalloc_heap_alloc(h, n, a)` |
| `mi_heap_zalloc(h, n)` / `mi_heap_zalloc_aligned(h, n, a)` | `rimalloc_heap_zalloc(h, n, 0)` / `rimalloc_heap_zalloc(h, n, a)` |
| `mi_heap_realloc(h, p, n)` / `mi_heap_realloc_aligned(h, p, n, a)` | `rimalloc_heap_realloc(h, p, n, 0)` / `rimalloc_heap_realloc(h, p, n, a)` |

For drop-in replacement of standard `malloc`/`free` and C++ `new`/`delete`
without code changes, use the `interpose` artifact with `LD_PRELOAD` (Linux) or
`DYLD_INSERT_LIBRARIES` / static linking (macOS). See [docs/abi.md](abi.md) and
[docs/ffi-linking.md](ffi-linking.md).
