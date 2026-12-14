# Model ↔ mimalloc ↔ rimalloc

How the Lean model maps onto the C reference (`mimalloc-3.3.2/src`) and the
Rust translation (`src/`). When you change a Rust site below, check that it
still implements its model transition, with the same guard and at least the
required ordering. If the protocol itself changes, change the model and
re-run `lake build` and `lake exe explore`.

## Transitions (L2, `Model/Protocol.lean`)

Each `Act` is one atomic step. The "guard" column is what the code must know
before taking the step; the proofs rely on it.

| Act | Guard | mimalloc 3.3.2 | rimalloc |
|---|---|---|---|
| `init` | a run of free slices; a page id never used | `_mi_arenas_page_alloc` → `mi_bbitmap_try_find_and_clearN` (acquire), `mi_page_init`, `_mi_page_map_register` | `src/allocator/arena.rs` (`_mi_arenas_page_alloc`, `mi_arena_try_alloc_at`), `src/allocator/page_map.rs` |
| `release` | holder; in theap or abandoned (not mapped or claimed); `used == 0` | `_mi_arenas_page_free`, `_mi_page_map_unregister`, then `mi_bbitmap_setN` on its slices (release) | `src/allocator/arena.rs` (`_mi_arenas_page_free`), `src/allocator/page_map.rs` |
| `alloc` | holder; the pointer, `adj` bytes into the block, is aligned and inside the registered slices | `_mi_page_malloc` (`alloc.c`); `mi_heap_malloc_zero_aligned_at` moves the pointer | `src/allocator/alloc.rs` (`_mi_page_malloc_zero_typed`), `src/allocator/aligned.rs` |
| `markInterior` | the program's thread, before the over-aligned pointer is returned; may no longer hold the page | `mi_page_set_has_interior_pointers(page, true)` (`alloc-aligned.c:112`), an atomic or | `mi_page_set_has_interior_pointers` (`src/internal/mod.rs`) |
| `clearInterior` | holder; `used == 0` | `_mi_page_retire`, `_mi_page_free` (`page.c:409,438`) | `src/allocator/page.rs` |
| `freeLocal` | a relaxed load of `xthread_id` names the thread | `mi_free_ex` (`free.c:185`), `mi_free_block_local` | `src/allocator/free.rs` |
| `push` | the program holds the block | `mi_free_block_mt` CAS: always sets the owned bit; takes the page if the bit was clear | `src/allocator/free.rs` (`mi_free_block_mt`), `AtomicThreadFree::try_push` |
| `collect` | holder; list non-empty | `mi_page_thread_free_collect` CAS to empty | `AtomicThreadFree::detach_head`, `src/allocator/page/lifecycle.rs` |
| `collectPartly` | holder that took the page by pushing `b`; collects only below `b` | `_mi_page_free_collect_partly` | `src/allocator/page/lifecycle.rs` (`_mi_page_free_collect_partly_typed`) |
| `moveLocal` | holder | `_mi_page_free_collect` | `src/allocator/page/lifecycle.rs` |
| `extend` | holder; `capacity + n ≤ reserved` | `mi_page_extend_free` | `src/allocator/page.rs` |
| `abandon` | holder; page in its theap | `_mi_page_abandon`, `mi_page_set_theap(page, NULL)` | `src/allocator/page.rs` |
| `map` | holder; abandoned, not mapped | `_mi_arenas_page_abandon`: set abandoned-mapped, set bitmap bit | `src/allocator/arena/abandoned.rs` (`_mi_arenas_page_abandon_internal`) |
| `unmap` | holder; mapped; **waits until the bit is set** | `_mi_arenas_page_unabandon`: `mi_bitmap_clear_once_set` | `src/allocator/arena/abandoned.rs` (`_mi_arenas_page_unabandon_internal`), `src/internal/bitmap/bfield.rs` |
| `reclaim` | holder; abandoned (not mapped) or claimed | `_mi_theap_page_reclaim` | `src/allocator/page.rs` |
| `unown` | holder; abandoned or mapped; **`tf.length < used`** | `mi_abandoned_page_unown`, `mi_abandoned_page_unown_from_free` | `src/allocator/arena/abandoned.rs`, `src/allocator/free/abandoned.rs`, `AtomicThreadFree::release_acq_rel` |
| `find` | bit set | `mi_bitmap_try_find_and_claim` clears the bit | `src/internal/bitmap.rs` |
| `claim` | just cleared the bit | `mi_arena_try_claim_abandoned`: `mi_page_claim_ownership` | `src/allocator/arena/abandoned.rs`, `AtomicThreadFree::claim_acq_rel` |
| `rearm` | claim failed | `keep_abandoned`: `mi_bchunk_set` | `src/internal/bitmap.rs` (`mi_bitmap_try_find_and_claim_visit`) |
| `use`, `handoff` | — | the program | — |

