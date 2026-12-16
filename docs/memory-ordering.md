# Memory Ordering Policy

This allocator mirrors mimalloc's C atomic contract while keeping Rust's
atomic casts behind crate-private typed wrappers. Memory ordering changes are
performance-sensitive and correctness-sensitive: every acquire, release,
acqrel, seq-cst, or relaxed operation must have an allocator invariant behind
it.

## Atomic Wrapper Boundary

Raw field-to-atomic casts are centralized in `src/allocator/block/atomic.rs`
and `src/allocator/page/model.rs` (alongside the scalar atomic wrappers in
`src/allocator/scalar.rs`). Allocator code should use the typed wrappers instead
of spelling `AtomicUsize::from_ptr`, `AtomicPtr::from_ptr`, or direct pointer
casts at call sites. This keeps provenance, alignment, and field-domain
assumptions visible at the boundary where C layout is reinterpreted as Rust
atomics.

`src/internal/atomic.rs` remains the C-shaped compatibility layer for the
upstream `mi_atomic_*` API. New internal code should prefer the typed wrappers
when it is operating on allocator metadata fields.

## Ordering Vocabulary

- `Relaxed` is allowed for telemetry, counters, timestamps, retry hints, and
  state bits where no memory publication or consumption is attached.
- `Release` publishes allocator metadata or ownership transitions that another
  thread may later observe.
- `Acquire` consumes metadata or ownership published by a release operation.
- `AcqRel` is used for read-modify-write transitions that both consume old
  state and publish new state.
- `SeqCst` is reserved for C API parity where upstream exposes that explicit
  ordering; it is not the default policy for allocator internals.

## Thread-Free Lists

Remote frees publish blocks to a page's thread-free list with `AcqRel` CAS
(`AtomicThreadFree::try_push`, `Relaxed` failure): `Release` publishes the
block's next link, and `Acquire` consumes prior owner mutations when the push
takes an unowned abandoned page. The owning thread detaches the list with a
wait-free `Acquire` swap (`AtomicThreadFree::detach_head`), claims abandoned
ownership with `Acquire` `fetch_or` (`AtomicThreadFree::claim_ownership`), and
releases ownership with `Release` CAS (`AtomicThreadFree::release_ownership`,
`Relaxed` failure). The owner bit is part of the same packed domain, so
ownership changes use the typed `AtomicThreadFree` helpers rather than untyped
integer atomics.

Relaxed loads of the packed thread-free word are only acceptable for empty
checks, retry loops, or inspections that do not dereference newly published
blocks. Taking or claiming ownership must go through `claim_ownership` or
`try_push` (preserving the owner bit and acquiring prior owner mutations).

## Page Ownership And Abandonment

Page owner and flag transitions are represented through `AtomicPageThreadId`.
Every load and atomic read-modify-write on `xthread_id` (`load`, `set_flags`,
`store_owner`) uses `Relaxed` ordering: every write is an atomic RMW preserving
concurrent flag bits (`HAS_INTERIOR_POINTERS`, `IN_FULL_QUEUE`), and plain
page-field publication (including `page->theap`) travels via
`AtomicThreadFree::release_ownership` (`Release`) → `claim_ownership` /
`try_push` (`Acquire`) as proved in `formal/Rimalloc/Proofs/ThreadId.lean`.

## Page Map And Metadata Publication

Page-map submaps and page-registration slots are published with `Release` /
`AcqRel` semantics. Arbitrary-pointer lookups without block hand-off
(`page_map::lookup_registered`, `page_map::lookup`) must load each level
with `Acquire` before dereferencing page metadata. Valid-pointer fast-path
lookups (`page_map::lookup_unchecked`) are already ordered after initialization and
registration via allocation plus program hand-off (`free_resolves` /
`userView`), so all three loads use `Relaxed`.

## Deferred Free Callback

The deferred-free function pointer and its argument are a publication pair.
The setter stores the argument and callback with release ordering; the caller
loads them with acquire ordering before invocation. This preserves callback
data visibility without requiring a global lock in the hot path.

## Arena State

Arena purge deadlines, delayed purge fields, in-use counts, and sub-process
arena counts use typed scalar wrappers. Release stores and acqrel
compare-exchanges publish state transitions that other threads may act on.
Relaxed reads remain appropriate for non-authoritative timestamps, counters,
or retry decisions where a stale value merely causes another scan or CAS.

## Thread Locals

Linux x86_64 TLS cells are not Rust atomics themselves, but the dynamic TLS
slot list and initialization state are shared allocator metadata:

- `mi_thread_locals_initialized` uses acqrel compare-exchange on first
  initialization and acquire on failed contenders.
- `mi_thread_locals_free` is stored with release, loaded with acquire, and
  drained with acqrel swap.
- `mi_thread_locals_version` is a generation counter guarded by the TLS lock,
  so relaxed loads/stores are sufficient.

## Locks And Once

Allocator locks publish protected writes on unlock and consume them on lock.
The atomic once implementation uses acquire on observation, acqrel on entry,
and release on completion, matching the upstream one-time initialization
contract.

## Stats And Diagnostics

Stats, error counters, benchmark counters, and test-only accounting may use
relaxed atomics when they do not publish allocator metadata and when stale
values do not change memory safety. If a diagnostic counter starts controlling
allocator behavior, its ordering must be re-audited.

## Verification

The minimum ordering at each thread-free, abandoned-bitmap and arena site is
derived and proved in the Lean model; see
[formal/CORRESPONDENCE.md](../formal/CORRESPONDENCE.md#required-orderings).
A change to one of those sites must keep at least that ordering, or change
the model and re-run `lake build` and `lake exe explore` in `formal/`.

Ordering-sensitive changes should run:

```sh
scripts/check-concurrency-models.sh
scripts/check-release-thread-stress.py
cargo test --workspace --all-targets --all-features
```
