# Explorer run report: rimalloc Lean model

2026-12-14, commit `379be0d7`.

The full bounded run passed every check: no race, no broken invariant, and
every deliberately broken variant was caught. It also shows that 9 of
mimalloc's 20 acquire/release halves at the modelled sites are not needed, so
rimalloc could relax them. Checking rimalloc against the model's assumptions
found one bug: `store_owner` can lose the has-interior-pointers flag.

## Summary

- **Model as written:** all instances are race-free and keep every
  invariant, from 20,499 states (interior pointers) to 3.68 million (heap
  delete and destroy).
- **Orderings:** exactly the 11 halves in `requiredOrders` produce a race
  when dropped. The other 9 halves mimalloc uses (it uses acquire-release at
  all 10 sites) produce none.
- **The thread-id word:** deciding the local free from a relaxed load of
  `xthread_id` alone, with no ghost holder check, is race-free in every
  instance, heaps included.
- **Heap precondition:** each of its parts, dropped alone, is caught. That
  includes the new part 4: after a delete, a thread whose page the walk took
  can still read its own id until it syncs with the delete's end.
- **Broken protocols:** a push that ignores the owned bit, an unabandon that
  does not wait, and a load that ignores coherence are all caught.
- **rimalloc divergence:** `AtomicPageThreadId::store_owner` writes the word
  with a load and a store where C uses an atomic or. A concurrent `fetch_or`
  of the interior flag can be lost, and a free of that interior pointer then
  corrupts the free list.

## What was run

`lake exe explore` (`Rimalloc/Explore.lean`) enumerates every reachable state
of small instances of the Lean model by breadth-first search. The core and
heap parts ran in parallel (`--core-only`, `--heap-only`) in about 15
minutes; run one after the other they take about 25.

| Instance | Shape | Word history | Used for | States |
| --- | --- | --- | --- | --- |
| A | 2 threads, 1 page id, 2 blocks, 1 slice | full, up to 3 writes per page | invariants, the word's theorems, decision by the word alone | 386,449 (mimalloc orderings), 671,817 (required) |
| B | 2 threads, 2 page ids on 1 slice, 1 block | collapsed to the latest write | slice reuse, the 20 ordering drops, two broken protocols | 868,989 (mimalloc), 1,518,609 (required) |
| I | 2 threads, 1 page of one 2-byte block on two 1-byte slices | full, up to 3 writes | interior pointers, flag and pointer resolution | 20,499 |
| Heap | 2 threads, 1 page, 2 blocks, main heap and one more | full, up to 3 writes | delete and destroy, the precondition drops | 3,682,226 (as modelled), 3,680,850 (decision by the word alone) |

On every state the explorer checks the protocol invariants that the proofs
establish in general. It also checks what the thread-id word decides: own id
implies holder, holder reads exact, interior flag seen. And it checks that
the page map names exactly the live pages' registered slices.

## Results

### Orderings

Each acquire and each release that mimalloc uses was dropped alone on
instance B. A needed half produces a race, or a broken invariant one step
before a race, within 2 to 9 steps. An unneeded half produces nothing over
the whole state space.