### Guards that are easy to break

- **`unown` needs `tf.length < used`.** In other words, at least one block must
  still be allocated outside the thread-free list. Otherwise no future free
  takes the page and it is stranded (`notStranded`). The C code ensures this
  with the unown CAS itself. `mi_abandoned_page_unown` only releases with an
  empty list after collecting, and `mi_abandoned_page_unown_from_free` expects
  exactly `(mt_free, owned)` (`free.c:278`): if any block was pushed on top, the
  CAS fails and the loop collects fully first. (Collecting fully when
  `used == 1` in `_mi_page_free_collect_partly` is a separate shortcut.) The
  Rust code passes the same expected word (`collect_after_remote_free` →
  `release_abandoned_ownership`). A change that reloads the head before that
  CAS would strand pages.
- **Relaxed loads of `xthread_id` decide safety** (`Proofs/ThreadId.lean`).
  `mi_free_ex` takes the local, non-atomic path when the load names the
  calling thread (`free.c:185`); `_mi_arenas_page_unabandon` clears the bitmap
  bit when it shows abandoned-mapped (`arena.c:1199`); the free path rounds an
  interior pointer down when it shows has-interior-pointers. All three are
  proved sound with relaxed accesses (`free_local_owner`,
  `holder_reads_exact`, `holder_mapped_iff` for `mode ≠ .claimed`,
  `free_resolves`). The proofs rely on:
  - every write to the word being an atomic read-modify-write of the latest
    value (`mi_page_set_theap` is a CAS; the flags use `fetch_or`/`fetch_and`;
    rimalloc's `AtomicPageThreadId::store_owner` in
    `src/types/atomic/page_thread.rs` was fixed from load+store to a relaxed
    CAS loop with Loom test `store_owner_racing_with_interior_flag_preserves_both`),
    because the interior flag is set by a thread that may not hold the page;
  - the owner writing "not mine" itself when it abandons a page, so it can
    never read its own id back. Only the heap walk writes on another thread's
    behalf, which is why a delete needs the program to sync with its end
    (heap precondition 4);
  - the abandoned-mapped flag being set before the bitmap bit's release
    (`map`), and the holder's view of the owner's last write travelling with
    the page's ownership (`unown` release, `claim`/`push` acquire);
  - the interior flag being set before the over-aligned pointer is returned,
    and cleared only when no block of the page is in use.

  Never cache the thread id or the flags in a plain field, and never write the
  word with a plain store or non-atomic read-modify-write.
- **A claimed page is never unowned or released directly.** It must be
  reclaimed into a theap first (`unown` and `release` both exclude `claimed`,
  matching mimalloc/rimalloc where a freshly claimed page still has the
  abandoned-mapped flag set while its bitmap bit is clear; calling unabandon or
  unowning it directly would leave `waitEnds` broken and spin forever in
  `mi_bitmap_clear_once_set`).
- **`release` needs the page out of the bitmap.** That is, `unmap` must come
  first, and it must wait for the bit. Without the wait, a claimer that has
  cleared the bit can still touch the page's `xthread_free` after the page is
  freed. The explorer's `brokenUnmap` shows this.
- **`collectPartly` only collects below the block this thread pushed.**
  Blocks above it may be pushed concurrently, and only the atomic swap
  (`collect`) may take those.

## Required orderings

