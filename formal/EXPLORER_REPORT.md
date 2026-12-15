# Explorer run report: rimalloc Lean model

2026-12-15 (rebased onto `origin/master` `97b9bb3b`).

The full bounded run passed every check: no race, no broken invariant, and
every deliberately broken variant was caught. It also shows that 9 of
mimalloc's 20 acquire/release halves at the modelled sites are not needed
*within the Lean model* (see caveats below before relaxing any bitmap site in
rimalloc). Checking rimalloc against the model's assumptions found one real
bug (`store_owner` could lose the has-interior-pointers flag) and stale
heap-teardown safety comments permitting remote frees; both have been fixed in
Rust.

> **Changes incorporated into this run (relative to the earlier `379be0d7` run):**
> - **Fixed in Rust:** `AtomicPageThreadId::store_owner`
>   (`src/types/atomic/page_thread.rs`) is now a relaxed CAS loop with Loom test
>   `store_owner_racing_with_interior_flag_preserves_both`
>   (`src/types/atomic/concurrency_models.rs`). The `# Safety` comments in
>   `src/allocator/arena/heap_pages.rs` and `src/allocator/heap.rs` now document
>   the full `rimalloc` v2 heap-destroy precondition (removing stale comments
>   that permitted concurrent remote frees).
> - **Aligned with `rimalloc` v2 & hardened in Lean:** `Out.rmwTf` now checks
>   `hdr` visibility before acquire; `step .release` excludes `.claimed`;
>   `Arena.step .commit` checks the local claimed range rather than ghost
>   `owner`; `freeLocal` drops the ghost holder check so `step` and `hstep`
>   model the relaxed-load decision directly; `Model/Heap.lean` directly models
>   `rimalloc` v2's destroy-only teardown with unconditional OS-page destruction
>   and no post-destroy barrier (`hfree_local_owner` holds on every live page of
>   unrelated heaps); and `Explore.lean` raises `instI` to `xcap := 5` under
>   both `mimallocOrders` and `requiredOrders` and replaces the old delete/OS
>   precondition checks with `skipOsPages`.

## Summary

- **Model as written:** all instances are race-free and keep every invariant,
  from `385,895` states (instance A, mimalloc orderings) and `1,008,741` /
  `1,408,077` states (instance I at `xcap = 5`) to `2,336,660` states
  (`rimalloc` v2 heap destroy with arena and OS-backed pages).
- **Orderings:** exactly the 11 halves in `requiredOrders` produce a race (or
  a broken slice-reuse invariant) when dropped. The other 9 halves mimalloc
  uses (it uses acquire-release at all 10 sites) produce none in the Lean model.
- **The thread-id word:** `step` and `hstep` themselves decide the local free
  path from a relaxed load of `xthread_id` alone (no ghost holder guard), and
  are race-free in every instance, heaps included.
- **Heap destroy precondition:** all 8 broken variants are caught, including
  skipping OS-backed pages (`skipOsPages`), skipping own-theap pages
  (`skipOwnPages`), and concurrent remote frees (`pushDuringDestroy`).
- **Broken protocols:** a push that ignores the owned bit, an unabandon that
  does not wait, and an incoherent word load (`incoherentFree`) are all caught.
- **rimalloc fixes:** `AtomicPageThreadId::store_owner` is now a relaxed CAS
  loop (Loom-tested), and heap-destroy safety comments match the full
  precondition.

## What was run

`lake exe explore` (`Rimalloc/Explore.lean`) enumerates every reachable state
of small instances of the Lean model by breadth-first search (`--core-only` in
10m45s, `--heap-only` in 2m03s including build; ~13 minutes sequentially).

