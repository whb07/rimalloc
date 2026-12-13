# Platform Abstraction Layer and no-std Specification

Status: implemented on branch `pal-no-std`, phases 0 to 6. Baseline: commit
`c77097f5`, Rust 1.92.0, 2026-12-12. Section 14 records what was verified, what
was not, and where the implementation departs from the plan; the sections
before it have been brought in line with the code.

This document is normative for the platform layer.

## 1. Goal

rimalloc becomes a `#![no_std]` allocator on every target it supports, with a
single platform abstraction layer (the PAL) between the allocator core and
whatever is underneath it.

Three outcomes define done:

1. **no-std is the default everywhere.** The crate never links Rust `std`
   unless the `std` feature or a test build asks for it, on any target.
2. **One seam.** Every operating-system and architecture decision is made once,
   inside `src/pal/`. The allocator core contains no OS or architecture
   predicates and calls one contract.
3. **It runs with no OS.** On `target_os = "none"` an embedder supplies a small
   set of hooks (a per-thread context pointer, thread exit notice, and memory)
   and gets the same allocator.

Where the OS or CPU offers something better (native thread-local storage, a
real mutex, huge pages, NUMA, SIMD copy), the backend for that target uses it.
The contract describes capabilities; backends are free to implement them with
the fastest mechanism the target has.

## 2. Terms

| Term | Meaning |
|---|---|
| Core | `src/allocator/`, `src/internal/`, `src/types/`, `src/safe/`. Allocator logic, internal helpers, and typed safe wrappers. |
| Tier U / R | `src/ffi/callbacks.rs` (`unsafe_callbacks`), `src/raw/`, `src/ffi/abi.rs`, `src/ffi/headers.rs`. Rust-callable unsafe callback and raw `mi_*` facades; `no_std` on every backend. |
| PAL | `src/pal/`. The only code that knows which OS or CPU it is on. |
| Backend | One PAL implementation: `linux`, `apple`, `freebsd`, `windows`, `hooks`. |
| Hosted | A target with an OS and a C runtime (Linux, Android, FreeBSD, macOS, Windows). |
| Freestanding | A target with no OS: `target_os = "none"`. |
| Embedder | The kernel, unikernel, hypervisor or firmware that links rimalloc on a freestanding target and implements the hooks. |
| Tier C | The C ABI artifact and interposition surface: `c-abi`, `cxx-overrides` and `interpose` features, `malloc`/C++ symbol aliases (`src/raw/macros.rs`), the C/C++ shims (`src/cxx_new_shim.cpp`, `src/macos_interpose.c`, `src/track_shim.c`), C artifact panic/personality glue, and `build.rs` link glue. Hosted only. |

"no-std" is used in three strengths in this document. They are different
properties and are tracked separately:

| Level | Property | Target state |
|---|---|---|
| L1 | Does not link Rust `std` | All backends, by default |
| L2 | Does not need a C compiler to build | All backends, unless a Tier C or C-tracking feature (`track-valgrind`, `track-asan`) is on |
| L3 | Does not need an OS or C library at run time | `hooks` backend only |

Hosted backends keep calling the system C library. That does not conflict with
L1 or L2 and is not something this spec removes; see section 9.

## 3. Where the tree was at the baseline

### 3.1 What compiles

`cargo check --lib`, Rust 1.92.0, cross-checked from an aarch64 macOS host.
The freestanding `std` column was run for `x86_64-unknown-none` only.

| Target | no features | `--features std` |
|---|---|---|
| `aarch64-apple-darwin`, `x86_64-apple-darwin` | ok | ok |
| `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu` | ok | ok |
| `aarch64-unknown-linux-musl` | ok | ok |
| `x86_64-unknown-linux-musl` | fails | ok |
| `riscv64gc-unknown-linux-gnu` | fails | ok |
| `i686-unknown-linux-gnu` | fails | fails |
| `aarch64-linux-android` | fails | fails |
| `x86_64-unknown-freebsd` | fails | fails |
| `x86_64-pc-windows-msvc` | fails (80 errors) | fails (80 errors) |
| `wasm32-wasip1` | fails | fails |
| `x86_64-unknown-none`, `aarch64-unknown-none`, `thumbv7em-none-eabihf` | fails | fails |

### 3.2 Why

| # | Finding | Evidence |
|---|---|---|
| F1 | `no_std` is applied only on Linux | `src/lib.rs:207` gates the attribute on `target_os = "linux"` |
| F2 | The `std` feature selects a backend instead of adding capability | On Linux it swaps thread-local storage from the C `__thread` shim to `thread_local!`; off Linux it is ignored |
| F3 | Non-test code uses `thread_local!` | Six sites: `src/platform/mod.rs:136`, `src/allocator/init/tls.rs:57` and `:240`, `src/allocator/threadlocal.rs:106`, `src/allocator/options/diagnostics.rs:102`, `src/platform/emscripten.rs:42`. The thread-id fallback at `tls.rs:240` is why x86_64 musl and riscv64 fail without `std` |
| F4 | Linux no-std builds need a C compiler | `build.rs` compiles `src/tls_shim.c` and `src/tls_recurse_shim.c` whenever `std` is off |
| F5 | Three backends use `std` unconditionally | `src/platform/windows.rs` (`std::sync::Once`, `std::env`, `std::io`), `wasi.rs`, `emscripten.rs` |
| F6 | The library defines `#[panic_handler]` and `rust_eh_personality` | `src/lib.rs:386-404`. A no-std binary with its own handler cannot link against rimalloc |
| F7 | No single seam | OS predicates: 336 inside `src/platform/`, 316 outside it across 27 files. Thread-local storage, thread id and locks are selected inline in `platform/mod.rs`, `init/tls.rs`, `threadlocal.rs` and `internal/atomic.rs` |
| F8 | Selection arms are kept exhaustive by hand | The same multi-line predicate is repeated per function; F3 is one arm that fell through |
| F9 | The build profile selects the lock on Linux | `src/internal/atomic.rs:52`: pthread mutex in release, spinlock in debug. Debug tests never exercise the release lock |
| F10 | Hand-written C library facts, keyed on OS only, with catch-all arms | `src/platform/unix.rs`. Checked against the `libc` crate: Android `_SC_PAGESIZE`/`_SC_PHYS_PAGES` are 39/98, the code uses 30/85; FreeBSD gets wrong `_SC_PAGESIZE`, `EAGAIN`, `ENOSYS`, `EOVERFLOW`, `CLOCK_MONOTONIC`; `pthread_mutex_t` is declared as 40 bytes but is 48 on aarch64 glibc |
| F11 | `build.rs` is target-aware only for macOS | It calls `cc` and `ar` directly; a cross-built Linux no-std build compiles the TLS shim for the host |
| F12 | 32-bit paths are dead | `i686` and `wasm32` fail in the 32-bit arms of `page_map.rs`, `internal/mod.rs`, `platform/os.rs` |
| F13 | There is no freestanding backend | Nothing provides pages, a per-thread pointer, or thread exit notice without an OS |
| F14 | Thread-pointer reads and SIMD/CPUID paths are assumed available | `fs:0` and `tpidr_el0` are read as the thread id in `platform/mod.rs` and `raw/macros.rs`; `src/internal/memcpy.rs` uses SSE2 unconditionally and probes AVX2 via `cpuid`/`xgetbv` at run time (emitting un-inlined stack-spill calls on `x86_64-unknown-none`, where `sse2` is off); `src/allocator/init/cpu.rs` runs `cpuid`. None of these assumptions is valid for a kernel-style target |
| F15 | The page map allocates straight from the OS and assumes lower-half user addresses | `src/allocator/page_map.rs:645` (top-level map + `sub0`) and `:785` (lazy 64 KiB submaps for addresses `>= 512 MiB`) call the OS allocator directly, and `PageMapLocation` rejects higher-half kernel pointers (`>= 2^47` on x86_64, `>= 2^48` on aarch64); `src/allocator/arena_meta.rs:237` also falls back to `_mi_os_alloc` if called before an arena exists. A fixed-region or higher-half kernel mode cannot rely on `mi_manage_os_memory` alone |

Outside `src/platform/`, Core has one non-Unix `alloc`/`std` leak
(`CStr::to_string_lossy` in `src/ffi/libc.rs:263` under `not(unix)`) and direct
`extern "C"` declarations for `abort`, `dprintf`, `stdout`/`stderr`, `dlsym`,
`realpath`, `pathconf` and `vsnprintf` (`diagnostics.rs`, `cxx_new.rs`,
`string_path.rs`, `ffi/libc.rs`) that must be removed or routed through the PAL.

## 4. Non-goals

- Removing the system C library from hosted backends. It is permitted there.
- 32-bit targets, including WebAssembly. They are rejected at compile time
  (section 5). mimalloc's arena geometry and this port's 64-bit atomics in
  about 15 core files make them a separate project.
- Changing allocator behaviour, public C ABI, layouts or symbol names. This is
  a re-layering. Any phase that changes behaviour says so and carries its own
  evidence.
- Promoting any target to "maintained" in the sense of `docs/platforms.md`.
  That checklist still applies per target and is separate from this work.

