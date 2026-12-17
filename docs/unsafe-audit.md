# Unsafe Code Policy

Unsafe code is expected in this allocator, but each operation must have a local,
reviewable proof. This document defines the policy; it is not an inventory of
unsafe sites.

## Boundary rules

- Public C ABI and raw Rust entry points preserve mimalloc's pointer,
  nullability, ownership, alignment, callback, and threading contracts.
- The safe facade converts those contracts into owned values, lifetimes,
  initialized views, `Option`, and typed errors.
- Allocator metadata pointers originate from registered pages, arenas, heaps,
  thread heaps, subprocess state, or checked OS mappings before dereference.
- Pointer arithmetic stays within the allocation, page, arena, metadata, or
  buffer extent established by the surrounding operation.
- Cross-thread state changes use the typed atomic, ownership, abandonment,
  reclaim, callback, or lock protocol that owns the state.
- Unwinding must not cross an exported C ABI boundary.

The mechanical allocator core may retain C-shaped raw operations when that
keeps upstream behavior and generated code reviewable. New Rust-native helpers
should narrow the unsafe surface by validating once and returning a typed
value, not by wrapping and immediately reconstructing raw state.

## Kernels and `deny(unsafe_code)`

Unsafe code belongs in two places. The boundary is where a fact enters the
system from outside and unsafe cannot go away: OS memory and the platform
layer, initialization and thread-local state, and the entry points. The
kernels are where a protocol proved in `formal/` is encoded: page metadata
with its proofs, the page queues with their link operations, arena metadata
and the page map, blocks and free lists.
`BOUNDARY` and `KERNELS` in `scripts/unsafe-report.py` list them. Every other
module reaches zero unsafe and then carries `#![deny(unsafe_code)]`, so the
compiler keeps it there; test modules that build fixtures may
`#[allow(unsafe_code)]`.

`scripts/unsafe-report.py` shows what remains, and four figures for what
callers still have to promise: the `unsafe fn` count of everything but the
boundary, the unchecked capability constructors called, the places a raw page
handle is read as a held or live page on the caller's word, and the places a
capability is turned back into a raw handle.

Two obligations are deliberately nobody's to repeat at each call. That
platform callbacks stay valid and neither unwind nor re-enter the allocator is
the contract of the platform itself (`unsafe trait Platform` for the hooks
backend). That no teardown races a heap's use and no second page proof of it
is live is what `HeapToken::new` asks for, and every page proof's constructor
includes it. A function whose contract comes to nothing more than these, plus
what its argument types already say, is a safe function. `scripts/compare-release-assembly.py`
compares two builds function by function when a refactor has to show what
machine code moved.

## Safety documentation

Public unsafe functions require a `# Safety` section describing caller
obligations. Add a local safety comment only when an unsafe operation depends
on a non-obvious invariant that is not already enforced by its types,
validation, or surrounding contract. Do not annotate every unsafe block,
repeat caller contracts at each operation, or use subsystem-level slogans as
proof.

Safety comments are not assigned global IDs and are not mirrored into a
central evidence ledger. Tests and tools should be linked from the owning
module or protocol documentation only when that connection is not otherwise
obvious.

## Evidence

Choose evidence according to the risk:

- unit and property tests for checked arithmetic, layouts, state transitions,
  and boundary values;
- compile-time assertions for ownership capabilities and representation;
- ABI, layout, symbol, and C behavioral-parity checks for compatibility
  boundaries;
- Loom for modeled atomic publication and ownership protocols;
- Miri and strict-provenance tests for supported pointer-heavy paths;
- ASan, TSan, and Valgrind stress checks for allocation and lifecycle paths;
- fuzz regressions for parsers, pointer classification, allocation sequences,
  and state machines;
- release assembly and balanced benchmarks only for hot-path codegen claims.

Lexical unsafe counts are optional review aids. A count change is not itself a
safety result: the meaningful measures are fewer trusted callers, smaller
unsafe scopes, stronger typed boundaries, or removal of unsafe operations.

## Review checklist

For an unsafe change, verify:

1. Safe Rust cannot express the operation directly.
2. Any retained local comment states an operation-specific invariant rather
   than naming a subsystem or restating the caller contract.
3. Callers cannot bypass validation or forge ownership accidentally.
4. The operation is scoped no wider than the invariant requires.
5. Relevant boundary, concurrency, provenance, or compatibility tests cover
   the changed behavior.
6. Hot-path and ABI behavior remain unchanged unless the change explicitly
   intends and validates a difference.
