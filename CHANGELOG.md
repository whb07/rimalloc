# Changelog

All notable changes to this repository should be recorded here.

## Unreleased

### Added

- Minimalist five-type Rust public API (`Rimalloc`, `Heap`, `Stats`, `Config`,
  `AllocError`) with zero runtime `[dependencies]` and zero unmangled C exports
  in default `rlib` builds.
- Sealed 14-symbol `rimalloc_*` C API (`include/rimalloc.h`) exported by
  `rimalloc-capi` with strict ELF `--version-script` and Mach-O
  `-exported_symbols_list` allowlists, plus `scripts/check-symbols.py`.
- Kernel-ready `hooks::Platform` upgrades: IRQ/preemption-safe
  `lock_enter`/`lock_exit` spinlock hooks, configurable arenas down to 2 MiB
  (`MIN_ARENA_SIZE`), opt-in `os_decommit`/`os_commit` (`CAN_DECOMMIT`), and
  lock-free `try_alloc_atomic` / `try_alloc_zeroed_atomic`.
- Real bare-metal AArch64 (`aarch64-unknown-none`) kernel test booted on QEMU
  (`tests/bare_metal_kernel/`, `scripts/check-bare-metal-qemu.sh`).
- Platform Abstraction Layer (`src/pal/`): one backend selected per target
  (`linux`, `apple`, `freebsd`, `windows`, `hooks`), zero OS/arch predicates in
  the allocator core, and assembly TLS on ELF targets.

### Changed

- Replaced the old C-mimalloc parity Rust surface (`MiMalloc`, `Allocation`,
  `GlobalOptions`, `OptionKey`, `StatsSnapshot`, `unsafe_callbacks`,
  `rimalloc::raw`, and `c-header-macros`) with the minimalist five-type API
  (`Rimalloc`, `Heap`, `Stats`, `Config`, `AllocError`).
- Stripped all 200+ `mi_*` C-mimalloc parity exports; `rimalloc-capi` now
  exports only the 14 `rimalloc_*` symbols (`--features c-abi`) plus platform
  libc/C++ interposition allowlists (`--features interpose`).
- The crate is `#![no_std]` on every target; `rimalloc-capi` owns the panic
  handler for C artifacts so `rimalloc` never defines one.
- A default build requires no C compiler and produces zero unmangled exports.

### Removed

- Removed `rimalloc::raw`, `rimalloc::unsafe_callbacks`, `src/ffi/`,
  `c-header-macros`, all 200+ `mi_*` exports, `mi_reserve_huge_os_pages`
  (removing the last floating-point code from core), PAL `c_getenv`/`c_wchar`,
  `src/allocator/arena/debug.rs`, and unused C-mimalloc parity wrappers.
- Removed 32-bit, WASI, and Emscripten targets (rejected at compile time).
- Removed option keys that nothing read, so their `mimalloc_*` environment
  variables are no longer recognized: `reserve_os_memory`,
  `reserve_huge_os_pages`, `reserve_huge_os_pages_at`, `retry_on_oom`,
  `visit_abandoned`, and the eight deprecated placeholders.
- Removed heap deletion that migrates surviving blocks (`mi_heap_delete`). A
  heap is destroyed with everything in it; allocate what must outlive it from
  `Rimalloc`.
- Removed exclusive arenas, arena ids, the arena commit callback, block
  visiting, multiple subprocesses, and the statistics output callback from the
  core. None was reachable through the Rust or C API.
- Removed C's `destroy_on_exit` values above 1, which skip the automatic exit
  teardown so that the embedder can call `mi_process_done` itself; rimalloc has
  no explicit teardown entry point, so they could only switch teardown off.
  `RIMALLOC_DESTROY_ON_EXIT` takes `0` or `1`; any other value is invalid
  (a warning under `show_errors` or `verbose`) and keeps `0` (see
  `UPSTREAM_DIFF.md`).

### Fixed

- A free from another thread no longer adopts an abandoned page into a queue
  of its size that holds no pages, which C 3.3.2 does under every
  `page_reclaim_on_free` mode that reclaims at all, past the cross-thread
  checks (mostly used, threadpool, arena). Under the default mode only the
  page's own thread reclaims it on free, as documented. See `UPSTREAM_DIFF.md`.

- The main thread can call `mi_thread_done` and allocate again. Before, as in
  C mimalloc 3.3.2, that dereferenced null, and so did a thread reusing the
  main thread's id. Calling `mi_thread_done` twice no longer fails a debug
  assertion.
- Enable native macOS DYLD interposition with an SDK-defined malloc zone,
  ownership-aware system allocator fallback, correct errno and alignment
  behavior, and libc++ new/delete semantics. Add C/C++ injection tests for
  ordinary and secure/guarded builds.
- Promote the macOS zone to libmalloc's default zone so statically linked
  `interpose` programs, in every build profile, are overridden too; dyld
  ignores `__interpose` tuples outside dylibs loaded at launch.