## 5. Target coverage

Coverage levels here describe what the PAL must build and test. They do not
change the maintained-target policy in `docs/platforms.md`.

| Level | Targets | Requirement |
|---|---|---|
| Gated | `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`, `aarch64-apple-darwin`, `x86_64-apple-darwin` | Builds with no features and with `std`, and its tests have been run (section 14.1). CI tests the two glibc Linux targets and aarch64 macOS; for the musl targets and x86_64 macOS it builds the library and the bindings checks only |
| Gated (build) | `x86_64-unknown-none`, `aarch64-unknown-none` | Builds with no features in CI. Behaviour is tested through the `hooks` backend forced on a host (section 7.5) |
| Ported, not yet gated | `x86_64-pc-windows-msvc`, `aarch64-pc-windows-msvc`, `riscv64gc-unknown-linux-gnu`, `aarch64-linux-android`, `x86_64-unknown-freebsd` | Builds with no features and with `std`, and its bindings verify at compile time. Joins the gated set when its tests run in CI |
| Rejected | Everything else, including all 32-bit targets, WASI and Emscripten | `compile_error!` pointing at this document |

Rule: a target is either selected by exactly one backend or rejected with one
clear error. There is no catch-all arm that compiles "something" for an
unknown target.

## 6. Architecture

### 6.1 Layers

```text
   Tier S / U / R   safe facade, unsafe callbacks, raw facade   (all backends)
   Tier C           C ABI artifact glue and interposition       (hosted only)
        |
        v
   Core             allocator, internal, types, safe      no OS or arch predicates
        |
        v   one contract, upstream prim names
   PAL              src/pal/mod.rs selects one backend
        |
   +----+--------+-----------+-----------+-----------+
   linux       apple      freebsd     windows      hooks
   |             |           |           |           |
   shared building blocks: tls/*, lock/*, arch/*, sys/*
        |
        v
   kernel + C runtime                    embedder
```

Dependency rule: Core depends on the PAL contract. The PAL does not call back
into Core except through the small set of lifecycle entry points the contract
names (thread done, fork prepare/parent/child, process init/done) and
`tls::elf`'s static assembly relocations to Core's immutable empty-state
sentinels (`_mi_theap_empty`, `mi_thread_locals_empty`).

### 6.2 Directory layout

```text
src/pal/
  mod.rs          backend selection; re-exports the contract under upstream prim names
  contract.rs     capability traits, capability constants, ThreadSlot
  posix.rs        the POSIX calls the hosted Unix backends share, over `sys`
  backend/
    linux.rs      glibc, musl and bionic: tls::elf (pthread_key on bionic) + lock::futex + sys::linux
    apple.rs      tls::darwin_tsd + lock::unfair + sys::apple
    freebsd.rs    tls::elf + lock::futex (on _umtx_op) + sys::freebsd
    windows.rs    tls::windows_teb + lock::srw + sys::windows
    hooks.rs      tls::context + lock::spin + embedder symbols; the public `hooks` API
  tls/
    elf.rs        assembly-defined TLS block, initial-exec access (section 7.1)
    darwin_tsd.rs fixed TSD slots 108/109 + lazy pthread keys for cold slots
    pthread_key.rs five lazy pthread keys (bionic)
    lazy_key.rs   a pthread key created on first use, shared by the two above
    windows_teb.rs TEB self-pointer thread id + TlsAlloc slots read from the TEB
    context.rs    embedder-supplied per-thread context (section 7.5)
    std_tls.rs    `thread_local!`; compiled only under Miri
  lock/
    futex.rs  unfair.rs  srw.rs  spin.rs
  arch/
    x86_64.rs (+ x86_64/memcpy.rs)  generic.rs   copy, fill, cpuid, PIC static access
  sys/
    linux.rs  apple.rs  freebsd.rs  windows.rs   the only files that declare OS symbols
  tests.rs, tests/  contract tests, per-OS bindings checks, the hosted hooks platform
```

`posix.rs` is not a backend: `backend/linux.rs`, `apple.rs` and `freebsd.rs`
each include it, and it reaches the including backend's `sys`. It holds what
those systems do identically (`mmap` and friends, the thread-exit key, the
environment scan, `stderr`); anything that differs stays in the backend file.
aarch64 needs no hand-written code beyond the TLS sequences, so it uses
`arch/generic.rs`.

`src/allocator/os.rs` is the translation of upstream `os.c`: OS-neutral policy
on top of the primitives, part of Core. The pure-Rust string and fixed-buffer
formatting helpers live in `src/internal/cstr.rs`. The crate-internal aliases
`crate::os` and `crate::prim` (now the PAL) are kept so translated call sites
do not churn. `src/platform/` no longer exists.

### 6.3 Selection

There is one selection, of the backend, in `src/pal/mod.rs`. It is written as a
first-match-wins chain so arms cannot overlap and cannot be forgotten. `core::cfg_select!`
is not stable on 1.92.0, so the crate carries a small local macro of the same
shape (no new dependency).

Order of the chain:

1. `mi_pal = "hooks"` (explicit override) or `target_os = "none"` -> `hooks`
2. Linux on glibc or musl (x86_64, aarch64), glibc riscv64, or Android aarch64 -> `linux`
3. macOS (x86_64, aarch64) -> `apple`
4. FreeBSD x86_64 -> `freebsd`
5. Windows MSVC (x86_64, aarch64) -> `windows`
6. otherwise -> `compile_error!`

The architecture module is a second, two-arm selection in the same file:
x86-64 with SSE2 -> `arch/x86_64.rs`, anything else -> `arch/generic.rs`.

A separate, crate-level `compile_error!` rejects `target_pointer_width` other
than 64. Because `compile_error!` does not stop `rustc` from type-checking
sibling modules, `src/lib.rs` gates the internal module tree on the supported
64-bit target predicate so an unsupported target emits **only** the single
`compile_error!` required by G2.

The override is a compiler cfg, `--cfg mi_pal="hooks"`, not a Cargo feature.
Selecting a backend is not additive, and Cargo features must be. `mi_pal` is
declared in `[lints.rust] unexpected_cfgs` and `build.rs` `rustc-check-cfg`
next to the existing `mi_*` cfgs.
Its purpose is to run the freestanding backend on a hosted CI machine, and to
let custom OS targets that do not report `target_os = "none"` opt in.

Each backend chooses its own building blocks. Thread-local storage and the lock
are consequences of the backend, not independent axes, with one exception:
under `cfg(miri)` a hosted backend substitutes `tls::std_tls` and `lock::spin`,
because Miri cannot execute inline assembly or foreign lock calls.

### 6.4 Where predicates may appear

| Predicate kind | Allowed in |
|---|---|
| `target_os`, `target_vendor`, `target_env`, `target_family`, `unix`, `windows` | `src/pal/` and Tier C only |
| `target_arch`, `target_feature` | `src/pal/arch/`, `src/pal/tls/`, `src/pal/sys/`, and Tier C fast-override assembly only |
| `target_pointer_width`, `target_endian`, `target_has_atomic` | Anywhere (data-model facts, not platform choices) |
| `feature = "std"` | Only to add items (section 8.2) |
| `debug_assertions` | Assertions and debug fill only; never to select an implementation |
| `miri` | `src/pal/`, tests, and the Miri provenance model in `src/types/` and `src/internal/` (instrumentation, not platform selection) |

Core asks the PAL questions through capability constants or PAL calls instead of
testing the target, for example `pal::HAS_ADDRESS_BASE` rather than
`cfg!(target_os = "none")`. The constants are `TLS_INIT_AS_NULL`,
`TLS_LAZY_COLD_SLOTS`, `HAS_ADDRESS_BASE`, `CAN_DECOMMIT`,
`HAS_FOREIGN_POINTERS`, `HAS_TRANSPARENT_HUGE_PAGES`,
`ALLOW_THP_BY_DEFAULT`, `PAGEMAP_COMMIT_BY_DEFAULT`,
`ARENA_RESERVE_KIB_BY_DEFAULT`, `GETENV_DURING_PRELOAD` and
`RANDOM_BUF_DURING_HEAP_INIT`; each is an associated constant with a default in
`contract.rs`. Existing x86_64/Linux inline assembly and SIMD/CPUID
helpers in `src/internal/` (`memcpy.rs`, `bits.rs`, `mod.rs`) and
`src/allocator/` (`init/cpu.rs`, `init/subproc.rs`, `init.rs`,
`arena/abandoned.rs`) move into `src/pal/arch/` (or Tier C for
`mi_c_malloc_fast` entry stubs) so Core has zero architecture predicates without
losing Linux x86_64 hot-path codegen (G9).

## 7. The PAL contract

The contract is the existing upstream primitive set (`prim.h`) plus the pieces
that are currently selected inline. Core call sites keep the upstream names
(`_mi_prim_alloc`, `_mi_prim_commit`, ...); `src/pal/mod.rs` forwards each to
the selected backend with `#[inline(always)]` wrappers (keeping
`#[cfg_attr(mi_internal_c_probe, unsafe(no_mangle))] unsafe extern "C"` on the
memory primitives probed directly by `scripts/check-unix-syscall-parity.py` and
`scripts/check-behavioral-parity.py`). Keeping the names keeps the diff against
upstream readable.