`requiredOrders` in `Model/Invariant.lean`. The proof shows these suffice.
The explorer shows each one is needed by finding a race without it.

| Site | Needs | Why (explorer trace) | mimalloc | rimalloc |
|---|---|---|---|---|
| `push` | acquire + release | release publishes the block's link; acquire is needed when the push takes the page | acq_rel | `AcqRel` |
| `collect` | **acquire** | reads links published by pushes | acq_rel | `AcqRel` |
| `claim` | **acquire** | takes the page and its fields from the last `unown` | acq_rel | `AcqRel` |
| `unown` | **release** | gives the page's fields to the next holder | acq_rel | `AcqRel` |
| `mapSet` | **release** | a claimer must see the initialised header | acq_rel | `AcqRel` |
| `findClear` | **acquire** | pairs with `mapSet` | acq_rel | `AcqRel` |
| `rearm` | **release** | a failed claimer's access to `xthread_free` must happen before the page is reused | acq_rel | `AcqRel` |
| `unmapClear` | **acquire** | pairs with `rearm` | acq_rel | `AcqRel` |
| `pageFree` | **release** | every access to the page happens before the next page in its slices | acq_rel | `AcqRel` |
| `pageAlloc` | **acquire** | pairs with `pageFree` | acq_rel | `AcqRel` |

Sites in **bold** suffice in the Lean model as single-sided orderings rather
than `acq_rel`. However, **do not treat the six bitmap sites (`mapSet`,
`findClear`, `rearm`, `unmapClear`, `pageFree`, `pageAlloc`) as proved safe to
relax in rimalloc**: the Lean model treats each bit in isolation and omits
shared 64-bit `bfield` words, the bitmap `chunkmap` summary Dekker
synchronisation (`src/internal/bitmap/chunkmap.rs`), and interactions with
purging, `slices_committed`, and `slices_dirty`. Even for the three
`xthread_free` sites (`collect`, `claim`, `unown`), on x86-64 this changes
nothing (every locked RMW is a full barrier), and on AArch64 any change should
be checked against unmodelled fields (`page->theap`, stats), covered by Loom
tests, and measured with `benches/`.

The comments in `free.c` ask whether release is enough at the push
(`mi_free_block_mt`) and at the collect (`mi_page_thread_free_collect`).
The answer is no for both. The push needs acquire too, because it may take
the page. The collect needs acquire, not release.

## Review findings

Each transition was compared against the C and the Rust code.

- **Orderings:** every rimalloc site above uses `AcqRel`, which is at least
  `requiredOrders`. `mimallocOrders_sufficient` covers it.
- **Partial collect, unown, release:** the Rust code keeps the C shape.
  `_mi_page_free_collect_partly_typed` leaves the head published and collects
  fully at `used == 1`. `mi_abandoned_page_unown` collects until the list is
  empty or the page is all free, and calls `_mi_arenas_page_unabandon_internal`
  before `_mi_arenas_page_free_typed`.
- **Page-map entries:** the C code writes and reads them as plain memory
  (`sub[sub_idx] = page`). `mi_is_in_heap_region` and the checked lookup read
  them for arbitrary pointers, so those reads can race with a concurrent
  (un)registration. rimalloc makes the entries atomic (`store_release` in
  `src/allocator/page_map.rs`, paired with acquire loads in
  `src/allocator/page_map/lookup.rs`), which removes that race. Although the
  model's `free` path alone gets `hdr` visibility through block hand-off
  (`userView`), rimalloc's arbitrary-pointer lookups
  (`_mi_safe_ptr_page_registered`, `mi_heap_of`, `mi_macos_classify_allocation`)
  run without block hand-off and immediately dereference `page->area()`,
  `page->heap`, and `page->block_size`; therefore `store_release` / acquire is
  **required** and must not be weakened to relaxed.
- **One divergence, and rimalloc is better.** On a failed claim, C sets
  only the chunk bit again (`bitmap.c:1327-1328`), not the summary bit in the
  bitmap's chunkmap. A concurrent `mi_bitmap_chunkmap_try_clear` can then hide
  a mapped page from allocation searches. That affects memory reuse, not
  safety. rimalloc restores both (`src/internal/bitmap.rs:791-794`). The
  model's `find` ignores the chunkmap.
