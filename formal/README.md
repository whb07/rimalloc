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
scripts/check-formal.sh            # lake build; fails on any error, on sorry/admit/axiom, or on stale spec tables
scripts/check-formal.sh --explore  # also the bounded explorer, its five parts in parallel (~11 min)
scripts/check-model-trace.sh       # replay recorded runs of rimalloc through the model (~2 min)
```

`scripts/check-local.sh` runs the first and last when `lake` is installed and
says it skipped them otherwise. By hand, from `formal/`: `lake build`, then
`lake exe explore` (~13 min), or `--core-only` / `--heap-only` for one part.

The toolchain is pinned in `lean-toolchain` (Lean 4.36.0, installed by
`elan`). There are no dependencies beyond Lean's core library.

## Checking the Rust against the model

The proofs are about the model. Trace replay checks that rimalloc's runs are
runs of the model, so that the proofs say something about them.

A build with `--cfg rimalloc_model_trace` records each step of the L2 model
that the code takes, at the sites `CORRESPONDENCE.md` lists
(`core/src/allocator/model_trace.rs`; in every other build the recording compiles
to nothing). `tests/model_trace.rs` runs allocation, local and remote frees,
reallocation, collection, over-aligned allocation, and threads that exit with
live blocks (abandoning pages that others free into and reclaim).
`lake exe replay` (`Rimalloc/Trace.lean`) replays each recorded step through
`step`, and rejects the run if the model's guard refuses a step, if Rust
hands out a block that is still allocated or frees one that is not, or if a
count Rust reports (`used`, `capacity`, blocks collected, whether a push or a
claim took the page) differs from the model's. A run that passes is a run of
the model, so `reachable_inv` and `reachable_raceFree` hold for it.

The same runs record what the arena code does to commit state (claims,
commit and decommit runs, setup results, on-demand commits, release,
reconcile, purge scheduling, purges), and `Rimalloc/CommitTrace.lean` replays
those through the commit model (`Model/Commit.lean`), one instance per arena.
It rejects a step the model refuses, a commit, decommit or purge Rust makes
where the model does not (or skips one the model makes), an
`initially_committed` that differs from the model's, an `initially_zero` the
model cannot prove, and a reconcile count that differs from the page's
on-demand commits. A run that passes is a run of the commit model, so its
theorems (`stat_balanced` aside, whose counter Rust does not report) hold.

They also record each thread heap's queue operations (a page joining,
selected to the front, moved to or from the full queue, removed, its retire
countdown set), and `Rimalloc/LifecycleTrace.lean` replays those through the
page-queue model (`Model/Lifecycle.lean`), one instance per heap. It rejects
a step the model refuses, and a page's in-full flag or countdown, or a touched
queue's count, first page or direct-cache entry, or the heap's page count,
that differs from the model's. A run that passes is a run of the queue
model, so `in_one_queue`, `in_full_iff` and `direct_first` hold for it.

`scripts/check-model-trace.sh` replays debug runs under five configurations
(arenas committed up front, reserved uncommitted, pages that commit on
demand, immediate purges, full pages kept in the full queue) and a release
run, about 12,000 to 20,000 events each, and builds four deliberately broken
allocators (`rimalloc_model_trace_mutant`), whose traces must be rejected:
`abandoned-local-free` frees into an abandoned page without taking it,
`lost-free-count` loses one free's count, `skip-reconcile` gives back a page
without reconciling its on-demand commits, and `skip-direct-sync` leaves a
page that joined an empty queue out of the direct cache.

This is evidence, not proof: it covers the runs the test makes. It does not
cover heap destroy, guard pages, a claim dropped after a failed commit,
`stats.committed` itself, or page geometry and pointer arithmetic, and
`Rimalloc/Trace.lean` lists what the replayer adds to make Rust's steps line
up with the model's (pairing blocks at allocation, owner-local steps the model
allows at any time, the program's hand-off of a block between threads).

## What is proved

| Layer | Files | Main theorems |
|---|---|---|
| L0 contract | `Spec/Heap.lean` | `Step.wf`: malloc, free, realloc and bulk free keep live allocations non-empty and disjoint |
| L1 one page | `Model/Page.lean`, `Proofs/PageInv.lean`, `Proofs/Refine.lean` | `inv_*`: every block is in exactly one of free, local free, thread-free or allocated, and `used` is exact; `refines`: a page implements the contract for requests that fit it |
| L2 threads and slices | `Model/Protocol.lean`, `Model/Invariant.lean`, `Proofs/Step.lean`, `Proofs/Protocol.lean`, `Proofs/ThreadId.lean` | `reachable_inv`, `reachable_raceFree`: for any number of threads, blocks and slices and any orderings at least `requiredOrders` (mimalloc's: `mimallocOrders_sufficient`), the invariant holds and no step accesses memory whose latest write it has not seen — including `freeLocal` decided solely by a relaxed load of `xthread_id` |
| Reuse | `Proofs/Reuse.lean` | `reachable_reuse`: pages are placed on any free slices, a released page's slices are reused by pages of any geometry, and whoever has seen a location of a page's memory has seen every location of the pages that held its slices before |
| L2 → L0 | `Proofs/Linearize.lean` | `linearizes`: every step is one contract step or invisible to the contract (the contract sees, for each allocated block, the memory from the pointer handed out, possibly into the block, to the block's end); `absL_wf`: live allocations never overlap, which follows from slice ownership; `pageMap_sound`: the slice owners name the right page for every byte of a live block; `free_resolves`: for every pointer the program holds, including over-aligned interior ones, the page map names its page and `PagePtr::block_start_for` (taken when the load shows the interior flag) finds the start of its block |
| Thread-id word | `Proofs/ThreadId.lean`, `Proofs/HeapThreadId.lean` | `free_local_owner`: a thread whose relaxed load of `xthread_id` returns its own id holds the page, in its theap, so `free`'s local path is safe; `holder_reads_exact` / `holder_mapped_iff`: the holder's relaxed load gives the page's current owner and (for non-claimed pages) abandoned-mapped state; with heaps, `hfree_local_owner` holds for every live page outside a currently-destroying heap (no post-destroy barrier needed) |
| L3 arena | `Model/Arena.lean`, `Proofs/Arena.lean`, `Proofs/Slices.lean` | `owns_disjoint`, `owner_stable`: slice claims are exclusive even though they clear and roll back one bit at a time; `committed_only_owner`: committing within a claimed range only ever touches slices owned by that agent (derived from `Inv`, not a ghost guard); `arena_refines`, `init_claims`, `release_frees`: the bit-by-bit claim implements the atomic slice claims the page model uses |
| L3b commit and purge | `Model/Commit.lean`, `Proofs/Commit.lean` | For every arena configuration (overcommit, pinned, zeroed, committed at reserve, purges that decommit or reset) and any number of slices and agents: `committed_sound`: a slice marked committed is committed by the OS; `free_marked`: a free slice is committed by the OS exactly when marked, so no commit leaks and no decommit is lost; `use_accessible`: a page only writes memory the OS has committed, including pages that commit on demand; `toPage_zero`: a range setup reports zero (`initially_zero`) is all zero bytes, if the OS reports zeroed commits truthfully; `changes_only_own`: only a slice's holder changes whether it is committed, so a purge decommits only slices it claimed; `stat_balanced`: `stats.committed` equals the committed slices (with overcommit, those in use); `commit_refines_slices`: its slice ownership changes by the atomic claims `Proofs/Slices.lean` shows the arena implements |
| L3c bitmap words and chunkmap | `Model/Bitmap.lean`, `Proofs/Bitmap.lean` | For any chunk size and number of agents, with chunk words' full modification orders, relaxed re-reads, and views: `claim_takes_free`: a claim (including a two-word claim that rolls back) takes only set bits, never one someone holds; `published`: every set bit is published by the chunkmap word or owed a chunkmap write by an agent mid-operation; `quiescent_marked`: at rest, a chunk with a set bit has its chunkmap bit set, so the empty check (`try_mark_chunk_empty`) never hides a set bit from the searches. Chunk word operations synchronize nothing in the model; the chunkmap word's must be `AcqRel`. |
| L1.5 page queues | `Model/Lifecycle.lean`, `Proofs/Lifecycle.lean` | For any number of pages and size classes, built from the Rust's own queue primitives: `in_one_queue`: an owned page is in exactly one queue, its own or the full queue, and no queue lists a page twice; `in_full_iff`: the in-full flag is set exactly for pages in the full queue; `direct_first`: the direct cache names each small size class's first page, so syncing only when `unlink_node` / `push_back_node` report a changed first page is enough. `others_kept`, `proofs_survive`: an operation on one page leaves every other page's mode, queue, flag and countdown, so every page proof (`Proof.holds`: active, full, queued, retired, owned-abandoned) of another page still holds; only operations that may act on any page can break one. |
| Page field access | `Model/Access.lean`, `Proofs/Access.lean` | The rules the Rust page kernel's cell types encode, over the L2 model: `held_by_holder`: a step touching a page's held fields (`free`, `used`, `capacity`, queue links, ...: `.fields p`) is taken by its holder (or is `init`, which makes its taker the holder); `hdr_kept`: no step but `init` and `release` writes a page header (`block_size`, `keys`, `memid`, ...: `.hdr p`); `release_no_live_blocks`: a released page has no block in use; `push_ends_use`: a remote free gives up the block it frees; `page_changes_by_ops`: a page's lists and counters change only by a one-page operation (`PageOp`: alloc, free, push, collect, move-local, extend) applied to that page's own state, each keeping `Page.Inv` (`PageOp.inv`), or when `init` sets a new page up; `freed_block_of_page`: a freed block is an allocated block of the page it is freed into. With `reachable_raceFree`, successive holders are ordered and a reference that is not the holder's ends with the free that made it. `lake exe explore --access-only` checks a remote free reading a held field, a header write on a published page, and a release with a block in use are each caught. |
| Thread heap access | `Proofs/HeapAccess.lean` | The split the Rust heap token encodes: `theap_moves_by_owner`: a step that puts a page into thread `t`'s theap or takes one out is thread `t`'s own (a theap's queues, direct cache and counters change only then, or when its owner allocates and frees), so only the owner's token reaches them; `destroy_exclusive`: while heap `h` is destroyed by `d`, every step on a page of `h` is `d`'s and nothing allocates in `h`, so destroy may empty other threads' theaps of `h` without racing their owners. |
| Arithmetic (64-bit) | `Spec/Arith.lean` | Size classes: `bin_fits` / `bytes_fit` (a request fits its bin's block size), `bin_tight` (above eight words, the bin before does not), `bin_in_table` (a normal request never reaches the huge or full bin). Over-alignment: `adjust_lt`, `adjust_aligned`, `adjust_fits` (the moved pointer is aligned and still in the over-allocated block). `blockOffset_eq`, `blockStart_of_interior`: `block_start_for` finds the start of the block holding any byte, mask or `%` (`isPow2_iff`: Rust's `is_power_of_two` test means a power of two). `decode_encode`: decoding inverts free-list encoding for every key. `huge_prefix_covers` with `blockStart_le`: every pointer an allocation returns lies in the page map's registered prefix of a huge page. `lake exe tables` writes the functions' values to `core/src/allocator/spec_tables.txt`, and `core/src/allocator/spec_tables_tests.rs` checks rimalloc's functions match them (bins for every word count). |
| Heaps (`rimalloc` v2) | `Model/Heap.lean`, `Proofs/Heap.lean`, `Proofs/HeapThreadId.lean` | `hreachable_inv`, `hreachable_raceFree`: `heap::destroy` keeps every invariant and never races for both arena and OS-backed pages (including `freeLocal` decided by `xthread_id` alone), under the destroy precondition stated as guards; `destroy_progress`: the walk can always take a step or finish (with zero live arena or OS pages left); `destroy_claim_unowned`: its claim of an abandoned page never fails; `hlinearizes`: `delDestroy` frees each page's live blocks in one step |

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
  address (`mi_heap_malloc_zero_aligned_at`). The protocol model takes that
  as given; `Spec/Arith.lean` proves the size classes and the over-allocation
  provide it, but the page queues that pick the page are not modelled.
- An allocation's pointer must lie in the slices the page map registers
  (`alloc`'s guard). For huge pages the map registers only a prefix
  (`page_map::registered_slices`); `Spec/Arith.lean`'s `huge_prefix_covers`
  proves the pointer lies in it, given the two bounds it rests on: the first
  block starts at most 64 KiB in (`blockStart_le`, for OS page sizes dividing
  64 KiB and a page header under 64 KiB) and alignments above 64 KiB take an
  OS-aligned page whose block needs no move.
- A page's retire countdown is not cleared when it leaves its size class's
  queue (to the full queue or by abandonment), as in mimalloc 3.3.2
  (`free.c`'s and `page.c`'s `retire_expire` checks). The explorer reaches it
  in three steps: a sole page is retired, fills through the direct-cache fast
  path (which does not reset the countdown), and moves to the full queue.
  When it later empties outside the front of its queue, the free path does
  not retire it again and `collect_retired_pages` (which looks only at each
  queue's first page) does not see it, so it stays until selected or
  collected. This is retention, not a safety issue: the queue invariants
  hold regardless.
- `requiredOrders` relaxes six bitmap ordering halves (`mapSet`, `findClear`,
  `rearm`, `unmapClear`, `pageFree`, `pageAlloc`) relative to `AcqRel`. The
  page model treats each bit on its own; `Model/Bitmap.lean` adds the shared
  64-bit words and the chunkmap, and its proofs need no synchronization from
  chunk word operations, only `AcqRel` on the chunkmap word's (the explorer
  shows a relaxed chunkmap clear hides a bit). The six relaxations are about
  chunk word operations, so they are consistent with both models; rimalloc
  keeps `AcqRel` everywhere regardless, and relaxing any site would still
  need the page model's ordering argument redone at word granularity for the
  page protocol's other locations. (Purge, `slices_committed` and
  `slices_dirty` are modelled in `Model/Commit.lean`.)
- `stat_balanced` covers the configurations where the code means
  `stats.committed` to balance. In an overcommitting arena whose memory was
  not zeroed (memory the embedder provides, for example), `try_alloc_at`
  charges every committed slice of a range again each time the range is
  claimed, as mimalloc does, so the count drifts upward. The explorer checks
  every other invariant in those configurations.
- The start of a heap destroy gives the destroying thread every location of the
  heap's live pages. Real code needs the program's synchronisation for the
  theap owners' plain writes and prior block writes; it orders the rest itself
  (remote pushes, `unown`→`claim`, and `rearm`→unabandon). So the walk's own
  orderings are not checked.
- `pageMap_sound` is about the slice owners and covers every byte of a live
  block. The real page map (`pmap`) is what `free_resolves` uses; it covers
  the pointers the program holds. Checked arbitrary-pointer lookups
  (`page_map::lookup_registered`, `macos_classify_allocation`, etc.) are
  outside the model and still require release-acquire ordering on page-map
  entries.

## The heap destroy precondition (`rimalloc` v2)

`rimalloc` v2 removed `mi_heap_delete` / page migration and unconditionally
tracks and destroys OS-backed pages alongside arena pages in `heap::destroy`
(called by `Heap::drop` and `rimalloc_heap_destroy`). Because destroy takes
over the heap's pages without checking whether another thread is still using
them, it is sound only if the caller guarantees all of the following
(`Model/Heap.lean`):

1. **Quiescent before teardown begins.** No allocation, free, or claim in the
   heap is in progress, and every earlier operation and read/write to the
   heap's blocks happens before the call. Joining or signalling the threads
   that used the heap is enough. A thread that is exiting at the same time is
   ordered by the theap locks.
2. **Nothing allocates in the heap and nothing frees its blocks while the call
   runs.** That includes remote frees through the atomic protocol. A thread
   whose theap was detached/freed never uses that theap again.
3. **No use of the heap's blocks during or after the call.**

Unlike upstream mimalloc 3.3.2, `rimalloc` v2 does **not** require a "no live
OS page" precondition (OS pages are tracked in `os_abandoned_pages` and
destroyed unconditionally) and does **not** need a post-teardown
synchronisation barrier for later local frees (every page of the destroyed heap
is dead at `delFinish`). The proofs show these three conditions are enough, and
the explorer shows each part — plus handling OS and own-theap pages — is needed.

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
incoherent word load) must be caught. It then explores the rimalloc v2 heap
destroy model (with both arena and OS-backed pages) and drops each part of the
destroy precondition in turn, plus skipping OS pages (`skipOsPages`) and
skipping the destroying thread's own pages (`skipOwnPages`). Each drop must be
caught, and from every state of a destroy the walk must be able to finish. On A
and the heap instance each page's word history is cut off after three writes to
keep the instances finite. `lake exe explore --core-only` and `--heap-only` run
one part each, and can run in parallel. `--access-only` runs three versions of
the core step function that each break one page field rule
(`AccessExplore.lean`) and requires each to be caught.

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
  synchronisation, so it is not modelled in the page model; `Model/Commit.lean`
  models it with what it does to commit state.
- **Page ids are never reused.** A new page on reused slices gets a new id.
  Its locations are new names, and `reachable_reuse` ties them to the earlier
  pages' locations.
- **The program is correct.** It frees only live blocks, and hands a block to
  another thread with synchronization (`Act.handoff`). Double frees and frees
  of foreign pointers are outside the contract.
- **Heaps.** Heaps are never reused, and heap 0 (the main heap) is never
  deleted. Freeing the heap's theaps, and the hand-over from the threads
  that used the heap, are one atomic step at the start of the walk.
- **Commit model.** `Model/Commit.lean` claims ranges atomically
  (`commit_refines_slices` ties that to `Proofs/Slices.lean`) and does the
  code's per-slice work as one step per slice, in the code's order. A slice is
  the unit: `PAGE_MIN_COMMIT_SIZE` is one slice, so pages commit whole slices.
  The OS is ghost state (committed or not, zero or not); a decommit may report
  the memory still committed, as POSIX release builds do. Purge deadlines
  (when, not what) are not modelled, and losing a purge request or a deadline
  is liveness, not safety.
- **Not modelled:** statistics other than `stats.committed`, options, secure mode, guard pages, encoded
  free lists, heap visiting outside delete, sub-processes, the OS layer
  (OS-backed pages claim address ranges like arena pages), fork, thread-local
  storage and thread teardown. Huge allocations are a page with one block.
  Owner-local operations are modelled as "any order the holder likes". This
  over-approximates the C control flow, so a Rust version may reorder them
  freely.
