# Assembly And Platform Intrinsics Policy

This port uses small amounts of inline assembly, global assembly, naked
functions, TLS accessors, and platform syscalls to preserve mimalloc's C ABI
and Linux x86_64 hot paths. These sites are part of the allocator contract and
must be audited like unsafe code.

## Maintained Assembly Target

The maintained assembly target is Linux x86_64 GNU. Other translated platform
paths may be source-present, but they are not maintained until the platform
support document lists parity, ABI/layout, CI or local verification, and
benchmark evidence.

## TLS Accessors

Linux keeps its per-thread allocator state in one eight-word thread-local
block, `__rimalloc_tls_v1`, that `src/pal/tls/elf.rs` defines with
`global_asm!` in the thread-local data section. The symbol is global and
hidden. Its slots, in order, are the default thread heap, the cached thread
heap, the main-heap thread heap, the dynamic thread-local table and the
diagnostic recursion flag; the heap and table slots start at their empty
sentinels.

The accessors in the same file use the initial-exec model: a `@GOTTPOFF` load
and `fs:` addressing on x86_64, `:gottprel:` relocations and `tpidr_el0` on
aarch64. Scratch registers for the offset are declared as assembly outputs; the
call sites must not rely on their prior values. The C ABI fast paths read slot
0 of the block directly, so its layout is versioned in the symbol name.

## Malloc And Free Fast Paths

On Linux x86_64 with the fast malloc configuration, selected allocation entry
points are implemented with `#[unsafe(naked)]`, `naked_asm!`, or `global_asm!`
to avoid Rust prologue/epilogue code before the allocator reaches the thread
heap fast path. The exported ABI names include the C malloc surface and selected
C++ `operator new/delete` mangled symbols.

These entry points must preserve the platform ABI, branch to the normal Rust
fallback on slow paths, and avoid stack assumptions that Rust cannot verify.
Any change to registers, clobbers, symbol names, or fallback labels requires a
source audit and fast-path benchmark check.

## Hidden Symbols

Internal allocator globals used by assembly are hidden from the dynamic ABI.
`global_asm!` declarations and the Linux version script work together so that
implementation details such as heap sentinels and CPU thresholds do not become
public ABI. Public symbol changes must be reflected in the ABI policy and
symbol audit.

## Platform Primitives

The Linux maintained path depends on libc/pthread and kernel primitives such as
`mmap`, `munmap`, `mprotect`, `madvise`, `getrandom` or `/dev/urandom`, errno,
page-size queries, and TLS behavior. Platform-specific intrinsics and syscalls
belong behind the existing OS/primitive modules; callers should not duplicate
direct syscall or inline assembly logic outside those boundaries.

Windows, macOS, WASI, Emscripten, and other Unix-like translations are
source-present but not maintained targets unless `docs/platforms.md` says
otherwise.

## Change Requirements

Assembly or intrinsic changes must document:

- the exported or hidden symbol name,
- the ABI and target cfg,
- register inputs, outputs, and scratch values,
- stack assumptions,
- fallback path,
- feature gating,
- expected codegen invariant.

For hot-path assembly, run a benchmark smoke check first and escalate to a fuller
run when instruction shape, branches, TLS access, or allocator-wide behavior can
move.

## Verification

Relevant local checks are:

```sh
scripts/check-abi-symbols.sh
scripts/check-layout.sh
cargo test --workspace --all-targets --all-features
```

The ABI and layout checks inspect built artifacts. Targeted unit and integration
tests exercise the fallback and feature-gated paths.