- Otherwise no divergence from the modelled protocol was found.

## Heaps (`Model/Heap.lean`)

| HAct | Guard | mimalloc 3.3.2 | rimalloc |
|---|---|---|---|
| `init` | the heap is live; `os` marks a page straight from the OS | `_mi_arenas_page_alloc` for a theap of that heap | `src/allocator/arena.rs` |
| `delStart` | heap quiescent; earlier work handed over | `mi_heap_delete` / `mi_heap_destroy` → `mi_heap_free_theaps` (`heap.c`) | `src/allocator/heap.rs` |
| `delClaim` | arena page of the heap, not yet claimed by the walk (a page in the deleting thread's own theap included) | `mi_heap_delete_page`: `mi_page_claim_ownership` (result ignored), then `mi_page_set_theap(page, NULL)` for theap pages | `src/allocator/arena/heap_pages.rs` (`mi_heap_delete_page`) |
| core `unmap`, `release` | the walk holds the page | `_mi_arenas_page_unabandon`; `_mi_arenas_page_free` when `used == 0` | same |
| `delMove` | delete; held, abandoned, unmapped | `page->heap = heap_target` and the `pages` bitmaps; then `_mi_arenas_page_abandon` in the target (core `map`, `unown`) | same |
| `delDestroy` | destroy; held, abandoned, unmapped | `page->used = 0; _mi_arenas_page_free` | same |
| `delFinish` | no live arena page left in the heap | `mi_heap_free` | `src/allocator/heap.rs` |

While a heap is being deleted, `allowed` lets only the deleting thread act on
its pages, and only with `unmap` and `release`. The program may use the
heap's blocks during a delete, but not during a destroy. Pages already moved to
the main heap by `delMove` are tracked via `movedFrom` / `movedDeleting`, so
frees into those moved pages remain forbidden until `delFinish` while unrelated
main-heap pages remain completely unaffected (`hfree_local_owner`).

### The precondition, and why each part is needed

`lake exe explore` drops each part and prints how it fails:

| Dropped | What goes wrong |
|---|---|
| no free of the heap's blocks during the walk | a local free by the thread whose theap was freed races with the walk |
| … including remote frees | a remote free takes the owned bit of an unowned abandoned page; the walk's claim then fails |
| no allocation in the heap during the walk | extending or allocating in a page races with the walk |
| quiescent at the start | a page held mid-abandon makes the walk's claim fail |
| no live OS page | the walk never visits it, and it is left live in the freed heap |
| earlier work handed over | the walk races with the theap owner's earlier writes to page fields |
| no use of blocks while destroying | the freed slices no longer carry every access to the page, so the next page there would race |
| no free into an already-moved page during the walk | a thread whose theap page the walk moved reads its own, stale id and frees locally into a page the walk holds |
| later frees sync with the delete's end | after the delete, such a thread still reads its stale id |

The explorer also checks that the walk can always finish. Before this was
fixed, the walk refused pages the deleting thread already held, so a thread
could not delete a heap it had allocated in. `delete_progress` now proves
that the walk can always take a step.

### Review findings

- **A failed claim: C and rimalloc differ, but only outside the
  precondition.** mimalloc's `mi_heap_delete_page` ignores the result of
  `mi_page_claim_ownership`. rimalloc's version stops the walk when the claim
  of an abandoned page fails (`return false` after `mi_assert_internal!(false)`).
  `delete_claim_unowned` proves the claim cannot fail under the
  precondition, so the two agree there. Outside it they fail differently;
  see [What a failed claim does](#what-a-failed-claim-does).
- **The internal and public safety comments were updated to match the precondition.**
  Previously `mi_heap_delete_pages` (`src/allocator/arena/heap_pages.rs`)
  claimed that concurrent remote frees were permitted through the page atomic
  protocol, which the model and explorer show breaks the walk. The `# Safety`
  comments on `mi_heap_delete_page`, `mi_heap_delete_pages`,
  `_mi_heap_move_pages`, `_mi_heap_destroy_pages` (`heap_pages.rs`) and
  `mi_heap_delete`, `mi_heap_destroy`, `mi_heap_force_destroy_*`
  (`src/allocator/heap.rs`) now explicitly require full quiescence, no live OS
  pages, no concurrent local or remote frees (including into moved pages), and
  post-delete synchronization (precondition 4).
- **The safe API meets the precondition.** `Heap`, `HeapRef` and their
  allocations are `!Send` and `!Sync`, and the allocations borrow the heap.
  So `Heap::drop` (a delete) runs on the only thread that used the heap,
  after every allocation from it is freed or forgotten. A forgotten
  allocation (`mem::forget` is safe) is a leak, not a race. If the forgotten
  allocation lives on an OS page (alignment above 64 KiB), it breaks the
  "no live OS page" part of the precondition (README).
- **OS pages are not walked, in C or in rimalloc.** OS pages never enter a
  heap's `pages` bitmap, and the abandoned-OS list is kept only with
  `visit_abandoned`, which is off by default (`options.c:153-157`,
  `arena.c:1147`). The heap is freed with such a page still live. In C, a later
  local free can then reach the freed theap and heap. When `visit_abandoned` is
  on and the walk does reach an OS page with blocks still in use, there are
  two failure modes:
  - C dereferences a null arena (`arena.c:2336`).
  - rimalloc's `PageArenaMembership::from_page` returns `None` and the walk
    stops (`heap_pages.rs:351`). This is a second "stop the walk" path.
- **Freed theaps keep stale page pointers.** The C walk notes "yikes.. better
  not to try to access this from a thread later on": a freed theap's queues
  still point at moved pages. The model assumes a thread never uses a freed
  theap again. Nothing in the model enforces that, so it is an obligation on
  the theap lifecycle code.

### What a failed claim does

For pages that are still in a theap, both versions ignore the claim's
result. That is by design: the theap's thread set the owned bit, and freeing
the theaps detached it. The difference is only for abandoned pages. Their
claim fails only if the precondition is broken and another thread T holds
the page, in one of three ways:

- T pushed a remote free onto the unowned page and is now in
  `mi_free_try_collect_mt`;
- T is allocating in the heap and claimed the page from the abandoned bitmap;
- T is between abandoning the page and unowning it.

The explorer's "remote frees" and "quiescent at the start" traces reach
exactly this state.

**mimalloc carries on, and can hang.** If T claimed the page from the
bitmap, T left the bit clear and the page flagged as mapped until it
reclaims it (`arena.c:635-638`). The walk's unabandon then waits in
`mi_bitmap_clear_once_set` for a bit nobody will set, and the walk spins
forever. Otherwise, the walk and T both hold the page:

- Both write the page's fields (free lists, `used`, queue links): a data race.
- Both may free the page. The walk frees it on a stale `used == 0` or moves
  it to the main heap, while T frees it when it collects the last block. The
  result is a double free of the page's slices and page-map entries, or a
  move of a page that has already been freed.
- The walk's unabandon clears the page's bit. If T read the page as mapped
  before that, its own unabandon waits in `mi_bitmap_clear_once_set` for a
  bit that nobody will set again, so T can spin forever (`waitEnds` broken).
  A moved page is mapped into the main heap's bitmap, not this one.
- T reads `page->heap` to reclaim or re-abandon the page while that heap is
  being freed.

Where the walk does not hang, the damage is confined to one page, but it is
silent. The `mi_page_is_owned` assertion after the claim passes, because the
bit is set either way.

**rimalloc stops the walk, if it sees the failure.** rimalloc reads
`mi_page_is_abandoned` *before* it claims (`heap_pages.rs:295-303`). If T has
already reclaimed the page into its theap, the walk takes the theap branch:
it ignores the claim result and calls `set_theap(NULL)`, then moves or frees a
page T is using, exactly as C does. Only when the read comes before T's
reclaim does rimalloc see the failed claim. In that case the contested page
is left to T, so there is no race on that page. But returning `false` ends the whole traversal: the
rest of this arena's bitmap, every later arena and the OS-abandoned list are
all skipped. `mi_heap_delete_pages` discards the result (`let _ =`), and
`mi_heap_delete` / `mi_heap_destroy` then free the heap anyway, including its
per-arena `pages` and `pages_abandoned` bitmaps (`mi_heap_free`). Every page
the walk did not reach, plus the contested one, is left behind:

- its `page->heap` points to the freed heap;
- if abandoned and mapped, it sits in a freed bitmap. No allocation can find
  it again (a leak), and a later unabandon reads freed memory;
- if in another thread's theap, it keeps that thread's id.

After `mi_heap_delete` the program may still free these blocks, and every
such free reaches the freed heap through `page->heap`: use after free. T does
the same when it finishes. After `mi_heap_destroy` the pages and their
blocks are never freed. The damage is wider and comes later, possibly long
after the call.

**Neither is a safe fallback.** Only the precondition makes the walk sound.
The two versions differ in where the damage lands and how visible it is.
rimalloc's `mi_assert_internal!(false)` flags the misuse in debug builds,
where C stays silent. In release builds both fail silently.

Possible changes (1 is done; 2 and 3 are not made and not modelled):

1. **Document the precondition** in the `# Safety` comments of
   `mi_heap_delete`, `mi_heap_destroy` and `mi_heap_delete_pages`. *(Done.)*
2. **Make a failed claim fatal in release builds** (report the error and
   abort). A failed claim of an abandoned page proves the contract was
   broken, and delete is not a hot path, so stopping the program is better
   than silent corruption. It is a behaviour change from mimalloc.
3. **Wait for T and retry.** This does not work as it stands: T may free the
   page in the meantime, so the walk would touch freed memory, or T may
   abandon the page back into the heap being deleted. It would need a new
   hand-over protocol, which would have to be modelled first.

## Other model files

- `Model/Page.lean`: one page's lists. `_mi_page_malloc`,
  `mi_free_block_local`, `mi_page_thread_collect_to_local`,
  `mi_page_extend_free` (`src/allocator/page.rs`, `src/allocator/free.rs`).
- `Model/Arena.lean`: `mi_bbitmap_try_find_and_clearN`, which clears field
  by field and rolls back on failure (`mi_bchunk_try_clearN`), and
  `mi_bbitmap_setN`. Its users are `mi_arena_try_alloc_at`,
  `mi_arena_try_purge_range` and `mi_arena_purge`
  (`src/internal/bitmap.rs`, `src/allocator/arena.rs`,
  `src/allocator/arena/purge.rs`).
  - Real multi-slice claims can cross 512-bit chunk boundaries when
    `n > MI_BCHUNK_BITS` (`mi_bbitmap_try_find_and_clearN_` in
    `src/internal/bitmap.rs:1825`); the model allows any contiguous range,
    covering both intra-chunk and cross-chunk claims.
  - The chunkmap is only a search hint, so it does not affect exclusivity
    (though its Dekker synchronization does constrain relaxing bitmap atomics).
  - Every write to `slices_committed` is made by whoever holds the range in
    `slices_free` (`Arena.step .commit` checks the agent's claimed range
    `st ≤ i ∧ i < st + n`, and `committed_only_owner` derives exclusive
    ownership from `Inv`). I checked `arena.c:253`, `292-293`, `1092`,
    `2036-2048` and arena initialisation at `1573`. The lazy page commit
    (`page.c:669`) does not touch the bitmap.
- `Proofs/Slices.lean`: the page model's `init` and `release` are exactly
  atomic claims and frees of slice runs, and `arena_refines` shows the
  bit-by-bit claim of `Model/Arena.lean` implements those.
- `Proofs/ThreadId.lean`, `Proofs/HeapThreadId.lean`: the thread-id word's
  invariant (`XPage`) and what a relaxed load of it may decide; the page map
  (`pmap`, registered on `init` for `min(n, regSlices)` slices and cleared on
  release and destroy) and `_mi_page_ptr_unalign` resolve every pointer the
  program holds to its block.
- `Proofs/Reuse.lean`: whoever has seen a page's memory has seen every access
  to the pages that held its slices before. Together with the slice
  invariant, this covers reuse of freed slices by pages of any size.