- Serve interposed macOS `malloc`, `calloc`, `realloc`, `strdup`, and `strndup`
  from 16-byte aligned plain size classes. The aligned-allocation fallback
  doubled 1-15 byte blocks and grew power-of-two blocks above 4 KiB by 25%, and
  the string copies could be 8-byte aligned.
- Report `malloc_size` and zone ownership only for allocation starts, and free
  owned pointers with a single page-map lookup.
- Keep the macOS default and cached thread heaps and the thread id in Darwin TSD
  slots, as upstream does, instead of Rust thread locals whose first access
  allocates through libmalloc.
- Run process teardown at exit on Apple targets through `atexit`, so
  `MIMALLOC_SHOW_STATS` and `destroy_on_exit` work there.
- Build C shims for Cargo's macOS target architecture and rustc's deployment
  target instead of the host's.
- Leave `errno` unchanged in allocator OS memory calls, which `free` reaches.
- Preserve requested alignment for small allocations in the safe heap API.
- `Config::set_purge_delay_ms(0)` followed by a forced `collect` purges memory
  that was queued under the earlier delay. It was left committed.
- Charge committed bytes when an allocation first uses slices of an eagerly
  committed arena that it only partly had to commit. They were not counted, so
  `Stats::committed_bytes` under-reported.
- Set `errno` to `ENOMEM` when `realloc` is asked for an unallocatable size.
- Include the main heap's counters in exit statistics when `destroy_on_exit` is
  set.
- Refuse an arena too large for its own metadata (about 15.7 GiB) before
  mapping it, and split a larger `hooks::add_region` donation into several
  arenas.
- On Android, after process teardown that destroyed the allocator, interposed
  `malloc` returns to the bootstrap allocator; after an ordinary teardown it
  keeps using the allocator, not a 256-slot bootstrap table. (Linux and FreeBSD
  builds have no bootstrap allocator; see Performance.)
- A zeroing `realloc` that moves the block zeroes only the bytes past the old
  contents, and none that the new page already knows are zero.
- Arena allocation follows the calling thread's NUMA node for every heap. The
  main heap was pinned to node 0.
- `mimalloc_verbose` prints the real secure level and memory-tracking state.
- With `guarded`, dropping a `Heap` that still holds guarded blocks no longer
  leaves their guard pages protected in memory the arena reuses, which crashed
  the next allocation there.
- With `guarded`, stop sampling the inner allocation of an over-aligned
  request, as upstream does. It could return a guarded block that the caller
  then aligned inside, failing a padding check on the next use.
- Stop exporting libc and C++ allocator names on Apple targets. Without
  `interpose`, a binary's own `free` leaked libSystem buffers and its `realloc`
  of them returned NULL.
- Use `os_unfair_lock` for allocator locks on Apple targets instead of a busy
  spin, so a waiting thread lends its priority to the owner.
- Quiesce allocator locks around `fork` through `pthread_atfork`, so a child
  forked while other threads held an allocator lock no longer blocks on it.
- Pass the dynamic-library crate type to Cargo so macOS builds use the correct
  LTO mode.

- Initialize the allocator through a Mach-O constructor on macOS, avoiding
  bootstrap allocator exhaustion before the first explicit allocation call.
- Use Darwin memory-query and errno constants, the native `timeval` field
  width, byte units for peak RSS, and reusable-page decommit/reuse advice.
- Preserve requested Rust `Layout` alignment for small allocations and
  reallocations in release builds without debug padding.
- Exclude Linux THP accounting on other platforms and skip the Linux-only
  shared-library comparison benchmark on macOS.

### Safety

- Document the safe Rust API boundary, FFI unwind boundary, and `hooks::Platform`
  safety obligations (`docs/rust-safety-model.md`, `docs/unsafe-audit.md`).
- Guarantee zero-dereference safe `Rimalloc::owns` and `Heap::owns` checks and
  initialized/checked `Config::reserve_os_memory`.

### ABI

- Keep the default Rust `rlib` at 0 unmangled C exports and seal `rimalloc-capi`
  behind the 14-symbol `rimalloc_*` C API (`include/rimalloc.h`), with explicit
  libc/C++ interposition opt-in under `--features interpose`.
- Mark static archive artifacts preview-only until the static symbol contract,
  collision behavior, and checked static manifests are completed.

### Performance

- Repair the benchmark evidence layer with preallocated timed-region scratch,
  persistent remote-free topologies, explicit public/raw facade labels,
  fresh-process resource records, provenance manifests, and a reviewed
  artifact-aware median/p95 baseline.
- Interposed `malloc` and `free` on Linux and FreeBSD outside the x86-64
  assembly build (aarch64, riscv64) save no registers on the fast path and
  keep no bootstrap allocator, as the x86-64 assembly entries and C mimalloc
  do: the first `malloc` initializes the allocator. As there, an allocation
  after a teardown under `destroy_on_exit` uses the destroyed heaps (freeing
  an earlier block already did on every platform). On arm64 Linux this took
  the native Rust/C geomean from +15% to about +5%.
