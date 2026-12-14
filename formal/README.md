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
lake exe explore      # bounded exploration, about 1.5 minutes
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

## The bounded explorer

`lake exe explore` enumerates every reachable state of a 2-thread, 1-page,
2-block instance of the L2 model. It then drops each acquire and each release
of mimalloc's orderings in turn. A race must appear exactly when the dropped
ordering is in `requiredOrders`, and the explorer prints that race as a short
trace: that trace is *why* the ordering is needed. Last, two deliberately
broken protocols must be caught. The explorer is a sanity check of the model.
The proofs do not depend on it.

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
- **Not modelled:** statistics, options, secure mode, guard pages, encoded
  free lists, `mi_heap_destroy`, heap visiting, sub-processes, the OS layer,
  fork, thread-local storage and thread teardown. Huge allocations are a page
  with one block. Owner-local operations are modelled as "any order the
  holder likes". This over-approximates the C control flow, so a Rust version
  may reorder them freely.
