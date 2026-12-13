# Platform Support

The maintained target for this port is currently Linux x86_64 GNU.

Production status:

- Supported: Tier S safe Rust facade, Tier U unsafe callback guards, and Tier C
  dynamic C ABI release artifacts `c-abi-cdylib` and `interpose-cdylib`.
- Preview-only: staticlib release artifacts `c-abi-static-preview` and
  `interpose-static-preview`.
- Unstable: Tier R raw Rust facade path stability, translated implementation
  modules, internal strict types, extension ABI, and static archive internal
  symbols.
- Unsupported: source-present non-maintained platforms are not release artifact
  targets.
- Maintained target: Linux x86_64 GNU only.

## Tier 1

### Linux x86_64 GNU

Maintained for local development and release evidence.

Assumptions:

- ELF dynamic linking and Linux symbol visibility.
- pthread-compatible locking and TLS behavior.
- mmap, munmap, mprotect, madvise, getrandom or `/dev/urandom`, and libc errno.
- page-size and huge-page behavior matching the translated upstream Linux path.
- benchmark evidence is gathered on this tier unless a report says otherwise.

## Other Targets

Every target the crate builds for is claimed by exactly one backend of the
platform abstraction layer in `src/pal/`; any other target fails with a single
`compile_error!`. `PAL_SPEC.md` is the design, and its section 14 records what
has been verified on each target.

| Target | Backend | Status |
| --- | --- | --- |
| `x86_64-unknown-linux-gnu` | `linux` | Maintained (above) |
| `aarch64-unknown-linux-gnu`, `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl` | `linux` | Builds and passes the test suite; not maintained |
| `aarch64-apple-darwin`, `x86_64-apple-darwin` | `apple` | Builds; `aarch64` passes the test suite and DYLD interposition; not maintained |
| `x86_64-unknown-none`, `aarch64-unknown-none` | `hooks` | Builds and links; behaviour is tested by forcing the backend on a host |
| `x86_64-pc-windows-msvc`, `aarch64-pc-windows-msvc` | `windows` | Builds; never run |
| `riscv64gc-unknown-linux-gnu` | `linux` | Builds; unit tests pass under user-mode emulation |
| `aarch64-linux-android` | `linux` | Builds; never run |
| `x86_64-unknown-freebsd` | `freebsd` | Builds; never run |
| 32-bit targets, WASI, Emscripten, everything else | none | Rejected at compile time |

A target that builds is not a maintained target. Promotion still requires the
checklist below.

CI runs smoke validation for Linux aarch64 and macOS, and a compile matrix
(`scripts/check-compile-matrix.py`) that builds every target above and checks
that unsupported ones are rejected with one error. The workflow labels those
jobs as:

- `Linux aarch64 smoke validation`
- `macOS ARM64 allocator validation`
- `Target compile matrix`
- `No-OS backend on a host`
- `Windows smoke validation`

## No Operating System