Each capability is a trait in `contract.rs`, implemented by a zero-sized type
per backend. The traits exist for one reason: a backend that omits or mistypes
an operation fails to compile, on every target, instead of falling through to a
default arm. Dispatch is static and inlinable. There are no trait objects.

Signatures below show obligations. Exact spelling is settled in the phase that
introduces each one.

### 7.1 Per-thread state

The allocator needs five words per thread:

| Slot | Holds | Initial value |
|---|---|---|
| `TheapDefault` | Default thread heap | Address of the empty-heap sentinel |
| `TheapCached` | Most recently used thread heap | Address of the empty-heap sentinel |
| `TheapMain` | This thread's heap in the main heap | Null |
| `ThreadLocals` | Dynamic thread-local table | Address of the empty table |
| `Recurse` | Diagnostic output recursion flag | Zero |

Contract:

```rust
pub(crate) trait Tls {
    /// True if slots start as null; Core maps null to the slot's sentinel where needed.
    const INIT_AS_NULL: bool;
    /// True if a cold slot is backed by a key created on its first non-null `set`.
    const LAZY_COLD_SLOTS: bool = false;
    fn get<const SLOT: usize>() -> *mut c_void;
    fn set<const SLOT: usize>(value: *mut c_void);
    /// False only while a lazy cold slot has never been set on any thread.
    fn slot_exists<const SLOT: usize>() -> bool { true }
    /// Releases backend-owned process-wide TLS keys during destructive teardown.
    fn process_done() {}
    fn thread_id() -> mi_threadid_t;
}
```

`LAZY_COLD_SLOTS` and `slot_exists` let Core, not the backend, decide when to
avoid a cold slot (the slot-108 fast path for `TheapMain`, no `Recurse` key
while the process is loading), so no backend calls back into Core.

`get` and `set` are raw word accessors: they read and write the stored word
without mapping null to Core sentinels, because different slots have different
initial values and Core requires both raw nullable reads (`_mi_theap_default_raw`,
and nullable `_mi_theap_cached` when `INIT_AS_NULL` is true) and sentinel-mapped
reads.

Obligations on every backend:

- Hot-path slots (`TheapDefault`, `TheapCached`) never allocate, never take a
  lock, never call a function that can re-enter the allocator, and compile to
  direct TCB/TSD/TEB loads. This holds on the first access on a new thread and
  during thread teardown.
- Cold slots (`TheapMain`, `ThreadLocals`, `Recurse`) never call back into
  `malloc`/`calloc` or re-enter the allocator. They live in the same 64-byte
  fixed-offset block on `elf` and `context`, in `TlsAlloc`/TEB slots on
  `windows_teb`, and in lazy `pthread_key_t` slots (`DarwinPthreadSlot`) on
  `darwin_tsd` (which keeps only the two retired ObjC GC fixed TSD slots 108 and
  109, preserves the slot-108 fast-path check for `TheapMain`, and skips
  `Recurse` key creation while `_mi_preloading()`).
- `thread_id` is unique among live threads, stable for the thread's life,
  greater than 1, has its low two bits clear, and is never
  `MI_THREADID_ABANDONED_MAPPED`.
- A backend that cannot start slots non-null sets `INIT_AS_NULL = true`. On a
  backend with `INIT_AS_NULL = false`, clearing `TheapDefault`, `TheapCached` or
  `ThreadLocals` writes the slot's sentinel address and **never** writes null,
  preserving the no-null-check invariant on the fast allocation paths.

#### ELF backend: assembly-defined thread-local storage

Stable Rust has no thread-local attribute without `std`, and `thread_local!`
cannot be copied: the macro is a wrapper around the unstable `#[thread_local]`
compiler attribute. What can be written in stable Rust is the thing the
attribute produces: a symbol in the thread-local section and an access sequence
relative to the thread pointer.

Definition, in `global_asm!`:

- One block, 8 words (64 bytes, one cache line), in `.tdata`, aligned to 8.
- Symbol is global and hidden, typed `%tls_object` (`%progbits` section type so
  the same directives assemble cleanly on x86_64 and aarch64), with a name that
  carries a layout version (for example `__rimalloc_tls_v1`). It must be global
  so accessors inlined into other codegen units and downstream crates can
  reference it, and hidden so it never leaves the image.
- Slots 0 (`TheapDefault`) and 1 (`TheapCached`) are initialised with
  `.quad {sym}` relocations to `_mi_theap_empty`, and slot 3 (`ThreadLocals`) to
  `mi_thread_locals_empty`, so the hot path keeps today's property of needing no
  null check. `INIT_AS_NULL` is false.
- All four `mi_c_malloc_fast` assembly fast paths that currently reference
  `__mi_theap_default@GOTTPOFF` (`src/raw/macros.rs` for `_Znwm`, `malloc`,
  `calloc`, and `mi_malloc_aligned` moved to Tier C) switch to
  `__rimalloc_tls_v1@GOTTPOFF` (offset 0 = `TheapDefault`). `build.rs` enables
  `mi_c_malloc_fast` only on hosted Linux x86_64 (`!hooks`, `!miri`).

Access, in `asm!`, initial-exec model:

| Architecture | Sequence |
|---|---|
| x86_64 | `mov off, [rip + block@GOTTPOFF]` then `mov v, fs:[off + 8*slot]` |
| aarch64 | `adrp`/`ldr` with `:gottprel:` relocations, `mrs tp, tpidr_el0`, `add`, `ldr [.., #8*slot]` |
| riscv64 | `la.tls.ie off, block`, `add off, off, tp`, `ld v, 8*slot(off)` |

Thread id on ELF is the thread pointer: `fs:0` on x86_64 (the x86-64 psABI
requires the thread control block to hold its own address there, on every C
library) and `tpidr_el0` on aarch64. The current exclusion of musl from this
path is removed; a test asserts the properties in 7.1 per environment.

What has been verified: on x86_64 and aarch64, glibc and musl, the full test
suite runs on this storage in debug and release, with and without `std`; a
test reads a new thread's slots from a raw `pthread` start routine before it
has allocated and finds the sentinels; and the `c-abi` and `interpose`
artifacts pass the static, `dlopen`, `LD_PRELOAD` and C++ consumer scripts on
x86_64. The riscv64 sequence passes the unit tests under `qemu-user`; the
FreeBSD build uses the x86_64 sequence and has not been run.

Android does not use this backend's storage: bionic's loader gives a library
opened at run time no initial-exec thread-local space, so `tls::pthread_key`
keeps the five words in `pthread` keys there.

Consequences:

- `src/tls_shim.c`, `src/tls_recurse_shim.c`, the `tls-shim` feature and the
  `!std` C compile in `build.rs` are deleted. F4 is closed.
- The same storage is used with and without `std`, in debug and release, and in
  tests. F2 is closed for thread-local storage, and tests exercise the
  production path.
- The initial-exec model is what the C shim uses today, so behaviour under
  `LD_PRELOAD`, static linking and `dlopen` is unchanged. Loading through
  `dlopen` still depends on the C library's spare static thread-local space.

Each new ELF architecture needs its own access sequence and thread-pointer
read. That is the whole per-architecture cost of this design.

### 7.2 Thread lifecycle

```rust
pub(crate) trait Threads {
    /// Arrange for `_mi_thread_done` to run when a thread that has a heap exits.
    unsafe fn exit_hook_install();
    unsafe fn exit_hook_remove();
    /// Called when a thread first gets a heap.
    unsafe fn exit_hook_arm(theap: *mut mi_theap_t);
    fn yield_now();
    fn is_in_threadpool() -> bool;
}
```

Thread start is lazy on every backend: a thread's heap is created on its first
allocation. Only exit needs the platform.

