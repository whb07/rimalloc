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

`src/internal/atomic.rs` provides the allocator's synchronization primitives
(`SyncCell`, `SyncSentinel`, `AllocLock`, `AllocMutex`, `AtomicTryLock`,
`ReentrantOnce`, and `ForkGateGuard`). Allocator subsystems use the typed
metadata wrappers when operating on page, block, arena, and heap fields.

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
(`page_map::lookup_registered`, `page_map::is_in_heap_region`) must load each
level with `Acquire` before dereferencing page metadata. Valid-pointer
fast-path lookups (`page_map::lookup_unchecked`, which `page_map::lookup`
delegates to on release builds without `secure` or foreign-pointer platforms)
are already ordered after initialization and registration via allocation plus
program hand-off (`free_resolves` / `userView`), so all three loads use
`Relaxed`.

## Arena State

Arena purge deadlines, delayed purge fields, in-use counts, and sub-process
arena counts use typed scalar wrappers. Release stores and acqrel
compare-exchanges publish state transitions that other threads may act on.
Relaxed reads remain appropriate for non-authoritative timestamps, counters,
or retry decisions where a stale value merely causes another scan or CAS.

## Thread Locals

Linux x86_64 TLS cells are not Rust atomics themselves, but the dynamic TLS
slot list and initialization state are shared allocator metadata:

- `THREAD_LOCALS_EVER_USED` is stored with `Release` after a thread allocates
  its first dynamic TLS table and loaded with `Acquire` during thread teardown
  (`thread_local::thread_done`).
- `THREAD_LOCALS_FREE` is stored with `Release`, loaded with `Acquire`, and
  drained with `AcqRel` swap under `THREAD_LOCALS_LOCK`.
- `THREAD_LOCALS_VERSION` is a generation counter guarded by `THREAD_LOCALS_LOCK`,
  so `Relaxed` loads/stores are sufficient.

## Locks And Once

Allocator locks publish protected writes on unlock and consume them on lock.
The atomic once implementation uses acquire on observation, acqrel on entry,
and release on completion, matching the upstream one-time initialization
contract.

The four metadata lists are owned by their locks: `Subproc::heaps`,
`HeapMeta::theaps`, `HeapMeta::os_abandoned_pages`, and `Tld::theaps` are each
an `AllocMutex<IntrusiveList<_>>`, so linking and unlinking needs the guard.
The one access outside the lock is heap destruction, which walks a snapshot of
the OS-abandoned list under its destroy epoch
(`HeapPtr::iter_os_abandoned_snapshot`). `arena_pages_lock`,
`arena_reserve_lock`, `THREAD_LOCALS_LOCK`, and `OPTIONS_LOCK` stay plain
locks: they serialize writes to atomics that readers load without the lock.

Lock order, outer to inner:

| Held | Then takes | Where |
|---|---|---|
| A heap's thread-heap list | a TLD's thread-heap list, `try_lock` only | `HeapPtr::drain_theaps` |
| A TLD's thread-heap list | a heap's thread-heap list, `try_lock` only | `TldPtr::abandon_and_drain_theaps` |
| Both thread-heap lists | the heap's OS-abandoned list | `ThreadHeapPtr::detach_locked` |
| A TLD's thread-heap list | the OS-abandoned list, arena locks, `PURGE_GUARD` | abandoning pages during thread teardown |
| A heap's `arena_pages_lock` | main-heap allocation: `arena_reserve_lock`, `PAGE_MAP_META` | `ensure_arena_pages` |
| `arena_reserve_lock` | arena registration, `PAGE_MAP_META` | `reserve_arena` |
| `THREAD_LOCALS_LOCK` | allocation and free | thread-local slot table growth |
| A `ReentrantOnce` | all of initialization | process and heap init |

The two thread-heap list locks are taken in either order, so the second is
always a `try_lock`; on contention the drain releases its lock, yields, and
retries. `OPTIONS_LOCK`, `DELAYED_OUTPUT`, and the subprocess heap list are
leaf locks: nothing is taken while they are held (`visit_heaps` callbacks must
not lock).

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