On `target_os = "none"` targets the crate selects the `hooks` backend and
exports `rimalloc::hooks`. The embedder implements `hooks::Platform` (the
calling thread's context, an optional page allocator, the address span),
registers it with `set_platform!`, calls `hooks::thread_exit()` when a thread
ends, and, with no page allocator, donates memory with `hooks::add_region`.
`PAL_SPEC.md` section 7.5 states the obligations.

Arenas come in units of 32 MiB. A donated region is used in whole arenas after
the page map that covers it is carved from its front. The first region also
holds the page map's top level, whose size follows the platform's address
span: 4 MiB at 48 address bits, a few pages at 40 and below. With a 30-bit
span a 64 MiB region yields one 32 MiB arena, about 27 MiB of it allocatable as 1 MiB
blocks. A region out of bounds or too small for an arena and its carve is
refused untouched (if the 160-arena table is full, `add_region` returns `false`
and the region may already hold page-map entries and must not be reused). With a page
allocator, the allocator asks for 32 MiB at a time by default (the
`arena_reserve` option).

`scripts/check-hooks-backend.sh` runs the backend on a POSIX host with
`--cfg mi_pal="hooks"`.

## macOS ARM64 Rust Validation

The Rust allocator is validated locally on `aarch64-apple-darwin` with Rust
1.92.0, Darwin 25.4.0, and 16 KiB OS pages. The macOS ARM64 CI job runs default
and all-feature debug tests, release Rust tests with and without `interpose`,
Clippy, C header layout parity,
and native AddressSanitizer and ThreadSanitizer checks. Native regression tests
cover process initialization, thread identity, OS page size and physical memory
discovery, Darwin constants and `timeval` layout, peak RSS units, and kernel reusable-page
state across decommit/reuse. Release tests cover small allocations whose
alignment exceeds their size, including zeroed allocation and reallocation,
through both `MiMalloc` and the safe heap API.

As in upstream mimalloc, the default and cached thread heaps live in Darwin TSD
slots 108 and 109 and the thread id is read from slot 0, on arm64 and x86_64.
Unlike a Rust thread local, these slots exist before a thread's first
allocation, so the allocation path never calls back into `malloc` through
dyld's lazy thread-local setup. The x86_64 build is tested under Rosetta 2,
which does not emulate reusable-page accounting; that kernel check is skipped
when the process is translated.

To reproduce the native sanitizer checks:

```sh
SANITIZER=address SANITIZER_TARGET=aarch64-apple-darwin scripts/check-sanitizers.sh
SANITIZER=thread SANITIZER_TARGET=aarch64-apple-darwin scripts/check-sanitizers.sh
```

Source-built dylibs also support DYLD interposition, and statically linked
`interpose` programs are overridden through the default malloc zone, with C and
C++ consumer validation in `scripts/check-macos-interpose.py`. See
[macOS DYLD interposition](ffi-linking.md#macos-dyld-interposition) for the build
command, tested behavior, and zone introspection limitations. This does not
promote macOS into the Linux release-asset packaging pipeline.

The Linux-only shared-library comparison benchmark skips on macOS; portable
benchmark smoke tests run, but comparative macOS performance has not been
established. Current RSS still uses allocator committed bytes as an estimate;
peak RSS is queried from the OS. Valgrind tracking falls back to no-op shims
when Valgrind headers are absent, so an all-features pass is not Valgrind evidence.

## Unsupported Target Reports

Release notes must not market source-present or smoke-only targets as
maintained. Use this language unless a platform has completed the promotion
checklist:

```text
Linux x86_64 GNU is the only maintained target. Linux aarch64, macOS, Windows,
FreeBSD, Android, riscv64 Linux, and freestanding `hooks` targets are
smoke-tested or source-present only unless promoted in docs/platforms.md.
Reports on those targets are triaged as portability issues and are not release
blockers unless they reproduce on Linux x86_64 GNU or expose a cross-platform
safety/security bug.
```

## Platform Promotion Checklist

A source-present platform can be promoted to maintained target status only when
the release owner records all of the following evidence in this document or a
linked release signoff artifact:

- Compile and test CI for the platform, including the default library build and
  the relevant feature combinations for that target.
- ABI/layout checks where the platform has a C ABI story, including
  `scripts/check-layout.sh` or a platform-specific equivalent that verifies
  public `repr(C)` layouts, constants, callback signatures, and symbol
  expectations.
- C and C++ link tests where FFI artifacts are claimed, including consumer
  coverage equivalent to `scripts/check-release-artifact-consumer.py`,
  `scripts/check-release-link-metadata.py`,
  `scripts/check-release-dlopen.py`,
  `scripts/check-release-ld-preload.py`, and
  `scripts/check-release-cxx-artifacts.py` when those modes apply.
- Sanitizer or equivalent hardening evidence, such as ASan/TSan, Miri,
  Valgrind, platform-native memory diagnostics, or a written explanation for
  why the platform cannot run those tools with comparable coverage.
- Platform primitive audit covering allocator OS calls, TLS, locking, entropy,
  stderr/output routing, page-size discovery, huge-page behavior, and dynamic
  loader behavior for that platform.
- Benchmark evidence on the promoted platform, or an explicit performance
  caveat stating which workloads lack measurement and why promotion is still
  acceptable.
- Documented limitations covering unsupported features, smoke-only paths,
  required toolchains, known behavioral divergences, and release triage policy.

Until every checklist item is complete, the platform remains source-present or
smoke-tested only, not maintained.

## no_std

The crate is `#![no_std]` outside test builds on every target. The `std`
feature links `std` and only adds panic catching around user callbacks; it
selects no platform code. A `#![no_std]` binary with its own panic handler can
depend on the crate, with any of its features
(`scripts/check-no-std-consumer.sh`): the crate never defines a panic handler.
The C artifacts are built by the `capi` crate, which does.

Hosted backends call the system C library, which does not conflict with
`no_std`. A default build needs no C compiler.

## Build Tools

`build.rs` intentionally invokes the platform C compiler, C++ compiler, and
archiver directly through `CC`, `CXX`, and `AR` environment variables, defaulting
to `cc`, `c++`, and `ar`. This keeps the C/C++ shim build behavior explicit for
ABI interposition work. `scripts/check-build-tools.sh` verifies that missing
tools fail with actionable remediation hints.