| Site (C) | Acquire | Release |
| --- | --- | --- |
| `push` (`mi_free_block_mt` CAS) | needed: race in 8 steps (the push takes the page) | needed: race in 6 steps (publishes the block's link) |
| `collect` (`mi_page_thread_free_collect`) | needed: race in 6 steps | not needed (1,567,129 states) |
| `claim` (`mi_arena_try_claim_abandoned`) | needed: race in 9 steps | not needed (2,526,277 states) |
| `unown` (`mi_abandoned_page_unown`) | not needed (879,789 states) | needed: race in 8 steps |
| `mapSet` (`_mi_arenas_page_abandon`, bitmap set) | not needed (868,989 states) | needed: race in 5 steps |
| `findClear` (`mi_bitmap_try_find_and_claim`) | needed: race in 5 steps | not needed (866,829 states) |
| `rearm` (failed claim puts the bit back) | not needed (868,989 states) | needed: freed slice misses an access, 8 steps |
| `unmapClear` (`mi_bitmap_clear_once_set`) | needed: freed slice misses an access, 8 steps | not needed (868,989 states) |
| `pageFree` (`mi_bbitmap_setN` on release) | not needed (868,989 states) | needed: freed slice misses an access, 2 steps |
| `pageAlloc` (`mi_bbitmap_try_find_and_clearN`) | needed: race in 3 steps | not needed (868,989 states) |

This answers mimalloc's own questions in `free.c` ("release is enough?"):
no at both sites. The push needs acquire as well, because it may take an
abandoned page. The collect needs acquire, not release.

### The thread-id word

- Interior pointers (instance I): the pointer the program holds always
  resolves to its block's start, and its holder always reads the interior
  flag set.
- Deciding the local free from a relaxed load of `xthread_id` alone is
  race-free on A, on I, and with heaps (3,680,850 states). This matches
  `free_local_owner`: the ghost holder check is implied.
- A load that may return a write the thread already knows is overwritten is
  caught: the thread frees locally into a page it gave up, which leaves the
  page stranded.

### Broken protocols

| Variant | Caught as |
| --- | --- |
| Push ignores the owned bit | a thread reads its own id without holding the page (the new word check catches it one step before the race) |
| Unabandon does not wait for the bit | a claimer on a page that is no longer mapped with its bit clear |
| The word's load ignores coherence | page with no holder and no allocated block: stranded |

### Heap precondition

Each part, dropped alone, is caught, and from every state of a delete the
walk can finish.

| Dropped | Caught as |
| --- | --- |
| no free during the walk | data race |
| … including remote (atomic) frees | a thread collects a page of the heap being deleted |
| no allocation during the walk | data race |
| quiescent at the start | the walk's claim fails on a held abandoned page |
| no live OS page | a live page is left in the freed heap |
| the walk may claim the deleting thread's own pages | the walk cannot finish |
| earlier work handed over | data race |
| no use of blocks while destroying | a freed slice misses an access to its last page |
| with the word deciding local frees: no free during the walk | data race |
| … and later frees sync with the delete's end (new part 4) | a thread reads its own stale id after the delete: init, delete start, walk claims the page, walk moves it, delete ends |

## What could be removed, and what must not

Nine ordering halves can be dropped at the modelled sites; nothing else in
the hot paths can, and one rimalloc write must be strengthened.

### Ordering halves rimalloc could relax

The proof (`requiredOrders_sufficient`) shows these suffice for any number of
threads; the run shows each kept half is needed.

| Site | rimalloc today | Could be | Where |
| --- | --- | --- | --- |
| `collect` | AcqRel | Acquire | `AtomicThreadFree::detach_head` |
| `claim` | AcqRel | Acquire | `AtomicThreadFree::claim_acq_rel` |
| `unown` | AcqRel | Release | `AtomicThreadFree::release_acq_rel` |
| `mapSet` | AcqRel | Release | `mi_bitmap_set` on `pages_abandoned` |
| `findClear` | AcqRel | Acquire | `mi_bitmap_try_find_and_claim` |
| `rearm` | AcqRel | Release | `mi_bchunk_set` in the claim visitor |
| `unmapClear` | AcqRel | Acquire | `mi_bitmap_clear_once_set` |
| `pageFree` | AcqRel | Release | `mi_bbitmap_setN` on `slices_free` |
| `pageAlloc` | AcqRel | Acquire | `mi_bbitmap_try_find_and_clearN` |

`push` must stay AcqRel: dropping either half races.

Caveats before taking any of these:

- On x86-64 nothing changes: every locked read-modify-write is a full
  barrier. The gain is on AArch64 (one-sided LSE forms); measure with
  `benches/`.
- The bitmap helpers in `src/internal/bitmap/bfield.rs` serve every bitmap
  (`slices_free`, `slices_committed`, purge, `pages_abandoned`). A weaker
  ordering needs per-call-site variants, and the other bitmaps' uses are not
  modelled.
- The model checks the accesses it names: page fields, header and page-map
  entries, block memory, `xthread_free`. A field outside it (stats,
  `page->theap`) may rely on the stronger ordering. Check each site against
  the C before relaxing, and add a loom test from the explorer's trace for
  each kept half.

### The thread-id word needs no acquire or release

Every load of `xthread_id` can stay relaxed, as it is in rimalloc. The
release on `compare_exchange_owner` is not needed for the three decisions the
model checks. It may still order `page->theap`, which is not modelled, so
keep it unless that is checked.

### Must not be removed

- Unabandon's wait for the bit (`mi_bitmap_clear_once_set`): without it the
  run finds a claimer on an unmapped page.
- The abandoned-mapped flag being set before the bitmap bit's release.
- Each part of the heap precondition, including the new part 4.

### Must be fixed: `store_owner` can lose the interior flag

The proofs assume every write to `xthread_id` is a read-modify-write of the
latest value. rimalloc's `AtomicPageThreadId::store_owner`
(`src/types/atomic/page_thread.rs:57`) is a relaxed load followed by a
relaxed store, used when a page is mapped
(`src/allocator/arena/abandoned.rs:405`). C uses `mi_atomic_or_relaxed`
there (`mi_page_set_abandoned_mapped`).

The C comment in `alloc-aligned.c:106` says a page may be abandoned right
after an over-aligned allocation, so another thread can map it while the
allocating thread sets has-interior-pointers with `fetch_or`. If that
`fetch_or` lands between `store_owner`'s load and store, the flag is lost. A
later `free` of the interior pointer then treats it as the block start and
corrupts the free list. The fix is a `fetch_or` (or a CAS loop) as in C.

## Limits

The run is a sanity check of the model on small instances; the general
claims rest on the Lean proofs, and the link to the Rust code is review only.

- **Small and bounded.** Two threads; at most two page ids, two blocks, two
  slices. Each page's thread-id word is cut off after three writes, so long
  abandon and reclaim cycles are not explored.
- **Collapsed history on B.** The 20 ordering runs see only the latest write
  of each word. They test orderings, not the word, which A, I and the heap
  instance cover with full histories.
- **Not explored, only proved.** Three threads, pages of different sizes
  sharing slices, and long histories: each exceeds the state budget.
- **Abstractions.** Steps interleave atomically with views per location; this
  is not full C11 weak memory, so loom remains the check for exact orderings.
  A block is one location and a page's non-atomic fields are one location.
- **Out of scope.** Choosing a page (size classes, queues), the
  over-allocation for aligned requests, the in-full-queue flag, stats,
  options, secure and guarded modes, the OS layer, fork and thread teardown.
- **Model, not code.** Nothing mechanically ties rimalloc to the model. The
  `store_owner` issue was found by reading the Rust against the model's
  assumption, not by the explorer.

## Next steps

1. Fix `store_owner` to a `fetch_or` (or CAS loop) as in C, and add a loom
   test: a mapping thread against a concurrent
   `set_flags(HAS_INTERIOR_POINTERS)`.
2. Turn the explorer's traces for the 11 needed halves into loom tests
   against the Rust atomics, so a relaxed ordering fails CI with the exact
   interleaving.
3. Only then, if AArch64 benchmarks show a gain, relax the nine halves one
   site at a time, after checking each against the C for fields the model
   does not cover.
4. Fix the safety comments on `mi_heap_delete_pages` and the public heap
   contracts, including heap precondition part 4.