| Backend | Exit mechanism |
|---|---|
| linux, apple, freebsd | pthread key destructor |
| windows | The loader's thread-detach notification, through the image's TLS callback table (upstream's default; no FLS index) |
| hooks | The embedder calls `rimalloc::hooks::thread_exit()` (section 7.5) |

No backend says which thread is the main one. The thread that initializes the
allocator gets the statically allocated thread heap for one lifetime: once that
thread is released, the static heap is never handed out again, and the same
thread, or a later one the platform gives the same id, gets an ordinary heap.
So a thread may exit and have its identity reused on every backend.

### 7.3 Memory, abort, and the optional services

Memory keeps the upstream primitive set unchanged:

`_mi_prim_mem_init`, `_mi_prim_alloc`, `_mi_prim_free`, `_mi_prim_commit`,
`_mi_prim_decommit`, `_mi_prim_reset`, `_mi_prim_reuse`, `_mi_prim_protect`,
`_mi_prim_alloc_huge_os_pages`, with `mi_os_mem_config_t` reporting page size,
granularity, virtual address bits, overcommit, partial free, virtual reserve and
transparent huge pages. Core's compile-time page-map ceiling (`MI_MAX_VABITS`)
comes from the architecture module, as before: 47 on x86-64, 48 elsewhere. The
`hooks` backend does not need more, because its page map is based (section
7.5) and the upper canonical half of x86-64 is itself 2^47 bytes.

Every backend also provides `pal::abort() -> !` (calling libc `abort` on hosted
backends and `Platform::abort` on `hooks`), replacing the direct `extern "C"`
`abort` declarations in `diagnostics.rs`, `cxx_new.rs` and `lib.rs`.

The remaining services are optional. A backend that lacks one returns the
listed default and Core must behave correctly with it.

| Service | Primitive | Default when absent |
|---|---|---|
| Monotonic clock | `pal::clock_now_ms() -> Option<mi_msecs_t>` (`_mi_prim_clock_now` wraps with `unwrap_or(0)`) | `None` (queried at run time, since `hooks::Platform::clock_ms` is linked via `set_platform!`) |
| Entropy | `_mi_prim_random_buf` | `false`; Core falls back to its existing weak seed |
| Diagnostic output | `_mi_prim_out_stderr` | Discard |
| Stdio stream identity | `pal::is_stdio_stream` | `false` (replaces direct `stdout`/`stderr` symbol checks in `diagnostics.rs`) |
| Transparent huge-page arm | `_mi_prim_thp_enable` | No-op |
| Environment | `_mi_prim_getenv` | Not found; options are set through the API |
| NUMA | `_mi_prim_numa_node`, `_mi_prim_numa_node_count` | Node 0 of 1 |
| Process info | `_mi_prim_process_info` | Zeros except allocator-tracked commit |
| `errno` | `mi_set_errno` | No-op |
| Path resolution / C++ handler | `pal::realpath(name, buffer)`, `pal::path_max`, `pal::cxx_get_new_handler` | Null / unknown / null (backs Tier R `mi_realpath` and `mi_new*` without OS predicates in Core) |
| C `getenv` | `pal::c_getenv` | Null (backs Tier R `mi_dupenv_s`) |
| Process attach/detach | constructor and `atexit` registration | None; init is lazy or explicit |
| Fork handlers | `_mi_prim_register_fork_handlers` | None |

Clockless purge rule: when `pal::clock_now_ms()` returns `None`, delayed purging
must never compute `expire = 0 + delay` against `now = 0` (which would never
expire). `mi_arena_schedule_purge` instead purges immediately if the arena is
unpinned and the backend can decommit, and skips purge scheduling altogether
when commit/decommit are no-ops.

### 7.4 Lock

```rust
pub(crate) unsafe trait RawLock: Sized {
    const INIT: Self;
    fn lock(&self);
    fn try_lock(&self) -> bool;
    unsafe fn unlock(&self);
}
```

`mi_lock_t` wraps the backend's `RawLock`. The fork gate stays in Core and is
unchanged.

| Backend | Lock | Note |
|---|---|---|
| linux | Futex word | Replaces the hand-declared `pthread_mutex_t`. Removes the layout hazard in F10. glibc builds still link `libpthread`, for the thread-exit key |
| freebsd | The same word on `_umtx_op` | `errno` saved and restored around the call |
| apple | `os_unfair_lock` | Existing behaviour |
| windows | `SRWLOCK` | Replaces the spinlock fallback |
| hooks, Miri | Spinlock | Waits through the backend's `relax` |

The lock implementation is the same in debug and release. F9 is closed.

`lock::futex` must never modify the calling thread's `errno`: `mi_free` acquires
allocator locks on abandoned and contended paths, and POSIX requires `free` to
leave `errno` untouched. On Linux `sys::linux::futex` makes the system call
directly in assembly; a test asserts `errno` survives a failing wait.

The Linux change is a behaviour change on a contended path and is gated on
benchmark parity (section 10). If it does not hold, the fallback is the pthread
mutex with per-(environment, architecture) sizes verified against the `libc`
dev-dependency.

### 7.5 The `hooks` backend

Selected on `target_os = "none"` or with `--cfg mi_pal="hooks"`. This is the
only backend that reaches L3.

#### What the embedder provides

A public module, `rimalloc::hooks`, compiled only when this backend is
selected:

```rust
/// Per-thread allocator state. All-zero is the valid initial state.
#[repr(C, align(64))]
pub struct ThreadContext { /* 8 opaque words */ }

impl ThreadContext {
    pub const fn new() -> Self { /* all-zero */ }
}

/// A page range returned by `Platform::os_alloc`.
#[derive(Clone, Copy, Debug)]
pub struct OsAllocation {
    pub ptr: NonNull<u8>,
    pub is_zero: bool,
}

pub unsafe trait Platform {
    /// Required. The calling thread's context.
    fn thread_context() -> NonNull<ThreadContext>;

    /// Optional: a page allocator. Default: none (fixed-region mode).
    unsafe fn os_alloc(size: usize, align: usize) -> Option<OsAllocation> { None }
    unsafe fn os_free(ptr: NonNull<u8>, size: usize) {}

    /// Optional services, all defaulted.
    const PAGE_SIZE: usize = 4096;
    /// Lowest virtual address managed by the allocator (for example `0xffff_8000_0000_0000`
    /// for a higher-half kernel heap, or `0` for lower-half / identity-mapped memory).
    const ADDRESS_BASE: usize = 0;
    /// Span exponent: every managed address lies in `[ADDRESS_BASE, ADDRESS_BASE + 2^VIRTUAL_ADDRESS_BITS)`.
    const VIRTUAL_ADDRESS_BITS: usize = hooks::MAX_VIRTUAL_ADDRESS_BITS;
    fn relax() { core::hint::spin_loop() }
    fn clock_ms() -> Option<u64> { None }
    fn entropy(buf: &mut [u8]) -> bool { false }
    fn diagnostic(msg: &[u8]) {}
    fn abort() -> ! { /* spin */ }
}

/// Registers `T` as the platform for this binary.
macro_rules! set_platform { ($T:ty) => { /* ... */ } }
```

The constants are checked when `set_platform!` is expanded: `PAGE_SIZE` a power
of two between 4096 and 65536 (at most 16384 with `feature = "secure"`),
`ADDRESS_BASE` a multiple of 64 KiB, `VIRTUAL_ADDRESS_BITS` between 16 and
`hooks::MAX_VIRTUAL_ADDRESS_BITS` (47 on x86-64, 48 elsewhere), and base plus
span not wrapping. A violation fails the build.

Whether there is a page allocator is found by asking it for one page, once,
and giving the page back; an embedder cannot override `os_alloc` and forget to
say so.

`set_platform!` generates versioned `#[no_mangle]` symbols
(`__rimalloc_hooks_v1_*`) that the backend declares as `extern "Rust"`. This is
the same pattern `#[global_allocator]` and the `critical-section` crate use. A
binary that selects this backend and does not call the macro fails at link time
on a symbol whose name says what is missing. A binary may register one
platform.

Entry points the embedder calls:

| Function | When |
|---|---|
| `hooks::init()` | Optional. Forces process initialisation at a known point; in fixed-region mode, allocation fails until a region is donated with `add_region`, before or after this call |
| `unsafe fn hooks::add_region(start: NonNull<u8>, len: usize, is_zero: bool) -> bool` | Donates committed memory. Required at least once in fixed-region mode before the first allocation (before or after `init()`); may be called multiple times |
| `unsafe fn hooks::thread_exit()` | Required, on each thread that called any allocator or `hooks` function (including `init` and `add_region`), before its `ThreadContext` is freed or reused |

#### Obligations (these are why the trait and lifecycle calls are `unsafe`)

1. `thread_context()` returns a 64-byte-aligned address that is constant for the
   life of a thread, distinct for each live thread, never equal to
   `MI_THREADID_ABANDONED_MAPPED`, and all-zero before that thread's first
   allocation (`ThreadContext::new()`).
2. The returned address does not change during a single allocator call. A
   kernel that uses per-CPU contexts must not migrate or preempt onto the same
   context mid-call.
3. `thread_exit()` is called on each exiting thread that invoked any allocator
   or `hooks` function (including `init` and `add_region`, which may attach the
   static thread heap) before its context is freed or reused. The context's
   address is the thread id; reusing it without `thread_exit()` makes a new
   thread impersonate the old one's page ownership, which is memory-unsafe, not
   just a leak.
4. The allocator is not re-entrant, and it takes locks. Code that can interrupt
   an allocator call, such as an interrupt handler, must not call the allocator
   at all — not even to free, and not even on a context of its own — or it will
   wait forever for a lock the interrupted code holds.
5. Every range returned by `os_alloc` or passed to `add_region` is committed,
   writable, exclusively owned by the allocator until freed (`os_free`) or
   process end (`add_region`), accurately reports `is_zero`, and lies within
   `[ADDRESS_BASE, ADDRESS_BASE + (1 << VIRTUAL_ADDRESS_BITS))` without
   wrapping `usize::MAX`. Every range returned by `os_alloc` must also be
   aligned to at least `PAGE_SIZE` (returning a less aligned range than
   requested is only valid when `align > PAGE_SIZE`).
6. No `Platform` method allocates from this allocator, and no method unwinds.
7. A thread waiting in `Platform::relax()` lets the thread that holds the lock
   run. The default only spins, which suffices when threads are preempted or
   run on separate processors; a cooperative or strict-priority scheduler must
   yield to the holder, which may be inside `os_alloc`.

#### How the backend uses them

| Capability | Implementation |
|---|---|
| `Tls` | Slots live in `ThreadContext`. `INIT_AS_NULL = true`. Thread id is the context address |
| `Threads` | No exit hook to install; the context records the heap to tear down, and `thread_exit()` runs `_mi_thread_done` on it, then zeroes the context |
| `RawLock` | Spinlock calling `Platform::relax()` while waiting |
| Memory | `os_alloc`/`os_free` if provided. Otherwise `mi_option_disallow_os_alloc` is enabled and allocation is served from donated regions only |
| Commit, decommit, reset, protect | No-ops; config reports memory as always committed, no overcommit, no partial free. `CAN_DECOMMIT = false`, so no purge is scheduled |
| Arena reservation | 32 MiB by default (`arena_reserve`), the smallest arena: a page allocator with no OS hands out committed memory |
| Page lookups | Checked (`FOREIGN_POINTERS = true`): the null pointer is outside a based map |
| Clock, entropy, output, abort | Forward to the trait; defaults from section 7.3 |
| Environment, NUMA, process info, `errno`, fork, constructors | Absent |

#### Page-map rebasing and fixed-region bootstrap (F15)

Core's 64-bit page map indexes addresses relative to an optional base:

- On hosted backends `pal::HAS_ADDRESS_BASE` is `false`, so
  `PageMapLocation::from_ptr(p)` compiles to the exact shift sequence used today
  with zero added instructions (G9).
- On `hooks`, `pal::HAS_ADDRESS_BASE` is `true`: `PageMapLocation` and
  `_mi_safe_ptr_page_registered` compute
  `offset = (p as usize).wrapping_sub(address_base)` and check
  `offset < max_span`. Higher-half kernel heaps (for example
  `ADDRESS_BASE = 0xffff_8000_0000_0000`, `VIRTUAL_ADDRESS_BITS = 30`) and
  physical-RAM firmware heaps (`ADDRESS_BASE = 0x4000_0000`) therefore work
  with a compact page-map directory and without aliasing user-space pointers in
  `mi_is_in_heap_region`.
- In fixed-region mode (`os_alloc` returning `None`), `hooks::add_region`
  opens a carve over the front of the donated region for its own duration.
  While it is open, the allocator's operating-system requests made by the
  donating thread are served from it: on the first donation the page map
  itself (and the first thread's heap), and on every donation the 64 KiB
  submaps covering `[start, start + len)`, which `_mi_page_map_ensure_range`
  publishes before the region is used. The slice-aligned remainder then goes to
  `mi_manage_os_memory_ex` as a pinned arena. Registering a page therefore
  never has to allocate a submap at run time.
- Arenas come in units of `mi_arena_min_size()`, 32 MiB. A region must leave at
  least that after the carve, and the allocator manages the largest multiple of
  32 MiB that fits. The carve is 64 KiB of submap for every 512 MiB the region
  spans and, in the first region only, the page map's top level: 8 bytes for
  every 512 MiB of the address span, which is 4 MiB at 48 address bits, 2 MiB
  at 47, and a few pages at 40 and below. An embedder that knows its span
  should set `VIRTUAL_ADDRESS_BITS` accordingly. **Measured** with the 30-bit
  span of `tests/hooks_fixed_region.rs`: a 64 MiB region yields one 32 MiB
  arena, of which 27 to 28 MiB can be allocated as 1 MiB blocks.
- `add_region` checks the size against an upper bound of the carve before it
  writes anything, so a region it refuses as out of bounds or too small is
  untouched. If the allocator has no room for another arena (it holds 160
  arenas, and a region larger than 2 GiB takes more than one), `add_region`
  also returns `false`, and in that one case the region may already hold page
  map entries and must not be reused. The page
  map is created by the first donation, whether or not the allocator was
  initialized or asked for memory before it; memory the embedder reports as
  not zero is cleared where the page map needs zeroes; and the carve is page
  aligned whatever the region's start address
  (`tests/hooks_fixed_region_edges.rs`).

A provided `hooks::SingleThreaded` helper implements `thread_context()` with one
static context for systems with exactly one thread of execution. Selecting it is
`unsafe`; the caller is promising obligation 4.

#### Things the backend switches off

- No libc or C++ allocator names or fast-override stubs are exported.
  `build.rs` suppresses `mi_export_libc_aliases`, `mi_export_cxx_aliases` and
  `mi_c_malloc_fast` whenever `target_os == "none"` or `mi_pal = "hooks"`, and
  rejects Tier C and C-tracking features (`c-abi`, `cxx-overrides`, `interpose`,
  `track-valgrind`, `track-asan`).
- No thread-pointer register reads. The embedder owns those registers.
- No run-time SIMD or `cpuid`/`xgetbv` probing. `src/pal/arch/` uses SIMD paths
  only when the target statically enables the required `target_feature` (and
  falls back to `core::ptr::copy_nonoverlapping` when `sse2` is disabled, as on
  `x86_64-unknown-none`).

#### Testing it without hardware

With `--cfg mi_pal="hooks"` on a POSIX host, a test embedder
(`tests/support/hooks_embedder.rs`) implements `Platform` over `mmap` and a
`pthread` key. `scripts/check-hooks-backend.sh` runs, in debug and release:

- the library's own unit tests on that embedder in page-allocator mode
  (`src/pal/tests/hooks_host.rs`);
- `tests/hooks_os_alloc.rs`: every size class, blocks freed by threads other
  than the one that allocated them after it has exited, and a region donated
  alongside the page allocator;
- `tests/hooks_fixed_region.rs`: no page allocator, `ADDRESS_BASE =
  0x1000_0000_0000` with a 30-bit span, two donated regions, exhaustion and
  reuse;
- `tests/hooks_fixed_region_edges.rs`, `tests/hooks_context_reuse.rs`, and
  `tests/hooks_main_heap_owner.rs`: fixed-region edge cases, thread-context
  reuse after `thread_exit()`, and single ownership of the static main thread
  heap.

Unit tests in `src/types/page/tests.rs` cover higher-half and lower-half
indexing of `PageMapLocation`. That is the behavioural evidence for the
freestanding targets; `tests/no_std_consumer` links a complete embedder binary
for `x86_64-unknown-none` and `aarch64-unknown-none`, which proves that nothing
hosted leaked in. Nothing has been run on bare metal.

## 8. Crate-level changes

### 8.1 Attributes

```rust
#![cfg_attr(not(test), no_std)]

#[cfg(any(feature = "std", miri))]
extern crate std;
```

Test builds keep the normal `std` prelude so existing tests do not change.
Every non-test build is `no_std` on every target. F1 is closed.

`Cargo.toml` adds `"/PAL_SPEC.md"` to `package.include` so packaged crates carry
this specification alongside `TYPES_SPEC.md`.

### 8.2 The `std` feature

After this work `std` adds, and only adds:

- `std::panic::catch_unwind` around user callbacks in `src/ffi/callbacks.rs`.

It no longer affects thread-local storage, locking, or which code paths run.
The `Error` implementations in `src/safe/` move to `core::error::Error` and
stop depending on the feature.

Check: `cargo hack check --feature-powerset` runs over all pure-Rust features
(`std`, `secure`, `guarded`, `c-header-macros`, plus `track-valgrind` and
`track-asan` on native hosted CI with a C compiler) on the host, and over the
`no_std` pure-Rust features (`secure`, `guarded`, `c-header-macros`) on both
freestanding targets, which the script requires to be installed. CI runs it on
Linux x86_64; it was also run on aarch64 Linux and macOS. F2 is closed.

### 8.3 Panic handler

The library defines neither `#[panic_handler]` nor `rust_eh_personality`, with
any feature set. A lang item belongs to the final artifact, and the C
artifacts have a crate of their own for it: `capi` (package `rimalloc-capi`,
library name `rimalloc`, crate types `cdylib` and `staticlib`). It links the
allocator, defines the two items unless the allocator links `std`, forwards
the allocator's artifact features, and links the shared library with the
export script the allocator's `build.rs` writes. The allocator hands over the
script's path, and whether it links `std`, as `links` metadata
(`DEP_RIMALLOC_VERSION_SCRIPT`, `DEP_RIMALLOC_STD`). Every
artifact is built with `cargo build -p rimalloc-capi` or
`cargo rustc -p rimalloc-capi --crate-type ...`.

As first implemented, the library defined the two items itself under
`any(feature = "c-abi", mi_c_artifact, mi_internal_c_probe)` without `std`.
That made `c-abi` non-additive: a program with its own handler, or any `std`
program, could not link the crate with `c-abi` on. The `mi_c_artifact` cfg is
gone with it. Artifacts built the new way export the same symbols, need the
same libraries and have the same hot-path instructions as before on Linux
x86_64 and aarch64; the release static library is now optimized across the
whole library, which the old command could not ask Cargo for. F6 is closed.

### 8.4 `build.rs`

- Loses the TLS shim compile and the `tls-shim` feature. `interpose` becomes
  `["c-abi", "cxx-overrides"]`.
- A default build runs no C compiler on any target. Verified in CI by building
  with `CC=false`.
- Suppresses `mi_export_libc_aliases`, `mi_export_cxx_aliases` and
  `mi_c_malloc_fast` when `CARGO_CFG_TARGET_OS == "none"` or
  `CARGO_CFG_MI_PAL == "hooks"`, and rejects hosted C/C++ shim features there.
- The remaining C/C++ compiles (C++ new/delete shim, macOS interposition,
  tracking shim) keep invoking the tools directly. The compiler is `CC_<triple>`
  if set, then `CC`. With neither, the default `cc` is used only when it can
  build for the target (a native build, between the two Apple architectures,
  or between Linux glibc and musl on the same architecture); any other cross
  build stops with a message naming the variable to set, instead of compiling
  the shim for the host. F11 is closed.

### 8.5 Tier U, Tier R, and Tier C

Tier U (`unsafe_callbacks`) and Tier R (`pub mod raw`) remain `no_std` and
available on every backend, including `hooks`, so the public crate-root Rust
inventory does not vary by OS.

Tier C (`c-abi`, `cxx-overrides`, `interpose`, C/C++ shims, and `malloc`/C++
symbol alias exports) stays OS-specific by nature: which symbols to export and
how to interpose is a per-OS question. It may use OS predicates. It is
hosted-only and must not be a dependency of Core.

Core does not use `vsnprintf` or `dprintf`. `mi_assert_fail` in
`src/allocator/options/diagnostics.rs` formats on the stack through `core::fmt`
into `_mi_prim_out_stderr`. The pure-Rust string and fixed-buffer formatting
helpers live in `src/internal/cstr.rs`. The C `vsnprintf` forwarder had no
caller and was deleted with `src/ffi/libc.rs`.

## 9. System bindings

Hosted backends call the system C library. The policy is about where and how it
is declared, not whether.

1. All declarations of OS symbols, constants and struct layouts live in
   `src/pal/sys/<os>.rs`. No `extern "C"` or `extern "system"` block naming an
   OS symbol exists anywhere else.
2. The crate keeps zero runtime dependencies. Bindings stay hand-written.
3. Every constant and layout has an explicit arm per (OS, environment,
   architecture) it is valid for. There are no `not(...)` catch-all arms. A
   combination without an arm does not compile.
4. Every binding is checked against a reference crate: the `libc`
   dev-dependency on the Unix backends, `windows-sys` (a Windows-only
   dev-dependency) on Windows. Constants are compared by equality and structs
   by size, alignment and field offset, in constant assertions: building the
   tests for a target (`cargo check --tests --target <triple>`) verifies that
   target's bindings, including targets that cannot be run.
5. On Linux, facts that come from the kernel ABI (syscall numbers, `mmap` and
   `madvise` flags) are keyed by architecture only. Facts that come from the C
   library (`sysconf` names, `pthread` layouts) are keyed by environment and
   architecture.

What the hosted backends need, grouped by how replaceable it is:

| Group | Symbols | Position |
|---|---|---|
| Kernel wrappers | `mmap`, `munmap`, `mprotect`, `madvise`, `open`, `read`, `write`, `close`, `access`, `clock_gettime`, `getrusage`, `sched_yield`, `syscall`, `sysconf` | Stay as C library calls (except `lock::futex`, which preserves `errno` via raw `SYS_futex` or `errno` save/restore). Replaceable later with raw syscalls on Linux; not part of this spec |
| Core & Tier R OS services | `__errno_location` / `__error`, `abort`, `stdout` / `stderr` (`__stdoutp` / `__stderrp`), `realpath`, `pathconf`, `dlsym`, `getenv` | Declared in `src/pal/sys/<os>.rs` and exposed through PAL methods (`mi_set_errno`, `abort`, `is_stdio_stream`, `realpath`, `path_max`, `cxx_get_new_handler`, `c_getenv`); absent/no-op on `hooks`. `dprintf` and `vsnprintf` are gone |
| Tier C only | `mmap`, `munmap` for the bootstrap allocator in `src/raw/macros.rs` | Taken from `crate::pal::sys`, not redeclared |
| Runtime cooperation | pthread key destructor, `pthread_atfork` / `__register_atfork`, `__cxa_atexit` / `__dso_handle`, constructors, `getenv` / `environ` / `_NSGetEnviron`, Mach `task_info` | Stay in `src/pal/sys/<os>.rs`. Only the C/OS runtime knows these events. On the `hooks` backend the embedder supplies the equivalents |

## 10. Verification

Hard gates. A phase is not done until its gates pass, and `cargo fmt --all`,
`cargo clippy --workspace --all-targets --all-features` and
`cargo test --workspace --all-targets --all-features` pass as `AGENTS.md`
requires.

| Gate | Measure | Baseline | Result |
|---|---|---|---|
| G1 Compile matrix | Gated and ported targets building with no features (and with `std` on hosted targets) | 5 of 8 gated | 24 of 24 rows: the 6 hosted gated targets, Windows x2, riscv64, Android, FreeBSD, and both freestanding targets |
| G2 Rejected targets | Errors on an unsupported target | 2 to 80 unrelated errors | Exactly one `compile_error!` on i686 Linux, wasm32-wasip1, thumbv7em, aarch64 iOS |
| G3 Seam | Disallowed OS/arch predicates outside `src/pal/` and Tier C (section 6.4) | 307 across 24 files | 0 |
| G4 no-std consumer | A `#![no_std]` binary with its own `#[panic_handler]` links rimalloc | Fails (F6) | Links and runs on macOS and the four Linux targets; links for both freestanding targets |
| G5 No C compiler | Default build with `CC=false` | Fails on Linux without `std` | Passes on Linux x86_64 and aarch64 |
| G6 Feature additivity | `cargo hack check --feature-powerset` per section 8.2 | Linux x86_64 only | Passes on Linux x86_64 and aarch64 hosts, including the freestanding powerset |
| G7 Bindings | `sys` constants and layouts equal to the reference crate | Known wrong values (F10) | Verified at compile time for all 11 hosted target triples. Function prototypes are not compared, only constants and layouts; the Windows `TEB` offsets and C runtime error numbers are compared with `windows-sys` and `libc` |
| G8 `thread_local!` | Uses in non-test, non-Miri code | 6 sites | 0 |
| G9 Hot path | Release assembly of `mi_malloc` and `mi_free` fast paths, and benchmark thresholds | Baseline capture | Linux x86_64: `mi_free` and `mi_route_free` identical; `mi_malloc` and `mi_malloc_small` 7 instructions shorter (the per-call null check is gone); `_mi_theap_malloc_zero` 100 to 92. The benchmark threshold suite was not run (section 14) |
| G10 Hooks behaviour | Library tests and both embedder modes under `--cfg mi_pal="hooks"` | Not possible | Pass on macOS aarch64 and Linux x86_64 and aarch64, debug and release. The gate fails if a hooks test file runs no tests |

G3 and G8 are enforced by extending `scripts/check-layer-boundaries.py` (updating
its `production_source()` stripping to handle compound `#[cfg(all(test, ...))]`
test modules as well as plain `#[cfg(test)]`). G1 and G2 are one CI job that
runs `cargo build --lib --target` over the lists in section 5.

## 11. Migration plan

Each phase leaves the tree green and is landable on its own. Phases do not
mix re-layering with behaviour change unless stated.

All seven phases have landed; section 14 records the outcome. The steps are
kept as the record of how the tree got here.

### Phase 0: Guardrails

1. Add the compile-matrix CI job with today's passing set required and today's
   failing set (including Windows, moving the broken standalone Windows smoke
   job in `.github/workflows/validation.yml` there until Phase 5) listed as
   expected failures. Add `"/PAL_SPEC.md"` to `Cargo.toml` `package.include`.
   Verify: job is green; flipping an expected failure to required fails it;
   `scripts/check-package.sh` and `scripts/check-doc-links.py` pass.
2. Add the crate-level `compile_error!` for non-64-bit targets and for targets
   no backend claims, gating the internal module tree out on rejected targets so
   only the single `compile_error!` diagnostic is emitted.
   Verify: G2 on `i686-unknown-linux-gnu`, `wasm32-wasip1`, `x86_64-unknown-freebsd`,
   `aarch64-apple-ios`.
3. Add the bindings test (G7) for the constants and layouts used on gated
   targets, and fix what it finds there.
   Verify: G7 on the four gated Linux targets and the two Apple targets.
4. Fix `production_source()` in `scripts/check-layer-boundaries.py` for compound
   `cfg(all(test, ...))` attributes and record the G3 and G8 baselines as
   ceilings that may only go down.

### Phase 1: Crate shape

1. Move pure-Rust string/format helpers out of `src/ffi/libc.rs` into
   `src/internal/` without `CStr::to_string_lossy`. Apply sections 8.1, 8.2 and
   8.3 (as first implemented: `--cfg mi_c_artifact` on internal non-`c-abi`
   `staticlib` builds; since replaced by the `capi` crate).
2. Add the `#![no_std]` consumer test binary (G4), structured so workspace
   `--all-targets --all-features` commands remain green.
   Verify: G4 and G6 on Linux gnu and macOS; `scripts/check-abi-symbols.sh` and
   C parity scripts pass. Linux `std` builds still use `thread_local!` at this
   point; that is removed in Phase 2.

### Phase 2: PAL skeleton and assembly TLS

1. Create `src/pal/` with `contract.rs`, the selection macro and `mod.rs`
   (preserving `mi_internal_c_probe` exports on the probed memory primitives).
   Backends initially forward to the existing `src/platform/` functions.
2. Implement `tls::elf` for x86_64 and aarch64. Move the five slots and the
   thread id for Linux onto it (ensuring sentinel-backed slots never write
   null), update all four `mi_c_malloc_fast` assembly references from
   `__mi_theap_default@GOTTPOFF` to `__rimalloc_tls_v1@GOTTPOFF`, and delete the
   C TLS shims and `tls-shim` feature.
3. Restrict the counter-based thread-id fallback to Miri.
   Verify: G5; G8 for Linux; `x86_64-unknown-linux-musl` joins the required
   set in G1; the test suite passes in debug and release, as a static
   executable, a PIE, the `c-abi` cdylib, and under `LD_PRELOAD` via the
   existing release-artifact scripts; G9.

### Phase 3: Linux, Apple, and arch behind the contract

1. Split `src/platform/unix.rs` into `backend/linux.rs`, `backend/apple.rs`,
   `sys/linux.rs`, `sys/apple.rs`. Move `darwin_tsd` and `DarwinPthreadSlot`.
2. Move CPU/SIMD/PIC assembly helpers (`memcpy`, `rep stosb` + `cpuid`,
   `MI_MAX_VABITS`, RIP-relative static address loads, `abandoned.rs` slice
   helper) into `src/pal/arch/`, and move `mi_c_malloc_fast` Core stubs into
   Tier C.
3. Move the lock behind `RawLock`; introduce `errno`-preserving `lock::futex`
   (benchmark-gated, section 7.4).
4. Route `abort`, `errno`, `is_stdio_stream`, `_mi_prim_thp_enable`,
   `realpath`, `cxx_get_new_handler`, process attach/detach and fork
   registration through the contract; remove `dprintf` from `mi_assert_fail`.
5. Replace every remaining OS and arch predicate in Core with a PAL call or
   capability constant.
   Verify: G3 at 0 for Core; G7; G9; `scripts/check-unix-syscall-parity.py`,
   sanitizer and Miri scripts pass.

### Phase 4: The `hooks` backend

1. Implement `tls::context`, the `hooks` backend, `build.rs` alias/shim
   suppression under `hooks`, and the public `rimalloc::hooks` module. Classify
   `hooks` and `set_platform!` in `docs/api-inventory.md` and
   `scripts/check-api-inventory.py`.
2. Implement `ADDRESS_BASE` page-map rebasing, fixed-region page-map/submap
   pre-allocation in `hooks::add_region` with `disallow_os_alloc` (F15), and
   clockless purge handling (`pal::clock_now_ms()`).
3. Ensure `src/pal/arch/` disables run-time SIMD/`cpuid` probing and requires
   static `target_feature` enablement on `hooks` (falling back cleanly on
   `x86_64-unknown-none`).
4. Add the Linux-hosted test embedders (`os_alloc` mode and fixed-region +
   non-zero `ADDRESS_BASE` mode) and higher-half address page-map unit tests.
   Verify: `x86_64-unknown-none` and `aarch64-unknown-none` join the required
   set in G1 and G6; G4 on freestanding targets; G10; a documented figure for
   allocator overhead on a 64 MiB donated region.

### Phase 5: Windows, and cleanup

1. Port Windows onto the PAL: `backend/windows.rs`, `sys/windows.rs`,
   `tls::windows_teb` (TEB self-pointer thread id + all five slots via
   TEB/`TlsAlloc`, removing `thread_local!`), `lock::srw`, with `std` uses
   replaced by direct Win32 calls.
2. Delete `src/platform/wasi.rs`, `src/platform/emscripten.rs` and the 32-bit
   arms (see D2 and D3).
3. Move `src/platform/os.rs` to `src/allocator/os.rs`; delete `src/platform/`.
4. Update `ARCHITECTURE.md`, `docs/platforms.md`, `README.md` and the crate
   docs in `src/lib.rs`, and restore the Windows CI test job as required.
   Verify: G1 with Windows required; G3 and G8 at 0; doc and API inventory
   scripts pass.

### Phase 6: Further ELF targets

riscv64, Android and FreeBSD, one at a time. Each needs a TLS access sequence
if the architecture is new, a `sys` table verified by G7, and a CI job.

## 12. Risks and open questions

| # | Item | Outcome |
|---|---|---|
| R1 | The assembly TLS had only been assembled | Now executed: full suites on four Linux targets, plus the static, `dlopen`, `LD_PRELOAD` and C++ artifact scripts on x86_64 |
| R2 | Accessors inline into downstream crates and reference a hidden global symbol | Symbol is `.globl` + `.hidden` with a versioned name. `tests/no_std_consumer` and every integration test link against it from another crate |
| R3 | Futex lock changes contended-path behaviour and must not touch `errno` on `free` | Direct system call; a test asserts `errno` survives; the strace-based syscall parity script passes on aarch64. Only a narrow A/B benchmark was run (section 14) |
| R4 | Fixed-region and higher-half kernel modes touch page-map indexing and submap growth | Implemented as section 7.5 describes. Fixed-region mode is exercised by `tests/hooks_fixed_region.rs` (a lower-half base) and `tests/hooks_fixed_region_edges.rs` (the default span); a higher-half base only by the index arithmetic unit tests |
| R5 | A spinlock on a preemptive kernel can invert priority | Documented obligation; `Platform::relax()` lets the embedder yield |
| Q1 | Should a default hosted rlib build keep exporting `malloc` and friends (`mi_export_libc_aliases`)? | Unchanged on hosted backends; still needs an owner decision |
| Q2 | Purge behaviour with no clock | A purge with no clock happens at once; a backend that cannot decommit schedules none |
| Q3 | Whether `rimalloc::hooks` is semver-stable at 0.1 | Documented as unstable (Tier E in `docs/api-inventory.md`) until one external embedder has used it |

## 13. Design decisions

| # | Decision | Resolution |
|---|---|---|
| D1 | Linux lock: futex word, or pthread mutex with verified layouts | `errno`-preserving futex word. The benchmark gate this was subject to has not been run (section 14.2); it rests on one parity measurement |
| D2 | WASI and Emscripten backends: port or delete | Delete. Neither compiles, both are 32-bit, and nothing tests them |
| D3 | 32-bit arms in Core: fix or delete | Rejected at compile time since Phase 0; the arms were deleted in Phase 5 |
| D4 | Remove the `tls-shim` feature outright, or keep it as an empty alias for one release | Remove in Phase 2; the crate is 0.1 |
| D5 | Backend override as `--cfg mi_pal="hooks"` rather than a Cargo feature | `--cfg mi_pal="hooks"`, because backend selection is not additive |
| D6 | Higher-half kernel virtual addresses on `hooks` | Support via `Platform::ADDRESS_BASE` rebasing (`HAS_ADDRESS_BASE = false` on hosted targets so G9 pays zero instructions) |
| D7 | Android thread-local storage | `pthread` keys, not the assembly block: bionic gives a library opened at run time no initial-exec storage |
| D8 | Windows thread exit | The loader's TLS callback, as upstream does by default, instead of an FLS index |
| D9 | The thread that initializes the allocator | It owns the static thread heap for one lifetime on every backend. Once released, it or a thread reusing its id gets an ordinary heap, so no backend needs to declare whether it has a main thread |

## 14. Implementation record

### 14.1 What was run, and where

| Target | Evidence |
|---|---|
| `aarch64-apple-darwin` | `cargo fmt`, `cargo clippy --workspace --all-targets --all-features`, `cargo test --workspace --all-targets --all-features`, `cargo test --no-default-features`, the DYLD interposition script, the hooks gate, the no-std consumer. Native |
| `x86_64-apple-darwin` | Builds, and its bindings checks compile. Not run |
| `aarch64-unknown-linux-gnu`, `aarch64-unknown-linux-musl` | Test suites in debug and release, with `std` and with no features (8 configurations); the ABI, symbol, layout, feature-powerset, package, FFI-boundary, static-collision, debug-fill, secure, guarded, differential-trace and strace syscall-parity scripts; the hooks gate; the no-std consumer. Native container |
| `x86_64-unknown-linux-gnu`, `x86_64-unknown-linux-musl` | The same 8 test configurations; release artifacts with the C, `dlopen`, `LD_PRELOAD` and C++ consumers; ABI symbols and feature ABI; feature powerset; thread stress; the hot-path assembly capture; the hooks gate; the no-std consumer; a default build with `CC=false`. Emulated container |
| `x86_64-unknown-none`, `aarch64-unknown-none` | Library and a complete embedder binary build and link in debug and release. Not run |
| `x86_64-pc-windows-msvc`, `aarch64-pc-windows-msvc` | Library and every test target build; bindings verified at compile time. **Never run** |
| `riscv64gc-unknown-linux-gnu` | The library's 305 unit tests pass in debug and release under `qemu-user` (cross-linked in the aarch64 container), including the thread-local, thread id and futex tests. Integration tests and artifact scripts not run |
| `aarch64-linux-android`, `x86_64-unknown-freebsd` | Library and every test target build; bindings verified at compile time. **Never run** |

### 14.2 What was not verified

- **Windows, Android and FreeBSD have never executed.** Their code compiles,
  inline assembly included, and their constants and layouts match the
  reference crates. Each needs its CI job to pass before it is relied on; the
  branch has not been pushed, so no CI job has run on it, and the Windows job
  in the workflow will be that backend's first execution. riscv64 has run only
  under user-mode emulation.
- **Known gaps in the backends that have never run** (section 14.3 lists what
  they leave out on purpose):
  - Android: a process that has no `pthread` key left cannot allocate, and
    reports nothing; a `fork` while another thread is creating one of the
    slot keys leaves the child unable to use that slot. The second also
    applies to the three cold slots on macOS, as it did before this work.
  - FreeBSD: a library that contains the allocator and is opened with
    `dlopen` may not fit the loader's static TLS reserve.
  - Windows: thread-local destructors that run after the allocator's detach
    callback and allocate again leak that thread's new heap.
- **Linux `std` builds changed thread-local model.** Before, a build with
  `std` and without `tls-shim` used `thread_local!` (general-dynamic); every
  build now uses the initial-exec block, as builds without `std` always did.
  A shared object that contains the allocator and is opened with `dlopen`
  therefore takes 64 bytes of the loader's static TLS reserve. This was
  tested on glibc only; musl's dynamic linker provides no static TLS surplus,
  so musl builds support static linking, `DT_NEEDED`, and `LD_PRELOAD`, not
  `dlopen` of a shared object containing rimalloc.
- **Unloading a `cdylib` with `dlclose` before `fork` on macOS or Android.**
  `libSystem` and bionic's `pthread_atfork` do not unregister handlers on
  image unload, so unloading a shared library containing rimalloc and later
  calling `fork()` is unsupported on those targets.
- **Benchmarks.** `benchmarks/thresholds.json` was not run: no x86_64 Linux
  hardware was available, only emulation. A cross-thread churn benchmark on
  native aarch64 Linux (8 producer and 8 consumer threads, thread creation
  and teardown, remote frees) measured a median of 109 ms before and after
  the futex lock. That is evidence of parity on one workload, not the gate D1
  asked for.
- **Three scripts cannot run under x86_64 emulation** and were run on aarch64
  only or not at all: the strace-based syscall parity (aarch64 only), the
  build-tool diagnostics (aarch64 only), and behavioural parity.
- **Behavioural parity on aarch64 Linux fails the same way at the baseline
  commit** (`os_fallback unexpected errno`, C 22 against Rust 0). It was not
  introduced here and was not fixed.
- **Miri** ran through `scripts/check-miri.sh` on macOS aarch64 (stacked
  borrows), and a subset including the PAL contract tests was interpreted for
  x86_64 and aarch64 Linux and x86_64 macOS. The tree-borrows and
  strict-provenance variants, and the **sanitizer jobs, were not run**.
- **Bare metal.** The hooks backend has run only on a host.

### 14.3 Departures from the plan

- `posix.rs` holds what the Unix backends share, instead of duplicating it in
  each backend file. There is no `arch/aarch64.rs`.
- `MI_MAX_VABITS` stays per-architecture (47 on x86-64) instead of 48
  everywhere; the based page map makes 48 unnecessary and hosted behaviour is
  untouched.
- The `Tls` trait gained `LAZY_COLD_SLOTS` and `slot_exists`; `Memory`,
  `Threads` and `Services` gained the capability constants listed in 6.4.
- Windows uses the loader's TLS callbacks (attach early in `.CRT$XLB`, detach
  late in `.CRT$XLY` for executables, and `.CRT$XIB` `atexit` deferral for DLLs
  so detach runs after DLL static destructors, as upstream does). Compared with
  upstream it has no large-page or `VirtualAlloc2` support, resolves no C++
  new-handler, does not retry a commit that fails for lack of memory
  (`retry_on_oom` has no effect), counts NUMA nodes without skipping those that
  have no processors, ends the process with `TerminateProcess` rather than the
  C runtime's `abort`, and has no `mi_wdupenv_s`. The C runtime's allocator
  names (`malloc`, `free`, `_msize` and the rest) are exported only when the
  build exports libc aliases and links the C runtime statically; with the
  dynamic runtime they would split the process between two heaps.
- FreeBSD, compared with upstream, assumes overcommit instead of reading
  `vm.overcommit`, and has no `MAP_ALIGNED` or `PROT_MAX` mappings, no
  superpages and no NUMA support.
- Linux, as before this work, does not disable transparent huge pages with
  `prctl` when `allow_thp` is off, and reads `/proc` and `/sys` through the C
  library's `open` rather than raw system calls. Android reports one NUMA node
  and makes no NUMA system call.
- Core still selects code with two cfgs that `build.rs` derives from the
  target: `mi_c_malloc_fast` (the Linux x86-64 fast override) and
  `mi_osx_interpose`. Gate G3 counts `target_*` predicates, which are zero;
  it does not count these.
- `src/ffi/libc.rs` was deleted rather than kept in Tier C: its one function
  had no caller.
- The fast C override stubs moved to `src/raw/fast_override.rs`, and the macOS
  interposition glue to `src/raw/macos_interpose.rs`.
- `Core` keeps its `cfg(miri)` provenance instrumentation.

### 14.4 Defects found along the way

Each was found by a gate this work added, and is fixed:

- `pthread_mutex_t` was declared 40 bytes; it is 48 on aarch64 glibc (the lock
  that used it is gone).
- musl's `struct rusage` has a 16-word reserved tail the declaration lacked.
- `_PC_PATH_MAX` was wrong for bionic.
- `mi_malloc` on Linux null-checked the default heap on every call although
  the slot can never be null there.
- The main thread could not be released and re-initialized: the static thread
  heap was handed out by thread id, and the id still matched after the heap
  was torn down, so the next allocation on that thread (or on a thread given
  the same id) dereferenced null. C 3.3.2 has the same defect. The static heap
  is now handed out only while it is live (`UPSTREAM_DIFF.md`); regression
  tests: `tests/main_thread_teardown.rs`, `tests/main_thread_exit.rs` (the main
  thread exits with `pthread_exit` and another library's destructor allocates
  on it) and `tests/hooks_context_reuse.rs`.
- `mi_thread_done()` on a thread that was already released failed an internal
  assertion in debug builds.
- The thread-local block was aligned to 64 bytes instead of the 8 this
  document specifies. glibc refuses to `dlopen` a library whose initial-exec
  block is aligned more strictly than the process's static thread-local area,
  which is 16 bytes on aarch64, so the shared library could be preloaded and
  linked there but not opened at run time. x86-64, where that area is aligned
  to 64, hid it, and only x86-64 ran the `dlopen` consumer; the aarch64 CI job
  runs the artifact consumers now.

A review of the finished branch on 2026-12-12 found these, which are fixed:

- On `hooks`, the static thread heap could be given to two threads: its owner
  was recorded by the first thread to touch the main heap, and process
  initialization gave it to the initializing thread without looking
  (`tests/hooks_main_heap_owner.rs`).
- In fixed-region mode the page map's top level was used without being
  cleared when the memory was not zero; `add_region` could refuse a region
  after putting page map entries in it; a region at an odd address got a
  misaligned submap; and initializing or allocating before the first donation
  left the allocator unusable for good
  (`tests/hooks_fixed_region_edges.rs`). The freestanding consumer's heap was
  too small to be accepted.
- Windows: `mi_realpath` told the system a caller's `MAX_PATH` buffer was one
  byte longer than it is; thread-local slot indexes were never returned at
  process exit; detach ran before thread-local destructors; `mi_dupenv_s`
  reported every variable as unset; the C runtime's allocator names were
  exported from every build; and the `TEB` offsets were "verified" against
  themselves.
- `set_platform!` failed to compile when the platform type was named
  `Platform`.
- `mi_stats_print(stdout)` on musl called the `FILE` as a function (it did
  before this work too).
- A no-OS build still exported `reallocarr`; `_mi_padding_shrink` was a local
  symbol, so the fast override could not link from several codegen units;
  FreeBSD exported the empty-heap sentinel the thread-local block refers to;
  big-endian, UWP and atomics-less targets were accepted; and the refusal to
  build C shims with the wrong compiler also refused glibc-to-musl builds.
- The CI workflow called two scripts that do not exist, which stopped its
  boundary and artifact steps; the freestanding feature powerset was skipped
  silently where the targets were not installed; and the compile matrix
  type-checked without assembling the inline assembly.
