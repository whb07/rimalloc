# A Lean 4 model of mimalloc's design

This is a machine-checked model of the protocols mimalloc 3.3.2 and rimalloc
rely on. It states what must stay true when the Rust code changes, and proves
it. It models the design (ownership, free lists, abandonment, arena slices,
heaps, publication of memory between threads), not the code. Layout,
inlining, batching and most control flow can change freely as long as the
transitions in [CORRESPONDENCE.md](CORRESPONDENCE.md) keep their guards and
orderings.

## Checking it

```sh
cd formal
lake build            # every theorem; fails on any error
grep -rn "sorry\|admit" Rimalloc   # must print nothing
lake exe explore      # bounded exploration (~22 min; ~17 min in parallel with --core-only / --heap-only)
```

The toolchain is pinned in `lean-toolchain` (Lean 4.36.0, installed by
`elan`). There are no dependencies beyond Lean's core library.

## What is proved

| Layer | Files | Main theorems |
|---|---|---|
| L0 contract | `Spec/Heap.lean` | `Step.wf`: malloc, free, realloc and bulk free keep live allocations non-empty and disjoint |
| L1 one page | `Model/Page.lean`, `Proofs/PageInv.lean`, `Proofs/Refine.lean` | `inv_*`: every block is in exactly one of free, local free, thread-free or allocated, and `used` is exact; `refines`: a page implements the contract for requests that fit it |
| L2 threads and slices | `Model/Protocol.lean`, `Model/Invariant.lean`, `Proofs/Step.lean`, `Proofs/Protocol.lean`, `Proofs/ThreadId.lean` | `reachable_inv`, `reachable_raceFree`: for any number of threads, blocks and slices and any orderings at least `requiredOrders` (mimalloc's: `mimallocOrders_sufficient`), the invariant holds and no step accesses memory whose latest write it has not seen — including `freeLocal` decided solely by a relaxed load of `xthread_id` |
| Reuse | `Proofs/Reuse.lean` | `reachable_reuse`: pages are placed on any free slices, a released page's slices are reused by pages of any geometry, and whoever has seen a location of a page's memory has seen every location of the pages that held its slices before |
| L2 → L0 | `Proofs/Linearize.lean` | `linearizes`: every step is one contract step or invisible to the contract (the contract sees, for each allocated block, the memory from the pointer handed out, possibly into the block, to the block's end); `absL_wf`: live allocations never overlap, which follows from slice ownership; `pageMap_sound`: the slice owners name the right page for every byte of a live block; `free_resolves`: for every pointer the program holds, including over-aligned interior ones, the page map names its page and `_mi_page_ptr_unalign` (taken when the load shows the interior flag) finds the start of its block |
| Thread-id word | `Proofs/ThreadId.lean`, `Proofs/HeapThreadId.lean` | `free_local_owner`: a thread whose relaxed load of `xthread_id` returns its own id holds the page, in its theap, so `mi_free`'s local path is safe; `holder_reads_exact` / `holder_mapped_iff`: the holder's relaxed load gives the page's current owner and (for non-claimed pages) abandoned-mapped state; with heaps, `hfree_local_owner` holds per page whenever the page is neither in nor moved from a currently-deleting heap |
| L3 arena | `Model/Arena.lean`, `Proofs/Arena.lean`, `Proofs/Slices.lean` | `owns_disjoint`, `owner_stable`: slice claims are exclusive even though they clear and roll back one bit at a time; `committed_only_owner`: committing within a claimed range only ever touches slices owned by that agent (derived from `Inv`, not a ghost guard); `arena_refines`, `init_claims`, `release_frees`: the bit-by-bit claim implements the atomic slice claims the page model uses |
| Heaps | `Model/Heap.lean`, `Proofs/Heap.lean`, `Proofs/HeapThreadId.lean` | `hreachable_inv`, `hreachable_raceFree`: `mi_heap_delete` and `mi_heap_destroy` keep every invariant and never race (including `freeLocal` decided by `xthread_id` alone), under the precondition stated as guards; `delete_progress`: the walk can always take a step or finish; `delete_claim_unowned`: its claim of an abandoned page never fails; `hlinearizes`: a delete is invisible to the contract and a destroy frees each page's live blocks in one step |

The invariants also give:

- **One holder.** Only the thread holding a page touches its non-atomic
  fields. This follows from race freedom on `Loc.fields`.
- **No lost or duplicated block.** This follows from the L1 partition (`live`).
- **Safe release and reuse.** A page is released only when nothing is
  allocated and nothing is on its thread-free list, and no claimer is looking
  at it. Its slices' messages then carry every access to its memory
  (`SliceInv.free`). The next page on any of those slices starts after all of
  them, and so does every later access to that page (`reachable_reuse`).
- **Unabandon ends.** While a mapped page's bit is clear, a claimer exists
  that will set it again (`waitEnds`).
- **Never stranded.** A live page with no holder still has an allocated block,
  and freeing that block will take the page (`notStranded`).

### What the statements do not say

- `absL_wf` is about the *set* of live allocations. That a block is never
  handed out twice is `linearizes`: a `malloc` must return a block disjoint
  from every live one.
- An allocation is served from a page whose blocks fit the request: the size
  is at most the block size, and the alignment divides the page's start and
  the block size, or the pointer is moved into the block to an aligned
  address (`mi_heap_malloc_zero_aligned_at`). Choosing that page (size
  classes, page queues) and the over-allocation that makes room for the
  move are not modelled.
- An allocation's pointer must lie in the slices the page map registers
  (`alloc`'s guard). For huge pages the map registers only a prefix
  (`mi_page_map_get_idx`), so this is an obligation on the huge-alignment
  path, not a theorem.
- `requiredOrders` relaxes six bitmap ordering halves (`mapSet`, `findClear`,
  `rearm`, `unmapClear`, `pageFree`, `pageAlloc`) relative to `AcqRel`, but the
  model treats each bit independently and omits shared 64-bit `bfield` words,
  the bitmap `chunkmap` Dekker synchronisation (`src/internal/bitmap/chunkmap.rs`),
  and purge / `slices_committed` / `slices_dirty` interactions. Do not treat
  those six bitmap relaxations as proved safe for rimalloc without modelling
  the real bitmap and chunkmap protocol.
- The start of a heap delete gives the deleting thread every location of the
  heap's live pages. C needs the program's synchronisation only for the theap
  owners' plain writes, and for destroy the writes to blocks. C orders the rest
  itself: remote pushes, `unown`→`claim`, and `rearm`→unabandon. So the walk's
  own orderings are not checked.
- `pageMap_sound` is about the slice owners and covers every byte of a live
  block. The real page map (`pmap`) is what `free_resolves` uses; it covers
  the pointers the program holds. Checked arbitrary-pointer lookups
  (`_mi_safe_ptr_page_registered`, `mi_heap_of`, etc.) are outside the model
  and still require release-acquire ordering on page-map entries.

## The heap precondition

`mi_heap_delete` and `mi_heap_destroy` take over the heap's pages without
checking who holds them. They are sound only if the caller guarantees all of
the following (`Model/Heap.lean`):

1. **Quiescent before the heap's theaps are freed.** No allocation, free or
   claim in the heap is in progress, and every earlier one happens before the
   call. For destroy, so does every earlier write to the heap's blocks. Joining
   or signalling the threads that used the heap is enough. A thread that is
   exiting at the same time is ordered by the theap locks, so it needs nothing.
2. **No live page of the heap came straight from the OS.** The walk visits
   only arena pages (`_mi_heap_visit_blocks`; OS pages are listed only with the
   `visit_abandoned` option), so such a page would be left in the freed heap.
3. **Nothing allocates in the heap and nothing frees its blocks while the call
   runs.** That includes remote frees through the atomic protocol, frees into
   pages the walk has already moved to the main heap, and allocation through a
   default theap of that heap (`mi_theap_set_default`). A thread whose theap
   was freed never uses that theap again.
4. **For delete: every later free of the heap's blocks happens after the call
   returns.** The walk writes "abandoned" into the thread-id word of pages it
   takes from other threads' theaps. Until a thread has synchronised with the
   end of the delete, it may still read its own id there and take the local
   free path on a page it no longer holds.
5. **For destroy only: no use of the heap's blocks during or after the call.**

The proofs show this is enough, and the explorer shows each part is needed.
During a delete, the program may keep reading and writing the heap's blocks.

## The bounded explorer

`lake exe explore` enumerates every reachable state of small instances of the
page model: A has one page id and two blocks, B has two page ids on one slice
so the second page reuses the first one's memory, and I has one 2-byte block on
two 1-byte slices with interior pointers (checked under both `mimallocOrders`
and `requiredOrders`, with `xcap := 5` to cover a full abandon/map/reclaim +
interior-flag write cycle). Both `step` and `hstep` decide `freeLocal` solely
from the relaxed load of `xthread_id`. It drops each acquire and each release
of mimalloc's orderings in turn on instance B: a race must appear exactly when
the dropped ordering is in `requiredOrders`, and the explorer prints that race
as a short trace (note that because B has 1 block and a collapsed word history,
non-empty-tail `collectPartly` and non-empty-`tf` `unown` are covered by the
general Lean proofs rather than exercised by the B ordering sweep). Three deliberately
broken core protocols (ignoring the owned bit, unabandon not waiting, and an
incoherent word load) must be caught. It then explores the model with heaps
and drops each part of the heap precondition in turn — including freeing into a
page already moved to the main heap during a delete (`freeMovedDuringDelete`)
and missing sync with the delete's end (`noDeleteEndSync`). Each drop must be
caught, and from every state of a delete the walk must be able to finish. On A
and the heap instance each page's word history is cut off after three writes to
keep the instances finite. `lake exe explore --core-only` and `--heap-only` run
one part each, and can run in parallel.

Pages of different geometries sharing slices are covered by the proofs but
not explored: instances where pages coexist on several slices exceed four
million states. The explorer is a sanity check of the model. The proofs do
not depend on it.

## Modelling assumptions

- **Interleaving with views.** Steps are atomic and interleave sequentially
  consistently. On top of that, every plain location records which threads
  have seen its latest write, and acquire/release read-modify-writes move that
  knowledge around (`Model/Protocol.lean`). All modelled atomics are
  read-modify-writes, so release sequences are exact. CAS failure orderings
  are not modelled, because every failure only retries.
- **The thread-id word has a modification order.** Every write to
  `xthread_id` is a read-modify-write that appends to the page's history
  (`xhist`); a relaxed load may return any write the reader does not already
  know to be overwritten (`XReadable`). The in-full-queue flag only picks
  between two local paths, so it is not modelled.
- **Every plain access counts as a write.** This is conservative: it would
  report two concurrent reads as a race. None of the modelled locations has
  such reads.
- **Coarse locations.** A block's memory is one location, and a page's
  non-atomic fields are one location (`fields`). The header and page-map
  entries are one location (`hdr`). Immutable fields such as `block_size`
  count as written at page initialisation. All of a page's locations,
  including its header and fields, count as memory on its slices.
- **Some races are reported late.** `release` touches only the page's fields
  and header. A race with a stale access to the page's other memory is caught
  when the slices are next claimed (`init`), not at the release.
- **Atomic slice claims.** The page model claims and frees a page's slices in
  one step. `Proofs/Slices.lean` shows mimalloc's bit-by-bit claim with rollback
  implements exactly that. Purging only claims and frees slices, which adds
  synchronisation, so it is not modelled in the page model.
- **Page ids are never reused.** A new page on reused slices gets a new id.
  Its locations are new names, and `reachable_reuse` ties them to the earlier
  pages' locations.
- **The program is correct.** It frees only live blocks, and hands a block to
  another thread with synchronization (`Act.handoff`). Double frees and frees
  of foreign pointers are outside the contract.
- **Heaps.** Heaps are never reused, and heap 0 (the main heap) is never
  deleted. Freeing the heap's theaps, and the hand-over from the threads
  that used the heap, are one atomic step at the start of the walk.
- **Not modelled:** statistics, options, secure mode, guard pages, encoded
  free lists, heap visiting outside delete, sub-processes, the OS layer
  (OS-backed pages claim address ranges like arena pages), fork, thread-local
  storage and thread teardown. Huge allocations are a page with one block.
  Owner-local operations are modelled as "any order the holder likes". This
  over-approximates the C control flow, so a Rust version may reorder them
  freely.