| Instance | Shape | Word history | Used for | States |
| --- | --- | --- | --- | --- |
| A | 2 threads, 1 page id, 2 blocks, 1 slice | full, up to 3 writes per page | invariants, word-decided `freeLocal`, `incoherentFree` | 385,895 (mimalloc orderings), 671,241 (required) |
| B | 2 threads, 2 page ids on 1 slice, 1 block | collapsed to the latest write | slice reuse, the 20 ordering drops, `brokenPush`/`brokenUnmap` | 784,573 (mimalloc), 1,361,049 (required) |
| I | 2 threads, 1 page of one 2-byte block on two 1-byte slices | full, up to 5 writes (`xcap = 5`) | interior pointers, full abandon/map/reclaim cycles, pointer resolution | 1,008,741 (mimalloc), 1,408,077 (required) |
| Heap | 2 threads, 1 page, 2 blocks, arena + OS pages, main heap and one more | full, up to 3 writes | `rimalloc` v2 destroy, per-page `ownCheck`, 8 broken variants | 2,336,660 |

On every state the explorer checks the protocol invariants that the proofs
establish in general. It also checks what the thread-id word decides: own id
implies holder (on heaps, for every live page outside a currently-destroying
heap), holder reads exact, interior flag seen. And it checks that the page map
names exactly the live pages' registered slices.

## Results

### Orderings

Each acquire and each release that mimalloc uses was dropped alone on
instance B. A needed half produces a race, or a broken invariant one step
before a race, within 2 to 9 steps. An unneeded half produces nothing over
the whole state space.