- Linux arm64 builds made in this repository use the ARMv8.1 atomic
  instructions (LSE) inline (`.cargo/config.toml`), as C mimalloc's default
  `-march=armv8.1-a` does, instead of a call per atomic operation into a
  run-time dispatch helper. On Google Axion, 13 scenarios: `malloc-large`
  -3.9%, `sh6benchN` -3.4%, `larsonN` -2.1%, `xmalloc-testN` -1.8%, geomean
  -0.5%; `rptestN` (+2.0%) and `glibc-thread` (+1.5%) lost time only outside
  the allocator's own code (profiled). On an ARMv8.0 CPU the library stops at
  initialization with a message; `RUSTFLAGS="-C target-feature=-lse"` builds
  for it. See `docs/platforms.md`.
- Large zero fills on hosted arm64 (`calloc`, zeroed reallocation, metadata)
  use `DC ZVA`, which zeroes a cache line without reading it; `faststrings`'
  memset stored every byte (sizes and layout: next entry). Google Axion:
  zeroed allocation of 256 B - 1 KiB -26%, 2-5.6 KiB -25% (level with glibc's
  memset), `rptestN` -6.0%. Only where `DCZID_EL0` allows it with 64-byte
  blocks; not on bare metal or with the embedder hooks backend, where memory
  may be device memory.
- Zero fills run dedicated zero-only kernels instead of `faststrings`' memset
  (no byte splat, no dispatch hop), which return the pointer, so that
  `rimalloc_zalloc` and the x86-64 assembly `calloc` tail-jump into them
  without a frame. x86-64 (AVX2 behind a cached CPUID check, SSE2 fallback):
  `calloc` of a reused block -4% to -8% at 16-256 B and -14% to -17% at
  320-512 B on a Ryzen 9 5950X, -13% to -20% at 320 B-1 KiB on a Xeon
  Platinum 8581C, nothing slower beyond noise. arm64: GPR stores to 64 B,
  NEON `stp q0, q0` to 255 B, and below 1.5 KiB `DC ZVA` with ordinary
  stores on only the first and last line, written before it, so that the
  first accesses to the block do not wait for a `DC ZVA`; glibc's layout from
  1.5 KiB. Neoverse N3 (Google Axion) `calloc` -7% to -14% at 16-256 B,
  -12% to -24% at 320 B-1 KiB and -3% to -10% at 1.25-4 KiB. Apple cores keep
  GPR stores up to 1 KiB: Apple M5 `rimalloc_zalloc` -6% to -16% at 16-256 B
  and 1.25-2 KiB, -10% at 512 B, +4% at 320 B. On aarch64 bare metal and
  with the hooks backend, zero fills stay on `faststrings`' NEON memset, which
  never uses `DC ZVA`: the embedder's memory need not be Normal memory, where
  it works.
- An arena purge pass that starts on a due deadline moves it a tenth of the
  purge delay ahead (at least 1 ms), as C's comment intends ("at most one purge
  per delay cycle"); C's store sits behind a condition the due check rules out,
  so while any arena's purge was pending, every page release on every thread
  ran a pass. Threads that find a pass running now see it with a load before
  the fork gate and the lock, and `AtomicTryLock::try_lock` tests before its
  compare-and-swap. Google Axion `rptestN`: -4.8%; `collect_arenas` samples
  1,135 -> 51.
- A page-queue search moves a full small-block page to the end of its queue,
  keeping at most `page_full_retain` (now 2, C's default; it was 0) waiting
  there (left in place; a search that already has a candidate stops at
  one no other thread freed into) and abandoning the one that filled first
  beyond that, instead of
  abandoning every full page at once: `rptestN` abandoned and reclaimed pages
  4.4 times as often as C. Upstream mimalloc-bench geomean -1.6% to -2.3% on
  arm64, AMD and Intel; `larsonN` -8% to -18%; peak RSS unchanged within a
  point. See `UPSTREAM_DIFF.md`.
- Aligned allocation that over-allocates takes `alloc_fast`, malloc's inline
  route (direct pages, else the generic path), instead of `theap_alloc`'s two
  framed calls: `alloc_request` and `theap_alloc` drop out of the `rptestN`
  profile (589 samples), -0.6%.
- `free` has no null test, as in C mimalloc: the page map finds no page for
  null, through a static empty map before initialization and after a
  destroying teardown. The x86-64 assembly `free` is 20 instructions (C: 19)
  and arm64's 23 (C: 21); sh8benchN on x86-64 runs 2.8% fewer instructions.
- Benchmark and profiling policy is documented in `docs/performance.md`.
- Release notes must attach or link a performance summary covering geomean
  Rust/C ratios, hot-path deltas, noisy watch items, release-blocking
  regressions, and raw Criterion or threshold CSV artifacts.

### Documentation

- Update `docs/abi.md`, `docs/api-inventory.md`, `docs/ffi-linking.md`,
  `docs/c-mimalloc-migration.md`, `docs/rust-safety-model.md`, and
  `docs/unsafe-audit.md` for the five-type Rust API and 14-symbol C API.
