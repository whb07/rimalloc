# A Lean 4 model of mimalloc's design

This is a machine-checked model of the protocols mimalloc 3.3.2 and rimalloc
rely on. It states what must stay true when the Rust code changes, and proves
it. It models the design (ownership, free lists, abandonment, publication of
memory between threads), not the code. Layout, inlining, batching and most
control flow can change freely as long as the transitions in
[CORRESPONDENCE.md](CORRESPONDENCE.md) keep their guards and orderings.

## Checking it

```sh
cd formal
lake build            # every theorem; fails on any error
grep -rn "sorry\|admit" Rimalloc   # must print nothing
lake exe explore      # bounded exploration, about 2.5 minutes
```

The toolchain is pinned in `lean-toolchain` (Lean 4.36.0, installed by
`elan`). There are no dependencies beyond Lean's core library.

## What is proved

| Layer | Files | Main theorems |
|---|---|---|
| L0 contract | `Spec/Heap.lean` | `Step.wf`: malloc, free and realloc keep live allocations non-empty and disjoint |
| L1 one page | `Model/Page.lean`, `Proofs/PageInv.lean`, `Proofs/Refine.lean` | `inv_*`: every block is in exactly one of free, local free, thread-free or allocated, and `used` is exact; `refines`: a page implements the contract |
| L2 threads | `Model/Protocol.lean`, `Model/Invariant.lean`, `Proofs/Protocol.lean` | `reachable_inv`, `reachable_raceFree`: for any number of threads and blocks and any orderings at least `requiredOrders` (mimalloc's: `mimallocOrders_sufficient`), the invariant holds and no step accesses memory whose latest write it has not seen |
| L2 → L0 | `Proofs/Linearize.lean` | `linearizes`: every step is one contract step or invisible to the contract; `absL_wf`: live allocations never overlap; `pageMap_sound`: a pointer into a live allocation lies in its own page's area only |
| Heaps | `Model/Heap.lean`, `Proofs/Heap.lean` | `hreachable_inv`, `hreachable_raceFree`: with first-class heaps, `mi_heap_delete` and `mi_heap_destroy` keep every invariant and never race, under the precondition stated as guards; `delete_claim_unowned`: the walk's claim of an abandoned page never fails; `hlinearizes`: a delete is invisible to the contract and a destroy frees each page's live blocks in one step |
| L3 arena | `Model/Arena.lean`, `Proofs/Arena.lean` | `owns_disjoint`, `owner_stable`, `committed_stable`: slice claims are exclusive even though they clear and roll back one bit at a time, and only a slice's owner commits or decommits it |

The L2 invariant (`PageInv`) also gives:

- **One holder.** Only the thread holding a page touches its non-atomic
  fields. This follows from race freedom on `Loc.fields`.
- **No lost or duplicated block.** This follows from the L1 partition (`live`).
- **Safe release.** A page is released only when nothing is allocated and
  nothing is on its thread-free list. At that point no claimer is looking at
  it, and every earlier access to its memory happens before its reuse
  (`deadArena`).
- **Unabandon ends.** While a mapped page's bit is clear, a claimer exists
  that will set it again (`waitEnds`).
- **Never stranded.** A live page with no holder still has an allocated block,
  and freeing that block will take the page (`notStranded`).

## The heap precondition

`mi_heap_delete` and `mi_heap_destroy` take over the heap's pages without
checking who holds them. They are sound only if the caller guarantees all of
the following (`Model/Heap.lean`):

1. **Quiescent at the start.** No allocation, free or claim in the heap is in
   progress, and every earlier one happens before the call (for example, the
   threads that used the heap were joined or signalled).
2. **No allocation in the heap and no free of its blocks while the call
   runs.** This includes remote frees through the atomic protocol. A thread
   whose theap was freed never uses that theap again.
3. **For destroy only: no use of the heap's blocks during or after the call.**

The proofs show this precondition is enough, and the explorer shows each
part of it is needed. During a delete, the program may keep reading and
writing the heap's blocks.

## The bounded explorer

`lake exe explore` enumerates every reachable state of a 2-thread, 1-page,
2-block instance of the L2 model. It then drops each acquire and each release
of mimalloc's orderings in turn. A race must appear exactly when the dropped
ordering is in `requiredOrders`, and the explorer prints that race as a short
trace: that trace is *why* the ordering is needed. Last, two deliberately
broken protocols must be caught. It then explores the model with heaps (about
1.5 million states) and drops each part of the heap precondition in turn.
Each drop must be caught. `lake exe explore --heap-only` runs only this
part. The explorer is a sanity check of the model. The proofs do not depend
on it.

## Modelling assumptions

- **Interleaving with views.** Steps are atomic and interleave sequentially
  consistently. On top of that, every plain location records which threads
  have seen its latest write, and acquire/release read-modify-writes move that
  knowledge around (`Model/Protocol.lean`). All modelled atomics are
  read-modify-writes, so release sequences are exact. The model does not cover
  relaxed *loads* whose value matters beyond a retry hint. CAS failure
  orderings are not modelled, because every failure only retries.
- **Every plain access counts as a write.** This is conservative: it would
  report two concurrent reads as a race. None of the modelled locations has
  such reads.
- **Coarse locations.** A block's memory is one location, and a page's
  non-atomic fields are one location (`fields`). The header and page-map
  entries are one location (`hdr`). Immutable fields such as `block_size`
  count as written at page initialisation.
- **The program is correct.** It frees only live blocks, and hands a block to
  another thread with synchronization (`Act.handoff`). Double frees and frees
  of foreign pointers are outside the contract.
- **Heaps.** Heaps are never reused, and heap 0 (the main heap) is never
  deleted. Freeing the heap's theaps, and the hand-over from the threads
  that used the heap, are one atomic step at the start of the walk.
  In C, a thread exiting at the same time is ordered by the theap locks.
- **Not modelled:** statistics, options, secure mode, guard pages, encoded
  free lists, heap visiting outside delete, sub-processes, the OS layer,
  fork, thread-local storage and thread teardown. Huge allocations are a page
  with one block. Owner-local operations are modelled as "any order the
  holder likes". This over-approximates the C control flow, so a Rust version
  may reorder them freely.