| Site (C) | Acquire | Release |
| --- | --- | --- |
| `push` (`mi_free_block_mt` CAS) | needed: race in 8 steps (the push takes the page) | needed: race in 6 steps (publishes the block's link) |
| `collect` (`mi_page_thread_free_collect`) | needed: race in 6 steps | not needed (1,440,025 states) |
| `claim` (`mi_arena_try_claim_abandoned`) | needed: race in 9 steps | not needed (2,385,381 states) |
| `unown` (`mi_abandoned_page_unown`) | not needed (794,293 states) | needed: race in 8 steps |
| `mapSet` (`_mi_arenas_page_abandon`, bitmap set) | not needed (784,573 states) | needed: race in 5 steps |
| `findClear` (`mi_bitmap_try_find_and_claim`) | needed: race in 5 steps | not needed (782,629 states) |
| `rearm` (failed claim puts the bit back) | not needed (784,573 states) | needed: freed slice misses an access, 8 steps |
| `unmapClear` (`mi_bitmap_clear_once_set`) | needed: freed slice misses an access, 8 steps | not needed (784,573 states) |
| `pageFree` (`mi_bbitmap_setN` on release) | not needed (784,573 states) | needed: freed slice misses an access, 2 steps |
| `pageAlloc` (`mi_bbitmap_try_find_and_clearN`) | needed: race in 3 steps | not needed (784,573 states) |

This answers mimalloc's own questions in `free.c` ("release is enough?"):
no at both sites. The push needs acquire as well, because it may take an
abandoned page. The collect needs acquire, not release.

### The thread-id word

- Interior pointers (instance I, `xcap = 5`): across 1,008,741 states
  (`mimallocOrders`) and 1,408,077 states (`requiredOrders`), including full
  abandon/map/reclaim + `markInterior` write cycles, the pointer the program
  holds always resolves to its block's start, and its holder always reads the
  interior flag set.
- Deciding the local free from a relaxed load of `xthread_id` alone is now
  built directly into `step` and `hstep`, and is race-free on A, B, I, and
  Heap (2,336,660 states). This matches `free_local_owner` and
  `hfree_local_owner`.
- A load that may return a write the thread already knows is overwritten
  (`incoherentFree`) is caught: the thread frees locally into a page it gave
  up, which leaves the page stranded.

### Broken protocols

| Variant | Caught as |
| --- | --- |
| Push ignores the owned bit | a thread reads its own id without holding the page (the word check catches it one step before the race) |
| Unabandon does not wait for the bit | a claimer on a page that is no longer mapped with its bit clear |
| The word's load ignores coherence (`incoherentFree`) | page with no holder and no allocated block: stranded |

### Heap destroy precondition (`rimalloc` v2)

All 8 broken variants are caught, and from every state of a destroy (arena or
OS-backed pages) the walk can finish.

| Broken variant | Caught as |
| --- | --- |
| a block is freed during the walk (`freeDuringDestroy`) | data race |
| a block is freed remotely during the walk (`pushDuringDestroy`) | a thread collects a page of the heap being destroyed |
| the heap is allocated in during the walk (`allocDuringDestroy`) | data race |
| the walk starts while a free or claim is in progress (`notQuiescent`) | the walk's claim fails on a held abandoned page |
| the walk skips OS-backed pages (`skipOsPages`) | a live page is left in the freed heap |
| the walk cannot claim the destroying thread's own pages (`skipOwnPages`) | the walk cannot finish |
| earlier work on the heap is not handed over (`noHandOver`) | data race |
| a block is used while the heap is destroyed (`useDuringDestroy`) | a freed slice misses an access to its last page |

## What could be removed, and what must not

Nine ordering halves can be dropped at the modelled sites (subject to the
bitmap caveats below); nothing else in the hot paths can, and one rimalloc
write (`store_owner`) was strengthened to a relaxed CAS loop.

### Ordering halves the model does not need (with bitmap caveats)

The proof (`requiredOrders_sufficient`) shows these suffice *within the Lean
model* for any number of threads; the explorer run shows each kept half is
needed.

| Site | rimalloc today | Model needs | Where |
| --- | --- | --- | --- |
| `collect` | Acquire (wait-free `swap`) | Acquire | `AtomicThreadFree::detach_head` |
| `claim` | Acquire (`fetch_or`) | Acquire | `AtomicThreadFree::claim_ownership` |
| `unown` | Release (failure `Relaxed`) | Release | `AtomicThreadFree::release_ownership` |
| `mapSet` | AcqRel | Release | `BitmapRef::set_bit` on `pages_abandoned` |
| `findClear` | AcqRel | Acquire | `BitmapRef::try_find_and_claim` |
| `rearm` | AcqRel | Release | `BitmapRef::set_bit` in `BitmapRef::try_find_and_claim` (`src/internal/bitmap.rs:884`) |
| `unmapClear` | AcqRel | Acquire | `BitmapRef::clear_once_set` |
| `pageFree` | AcqRel | Release | `BinnedBitmapRef::set_range` on `slices_free` |
| `pageAlloc` | AcqRel | Acquire | `BinnedBitmapRef::try_find_and_clear` |

`push` must stay AcqRel: dropping either half races.

Caveats before taking any of these:

- **The six bitmap sites (`mapSet`, `findClear`, `rearm`, `unmapClear`,
  `pageFree`, `pageAlloc`) are NOT proved safe to relax in rimalloc.** The Lean
  model treats each bit independently and omits shared 64-bit `bfield` words,
  the `chunkmap` summary Dekker synchronisation
  (`src/internal/bitmap/chunkmap.rs`), and interactions with purging,
  `slices_committed`, and `slices_dirty`. Do not weaken the bitmap helpers
  without modelling the real bitmap/chunkmap protocol and testing with Loom.
- On x86-64 nothing changes: every locked read-modify-write is a full
  barrier. The gain is on AArch64 (one-sided LSE forms); measure with
  `benches/`.
- The bitmap helpers in `src/internal/bitmap/bfield.rs` serve every bitmap
  (`slices_free`, `slices_committed`, purge, `pages_abandoned`). A weaker
  ordering would also need per-call-site variants.
- Even for the three `xthread_free` sites (`collect`, `claim`, `unown`), the
  model checks only the accesses it names: page fields, header and page-map
  entries, block memory, `xthread_free`. A field outside it (stats,
  `page->theap`) may rely on the stronger ordering. Check each site against
  the C before relaxing, and add a loom test from the explorer's trace for
  each kept half.

### The thread-id word needs no acquire or release

Every load and RMW of `xthread_id` (`load`, `set_flags`, `store_owner`,
`compare_exchange_owner`) now uses `Relaxed` in rimalloc: plain page fields
(including `page->theap`) are published exclusively via
`AtomicThreadFree::release_ownership` (`Release`) → `claim_ownership` /
`try_push` (`Acquire`), verified by both Lean (`Proofs/ThreadId.lean`) and Loom
(`relaxed_xthread_id_cas_and_unown_release_publish_theap`).

### Must not be removed

- Unabandon's wait for the bit (`BitmapRef::clear_once_set` / `mi_bitmap_clear_once_set`): without it the
  run finds a claimer on an unmapped page.
- The abandoned-mapped flag being set before the bitmap bit's release.
- Each part of the heap destroy precondition, plus walking OS-backed pages.

### Fixed: `store_owner` could lose the interior flag

The proofs assume every write to `xthread_id` is a read-modify-write of the
latest value. At `379be0d7`, rimalloc's `AtomicPageThreadId::store_owner`
(`src/types/atomic/page_thread.rs`) was a relaxed load followed by a relaxed
store, used when a page is mapped (`src/allocator/arena/abandoned.rs`). C uses
`mi_atomic_or_relaxed` there (`mi_page_set_abandoned_mapped`).

The C comment in `alloc-aligned.c:106` says a page may be abandoned right
after an over-aligned allocation, so another thread can map it while the
allocating thread sets has-interior-pointers with `fetch_or`. If that
`fetch_or` lands between `store_owner`'s load and store, the flag is lost. A
later `free` of the interior pointer then treats it as the block start and
corrupts the free list. `store_owner` has since been fixed to a relaxed
`compare_exchange_weak` loop preserving concurrently set flags, with Loom test
`store_owner_racing_with_interior_flag_preserves_both` in
`src/types/atomic/concurrency_models.rs`.

## Limits

The run is a sanity check of the model on small instances; the general
claims rest on the Lean proofs, and the link to the Rust code is review only.

- **Small and bounded.** Two threads; at most two page ids, two blocks, two
  slices. Instance I runs at `xcap = 5` (covering a full
  `init → abandon → map → unmap/reclaim` + `markInterior` write cycle), while
  A and Heap cut off `xhist` at 3 writes (`xcap = 3`).
- **Collapsed history and 1-block limit on B.** The 20 ordering runs on
  instance B use `blocks = 1` and `xfull = false`, which collapses each word's
  history to its latest write and leaves multi-block partial collection
  (collecting non-empty blocks below the anchor) and non-empty-`tf` `unown`
  unexercised during the ordering sweep. Those paths and full word histories
  are verified by the general Lean proofs (and on A, I, and Heap), not
  exercised by the B ordering drops.
- **Not explored, only proved.** Three threads, pages of different sizes
  sharing slices, and long histories: each exceeds the state budget.
- **Abstractions.** Steps interleave atomically with views per location; this
  is not full C11 weak memory, so loom remains the check for exact orderings.
  A block is one location and a page's non-atomic fields are one location.
- **Out of scope.** Choosing a page (size classes, queues), the
  over-allocation for aligned requests, the in-full-queue flag, bitmap
  `chunkmap` Dekker synchronisation, stats, options, secure and guarded modes,
  the OS layer, fork and thread teardown.
- **Model, not code.** Nothing mechanically ties rimalloc to the model. The
  `store_owner` issue was found by reading the Rust against the model's
  assumption, not by the explorer.

## Next steps

1. **Done:** Loom models covering all 11 needed ordering halves, the bitmap
   `bfield`/`chunkmap` Dekker synchronization (`src/internal/bitmap/chunkmap.rs`),
   the three-level `page_map` lookup publication chain (both `Acquire` checked
   lookups and `Relaxed` post-handoff unchecked lookups), and relaxed
   `xthread_id` CAS + `page->theap` publication now live in
   `src/types/atomic/concurrency_models.rs` (16 models, run via
   `./scripts/check-concurrency-models.sh`). Wire `check-concurrency-models.sh`
   into CI so any weakened ordering fails automatically.
2. **Done (for `xthread_free`, `xthread_id`, and unchecked `page_map`):**
   rimalloc now uses wait-free `Acquire` `swap` in `detach_head`, `Acquire`
   `fetch_or` in `claim_ownership`, `Release` CAS (`Relaxed` failure) in
   `release_ownership`, `Relaxed` CAS failure in `try_push`, `Relaxed` CAS in
   `AtomicPageThreadId::compare_exchange_owner`, and `Relaxed` loads in
   `_mi_unchecked_ptr_page`. Keep `AcqRel` on all six bitmap sites (the Loom
   `chunkmap` test demonstrates that dropping `Release` on `chunkmap` set or
   `Acquire` on `chunkmap` clear breaks Dekker visibility).
