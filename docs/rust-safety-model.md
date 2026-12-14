# Rust Safety Model

`rimalloc` exposes a deliberately minimal five-type Rust public API (`Rimalloc`,
`Heap`, `Stats`, `Config`, `AllocError`) plus the freestanding kernel embedder
interface (`hooks`, `set_platform!`) on `target_os = "none"` /
`--cfg mi_pal="hooks"`.

## Allocation Ownership & Lifetimes

- **`Rimalloc`**: zero-sized global allocator implementing `GlobalAlloc`, plus
  inherent `Allocator`-compatible methods (`allocate`, `allocate_zeroed`,
  `deallocate`, `grow`, `grow_zeroed`, `shrink`), `try_alloc_atomic` /
  `try_alloc_zeroed_atomic`, `usable_size`, `owns`, and `collect`.
  - Allocation/resize methods return `Result<NonNull<[u8]>, AllocError>` rather
    than raw null pointers.
  - Zero-sized layouts return an aligned dangling `NonNull<[u8]>` slice without
    entering the allocator.
  - `deallocate`, `grow`, `grow_zeroed`, `shrink`, and `usable_size` are
    `unsafe` because the caller supplies live pointer provenance and matching
    `Layout`.
  - `try_alloc_atomic` / `try_alloc_zeroed_atomic` are `unsafe` because the
    caller guarantees exclusive access to the calling CPU/thread's local heap
    (no concurrent re-entry onto the same thread context).
- **`Heap`**: thread-owned isolated heap (`!Send`, `!Sync`).
  - Dropping a `Heap` bulk-frees every surviving allocation belonging to it in
    O(pages). Callers must not dereference or free any pointer from that heap
    after it is dropped.
  - `Heap::abandon(self)` transfers surviving allocations to the process main
    heap so they may still be freed individually via `Rimalloc::deallocate`.
- **`Stats` and `Config`**: safe value-returning APIs (`Stats::capture()`
  returns an immutable snapshot; `Config` provides typed getters/setters and
  `reserve_os_memory() -> Result<(), AllocError>`).

## Freestanding / Kernel Embedder (`hooks`)

`hooks::Platform` is an `unsafe trait` because the allocator relies on the
embedder for sound memory ownership, per-CPU/thread `ThreadContext` exclusivity,
IRQ/preemption-safe `lock_enter`/`lock_exit` pairing, and accurate `is_zero`
reporting on `os_alloc`, `os_commit`, and `hooks::add_region`.

## Internal Boundaries & Strict Types

Allocator internals (`src/allocator/`, `src/types/`, `src/internal/`,
`src/pal/`, `src/raw/`) are crate-private. Strict transparent wrapper types in
`src/types/` encode non-null pointers, free-list ownership, page states,
layouts, and atomic ordering without changing hot-path codegen.

See [docs/unsafe-audit.md](unsafe-audit.md) and [docs/rust-style.md](rust-style.md)
for unsafe-code documentation rules and [docs/strict-types.md](strict-types.md)
for internal wrapper design.
