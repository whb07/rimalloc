# Model ↔ mimalloc ↔ rimalloc

How the Lean model maps onto the C reference (`mimalloc-3.3.2/src`) and the
Rust translation (`src/`). When you change a Rust site below, check that it
still implements its model transition, with the same guard and at least the
required ordering. If the protocol itself changes, change the model and
re-run `lake build` and `lake exe explore`.

## Transitions (L2, `Model/Protocol.lean`)

Each `Act` is one atomic step. The "guard" column is what the code must know
before taking the step; the proofs rely on it.

In `--cfg rimalloc_model_trace` builds, each rimalloc site below records its
step (`model_event!`, `core/src/allocator/model_trace.rs`), and
`scripts/check-model-trace.sh` replays the recorded runs through the model
(README, "Checking the Rust against the model"). A step that publishes
something to other threads (`release`, `map`, `rearm`) is recorded just before
its atomic operation, and one that consumes something (`find`, `claim`,
`collect`, `push`) just after it, so a consumer is never recorded before what
it consumed. When a site changes, keep its `model_event!` with it.

| Act | Guard | mimalloc 3.3.2 | rimalloc |
|---|---|---|---|
| `init` | a run of free slices; a page id never used | `_mi_arenas_page_alloc` → `mi_bbitmap_try_find_and_clearN` (acquire), `mi_page_init`, `_mi_page_map_register` | `core/src/allocator/arena.rs` (`ThreadHeapLocal::alloc_page_from_arenas`, `ArenaRef::try_alloc_at`), `core/src/allocator/page_map.rs` (`PageRef::register_in_page_map`) |
| `release` | holder; in theap or abandoned (not mapped or claimed); `used == 0` | `_mi_arenas_page_free`, `_mi_page_map_unregister`, then `mi_bbitmap_setN` on its slices (release) | `core/src/allocator/arena.rs` (`AllFreePage::release_to_arena`), `core/src/allocator/arena/purge.rs`, `core/src/allocator/page_map.rs` (`PageRef::unregister_from_page_map`) |
| `alloc` | holder; the pointer, `adj` bytes into the block, is aligned and inside the registered slices | `_mi_page_malloc` (`alloc.c`); `mi_heap_malloc_zero_aligned_at` moves the pointer | `core/src/allocator/alloc.rs` (`ThreadHeapLocal::alloc_from_page`), `core/src/allocator/alloc/aligned.rs` |
| `markInterior` | the program's thread, before the over-aligned pointer is returned; may no longer hold the page | `mi_page_set_has_interior_pointers(page, true)` (`alloc-aligned.c:112`), an atomic or | `SharedPage::mark_has_interior_pointers` (`core/src/allocator/page/model.rs`, called from `core/src/allocator/alloc/aligned.rs` and `core/src/allocator/alloc/guarded.rs`) |
| `clearInterior` | holder; `used == 0` | `_mi_page_retire`, `_mi_page_free` (`page.c:409,438`) | `Page::clear_has_interior_pointers` (`core/src/allocator/page/model.rs`, called from `core/src/allocator/page.rs`) |
| `freeLocal` | a relaxed load of `xthread_id` names the thread | `mi_free_ex` (`free.c:185`), `mi_free_block_local` | `core/src/allocator/free.rs` (`LocalPage::free_block`) |
| `push` | the program holds the block | `mi_free_block_mt` CAS: always sets the owned bit; takes the page if the bit was clear | `core/src/allocator/free.rs` (`ForeignPage::free_block`), `AtomicThreadFree::try_push` |
| `collect` | holder; list non-empty | `mi_page_thread_free_collect` CAS to empty | `AtomicThreadFree::detach_head` (wait-free `Acquire` swap), `core/src/allocator/page/lifecycle.rs` |
| `collectPartly` | holder that took the page by pushing `b`; collects only below `b` | `_mi_page_free_collect_partly` | `core/src/allocator/page/lifecycle.rs` (`OwnedAbandonedPage::collect_remote_tail`) |
| `moveLocal` | holder | `_mi_page_free_collect` | `core/src/allocator/page/lifecycle.rs` |
| `extend` | holder; `capacity + n ≤ reserved` | `mi_page_extend_free` | `core/src/allocator/page/extend.rs` (`ThreadHeapLocal::extend_page_free`) |
| `abandon` | holder; page in its theap | `_mi_page_abandon`, `mi_page_set_theap(page, NULL)` | `core/src/allocator/page.rs` (`LocalClass::abandon`) |
| `map` | holder; abandoned, not mapped | `_mi_arenas_page_abandon`: set abandoned-mapped, set bitmap bit | `core/src/allocator/arena/abandoned.rs` (`OwnedAbandonedPage::abandon_to_arena`) |
| `unmap` | holder; mapped; **waits until the bit is set** | `_mi_arenas_page_unabandon`: `mi_bitmap_clear_once_set` | `core/src/allocator/arena/abandoned.rs` (`OwnedAbandonedPage::unpublish`), `core/src/internal/bitmap/bfield.rs` |
| `reclaim` | holder; abandoned (not mapped) or claimed | `_mi_theap_page_reclaim` | `core/src/allocator/page.rs` (`OwnedAbandonedPage::reclaim_for`) |
| `unown` | holder; abandoned or mapped; **`tf.length < used`** | `mi_abandoned_page_unown`, `mi_abandoned_page_unown_from_free` | `core/src/allocator/arena/abandoned.rs`, `core/src/allocator/free/abandoned.rs`, `AtomicThreadFree::release_ownership` |
| `find` | bit set | `mi_bitmap_try_find_and_claim` clears the bit | `core/src/internal/bitmap.rs` (`BitmapRef::try_find_and_claim`) |
| `claim` | just cleared the bit | `mi_arena_try_claim_abandoned`: `mi_page_claim_ownership` | `core/src/allocator/arena/abandoned.rs`, `AtomicThreadFree::claim_ownership` |
| `rearm` | claim failed | `keep_abandoned`: `mi_bchunk_set` | `core/src/internal/bitmap.rs` (`BitmapRef::try_find_and_claim` `DeclineAndRestore`) |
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
  `OwnedAbandonedPage::release_ownership`). A change that reloads the head before that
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
    `core/src/allocator/page/model.rs` was fixed from load+store to a relaxed
    CAS loop with Loom test `store_owner_racing_with_interior_flag_preserves_both`
    in `core/src/allocator/block/concurrency_models.rs`),
    because the interior flag is set by a thread that may not hold the page;
  - the owner writing "not mine" itself when it abandons a page, so it can
    never read its own id back. Only the heap destroy walk writes on another
    thread's behalf, and every page it writes is destroyed before `delFinish`
    so no later local free can reach it;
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
  `BitmapRef::clear_once_set` / `mi_bitmap_clear_once_set`).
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
| `push` | acquire + release | release publishes the block's link; acquire is needed when the push takes the page | acq_rel | `AcqRel` (failure `Relaxed`) |
| `collect` | **acquire** | reads links published by pushes | acq_rel | `Acquire` (wait-free `swap`) |
| `claim` | **acquire** | takes the page and its fields from the last `unown` | acq_rel | `Acquire` (`fetch_or`) |
| `unown` | **release** | gives the page's fields to the next holder | acq_rel | `Release` (failure `Relaxed`) |
| `mapSet` | **release** | a claimer must see the initialised header | acq_rel | `AcqRel` |
| `findClear` | **acquire** | pairs with `mapSet` | acq_rel | `AcqRel` |
| `rearm` | **release** | a failed claimer's access to `xthread_free` must happen before the page is reused | acq_rel | `AcqRel` |
| `unmapClear` | **acquire** | pairs with `rearm` | acq_rel | `AcqRel` |
| `pageFree` | **release** | every access to the page happens before the next page in its slices | acq_rel | `AcqRel` |
| `pageAlloc` | **acquire** | pairs with `pageFree` | acq_rel | `AcqRel` |

Sites in **bold** suffice in the Lean model as single-sided orderings rather
than `acq_rel`. rimalloc now uses the exact single-sided orderings for the
three `xthread_free` sites (`collect` wait-free `Acquire` swap, `claim`
`Acquire` `fetch_or`, `unown` `Release` CAS, with `Relaxed` CAS failure
orderings) and keeps `AcqRel` on all six bitmap sites. **Do not treat the six
bitmap sites (`mapSet`, `findClear`, `rearm`, `unmapClear`, `pageFree`,
`pageAlloc`) as safe to relax in rimalloc**: the Lean model treats each bit in
isolation and omits shared 64-bit `bfield` words, the bitmap `chunkmap` summary
Dekker synchronisation (`core/src/internal/bitmap/chunkmap.rs`, verified by Loom),
and interactions with purging, `slices_committed`, and `slices_dirty`.

The comments in `free.c` ask whether release is enough at the push
(`mi_free_block_mt`) and at the collect (`mi_page_thread_free_collect`).
The answer is no for both. The push needs acquire too, because it may take
the page. The collect needs acquire, not release.

## Review findings

Each transition was compared against the C and the Rust code.

- **Orderings:** every rimalloc site above uses at least `requiredOrders`
  (exact one-sided orderings on `collect`/`claim`/`unown`, `AcqRel` on `push`
  and all six bitmap sites). `requiredOrders_sufficient` covers it.
- **Partial collect, unown, release:** the Rust code keeps the C shape.
  `OwnedAbandonedPage::collect_remote_tail` leaves the head published and collects
  fully at `used == 1`. `OwnedAbandonedPage::release_claim` collects until the list is
  empty or the page is all free, and calls `OwnedAbandonedPage::unpublish`
  before `AllFreePage::release_to_arena`.
- **Page-map entries:** the C code writes and reads them as plain memory
  (`sub[sub_idx] = page`). `is_in_heap_region` and the checked lookup read
  them for arbitrary pointers, so those reads can race with a concurrent
  (un)registration. rimalloc makes the entries atomic (`store_release` paired
  with acquire loads in `core/src/allocator/page_map.rs`), which removes that race.
  Although valid-pointer lookups (`page_map::lookup_unchecked`) already get `hdr`
  visibility through allocation plus block hand-off (`userView`, so
  `page_map::lookup_unchecked` uses `Relaxed` on all three levels), rimalloc's
  arbitrary-pointer lookups (`page_map::lookup_registered`,
  `macos_classify_allocation`) run without block hand-off and immediately
  dereference `page->area()`, `page->heap`, and `page->block_size`; therefore
  `store_release` / `Acquire` on `page_map::lookup_registered` is **required**
  and must not be weakened to relaxed. (Note: `heap::check_owned` is zero-deref
  via `page_map::lookup_registered`, `HeapPtr::contains_ptr` / `Heap::owns` is
  zero-deref via `HeapPtr::contains_page_local`, and `mi_heap_of` was removed.)
- **One divergence, and rimalloc is better.** On a failed claim, C sets
  only the chunk bit again (`bitmap.c:1327-1328`), not the summary bit in the
  bitmap's chunkmap. A concurrent `mi_bitmap_chunkmap_try_clear` can then hide
  a mapped page from allocation searches. That affects memory reuse, not
  safety. rimalloc restores both (`BitmapRef::try_find_and_claim` in
  `core/src/internal/bitmap.rs`). The model's `find` ignores the chunkmap.
- Otherwise no divergence from the modelled protocol was found.

## Heaps (`Model/Heap.lean`, `rimalloc` v2)

`rimalloc` v2 removed `mi_heap_delete` / page migration (`Heap::abandon`,
`_mi_heap_move_pages`, `mi_heap_delete*`) and supports only heap destruction
(`heap::destroy`, called by `Heap::drop` and `rimalloc_heap_destroy`),
unconditionally tracking and destroying both arena and OS-backed pages.

| HAct | Guard | mimalloc 3.3.2 | rimalloc v2 |
|---|---|---|---|
| `init` | the heap is live; `os` marks a page straight from the OS | `_mi_arenas_page_alloc` for a theap of that heap | `core/src/allocator/arena.rs` |
| `delStart` | heap quiescent; earlier work and block accesses handed over | `mi_heap_destroy` → `mi_heap_free_theaps` (`heap.c`) | `core/src/allocator/heap.rs` (`heap::destroy`, unlinking `subproc.heaps` first) |
| `delClaim` | live page (arena or OS) of the heap, not yet claimed by the walk (the destroying thread's own theap pages included) | `mi_heap_delete_page`: `mi_page_claim_ownership` (result ignored), then `mi_page_set_theap(page, NULL)` for theap pages | `core/src/allocator/thread_heap.rs` (`ThreadHeapPtr::detach_pages_for_teardown`: clears queues, `claim_ownership`, `PagePtr::set_theap(None)`, pushes OS pages to `os_abandoned_pages`) + `core/src/allocator/heap.rs` (`destroy_heap_page`: `try_claim_ownership` for previously abandoned pages) |
| core `unmap`, `release` | the walk holds the page | `_mi_arenas_page_unabandon`; `_mi_arenas_page_free` when `used == 0` | `OwnedAbandonedPage::unpublish`; `AllFreePage::release_to_arena` |
| `delDestroy` | held, abandoned, unmapped (arena or OS page) | `page->used = 0; _mi_arenas_page_free` | `core/src/allocator/heap.rs` (`destroy_heap_page`: `OwnedAbandonedPage::collect_free_lists`, `unguard_remaining_page_blocks`, `used = 0`, `AllFreePage::release_to_arena`) |
| `delFinish` | no live page (arena or OS) left in the heap | `mi_heap_free` | `core/src/allocator/heap.rs` (`OwnedHeap::free_meta`) |

While a heap is being destroyed, `allowed` lets only the destroying thread act
on its pages (with `unmap` and `release`), forbidding all allocations, claims,
frees, and block accesses on that heap while leaving unrelated heaps (including
the main heap) completely unaffected (`hfree_local_owner`). Because every page
of the destroyed heap is `.dead` at `delFinish`, no post-destroy barrier is
needed for later local frees on other heaps.

### The precondition, and why each part is needed

`lake exe explore` drops each part and prints how it fails:

| Dropped | What goes wrong |
|---|---|
| no free of the heap's blocks during the walk | a local free by the thread whose theap was detached races with the walk |
| … including remote frees | a remote free takes the owned bit of an unowned abandoned page; the walk's claim fails |
| no allocation in the heap during the walk | extending or allocating in a page races with the walk |
| quiescent at the start | a page held mid-abandon makes the walk's claim fail |
| walk handles OS-backed pages (`skipOsPages`) | an OS page is left live in the freed heap (the upstream mimalloc 3.3.2 bug when `visit_abandoned` is off) |
| walk claims the destroying thread's own pages (`skipOwnPages`) | the walk cannot finish |
| earlier work handed over | the walk races with the theap owner's earlier writes to page fields |
| no use of blocks while destroying | the freed slices no longer carry every access to the page, so the next page there would race |

`destroy_progress` proves that from any destroying state — including heaps with
live OS-backed pages or pages from the destroying thread's own theap — the walk
can always take a step and finish with zero live pages remaining.

### Review findings (`rimalloc` v2 vs mimalloc 3.3.2)

- **Three upstream mimalloc 3.3.2 hazards are fixed in `rimalloc` v2:**
  1. **No `mi_heap_delete` / page migration.** Removing `mi_heap_delete` and
     `Heap::abandon` eliminates moved-page remote-free races and the post-delete
     stale-`xthread_id` synchronisation hazard (precondition 4).
  2. **OS pages are unconditionally tracked and destroyed.** Unlike mimalloc
     3.3.2 (which skips OS pages unless `visit_abandoned` is enabled, leaving
     live OS pages in freed heaps or dereferencing a null arena at
     `arena.c:2336`), `rimalloc` v2 unconditionally tracks OS pages in
     `heap.os_abandoned_pages` (`core/src/allocator/arena/abandoned.rs`,
     `ThreadHeapPtr::detach_pages_for_teardown`) and destroys them in
     `DrainedHeap::destroy_pages` (`core/src/allocator/heap.rs`).
  3. **Freed theaps no longer keep stale page pointers.**
     `ThreadHeapPtr::detach_pages_for_teardown` (`core/src/allocator/thread_heap.rs`)
     clears `pages_free_direct`, every `theap.pages` queue, and `page->theap`
     before unlinking and freeing the theap.
- **The internal and public safety comments match the destroy precondition.**
  The `# Safety` comments on `heap::destroy` and `OwnedHeap::new`
  (`core/src/allocator/heap.rs`), which `DrainedHeap::destroy_pages` and
  `destroy_heap_page` rely on, explicitly require quiescence with prior
  operations and block accesses synchronized before entry, no concurrent allocation, claim, local or remote
  free, or block access, and no use after return.
- **The safe Rust API (`src/safe/mod.rs`) meets the precondition.**
  `Heap` is `!Send` and `!Sync`, `Heap::allocate` returns raw `NonNull<[u8]>`
  (which safe code cannot dereference or free), and `Heap::drop` calls
  `heap::destroy` (destroying both arena and OS-backed pages). Purely safe
  Rust therefore satisfies all preconditions — including forgotten OS-backed
  allocations. `unsafe` callers that share raw pointers across threads must
  still uphold preconditions 1–3 (`Rimalloc::deallocate` and `Heap::drop`).
- **A failed claim (`destroy_claim_unowned`) cannot happen under the
  precondition; outside it, failure is still unsafe.** Under quiescence,
  every active theap page is pre-claimed by the destroying thread in
  `ThreadHeapPtr::detach_pages_for_teardown` (`claim_ownership`) and every
  previously abandoned page is unowned (`destroy_claim_unowned`), so
  `destroy_heap_page`'s `if page_ptr.is_owned()` fast path
  (`core/src/allocator/heap.rs`) only hits pages pre-claimed by the same thread, and
  `try_claim_ownership()` always succeeds on the rest.
  Outside the precondition, if another thread `T` concurrently holds an
  abandoned page:
  - if `T` already holds the owned bit when `page_ptr.is_owned()` runs,
    `rimalloc` v2 mistakes `T`'s ownership for a pre-claim and races/double-frees
    or hangs in `BitmapRef::clear_once_set`, just like C mimalloc;
  - if `T` claims in the narrow window after `page_ptr.is_owned()` returns `false`,
    `try_claim_ownership()` fails, `alloc_debug_assert!(false)` fires in debug
    builds, and `destroy_heap_page` returns while the `for_each_set` closure
    returns `ControlFlow::Continue(())` — skipping that single contested page
    (leaving its `page->heap` pointing to the freed heap) instead of aborting
    the whole walk.
  Only the precondition makes destroy sound; making a failed claim fatal in
  release builds remains an optional hardening step (not made, not modelled).

## Page field access (`Model/Access.lean`)

Each field of rimalloc's `Page` (`core/src/allocator/page/model.rs`) falls in one
access class, which the model represents by one location:

| Class | Rust fields | Model | Rule (`Proofs/Access.lean`) |
|---|---|---|---|
| fixed | `reserved`, `start`, `block_size`, `keys`, `heap`, `memid` | `.hdr p` | written only by `init` and `release` (`hdr_kept`); read by any thread reaching the page, which `rmwTf` checks never races |
| atomic | `xthread_id`, `xthread_free` | `.xw p k`, `rmwTf` | atomic operations, any thread |
| held | `free`, `used`, `capacity`, `retire_expire`, `free_is_zero`, `local_free`, `theap`, `next`, `prev`, `slice_committed` | `.fields p` | only the holder (`held_by_holder`) |

A thread that does not hold a page reaches it only through a block it is
freeing, and gives the block up with the free (`push_ends_use`); a released
page has no block in use (`release_no_live_blocks`). `reachable_raceFree`
orders every access to `.fields p` and `.hdr p` after the writes it depends
on. `held` fields in the model include the queue links and flags rimalloc
keeps in the page (the model's `fields` location stands for all of them).

Writes to a page's lists and counters (`free`, `local_free`, `used`,
`capacity`, `free_is_zero`) happen only inside the page kernel's transitions
(`core/src/allocator/page/`): allocation pops, frees, collects, local-list moves and
extension, each the Rust form of a one-page operation of `Model/Page.lean`
(`PageOp`), fed from the page itself or from a block of that page. So no list,
block or count of one page is written into another (`page_changes_by_ops`,
`freed_block_of_page`), and the setters stay private to the page module.

The field types in `Page` (`core/src/allocator/page/model.rs`) follow the table:
fixed fields are plain, held fields are `Cell`s, and the `next`/`prev` links
are `UnsafeCell` slots, since rimalloc also rewires them from the neighbours'
holders under the lock of a heap's list of abandoned OS-backed pages, which
the model does not describe. A page capability that holds its page lends a
`&Page`, whose reads are safe; anything that only keeps the page live lends a
`&SharedPage`, which reads the fixed and atomic fields.

## Thread heap access (`Proofs/HeapAccess.lean`)

A thread heap (`ThreadHeap`, `core/src/allocator/thread_heap.rs`) keeps its page
queues, direct cache, page count, retire bounds and statistics for one thread.
In the model they change when a page joins or leaves that thread's theap,
which only that thread does (`theap_moves_by_owner`), and when its owner
allocates and frees in its pages. The one other writer is heap destroy
(`ThreadHeapPtr::detach_pages_for_teardown`), which during its epoch is the
only thread acting on the heap's pages (`destroy_exclusive`). The Rust code
gives the fields to the owning thread's `HeapToken` and to teardown under that
epoch.

## Metadata lifetimes the models assume

The models treat the subprocess, its arenas and the page map as always present:
their actions read and update the arena registry, slice bitmaps and page-map
entries, but never create or free those structures. rimalloc matches: no arena
or subprocess is freed before exit teardown (`unsafe_destroy_all`,
`core/src/allocator/init/subproc.rs`), whose contract forbids any later use. The
Rust code relies on the same fact to reach them through `&'static` references
(`&'static Subproc`, `ArenaRef`) with safe accessors. What changes inside them
after setup, the slice bitmaps and the purge deadlines, is atomic, and the
commit model (`Model/Commit.lean`) covers it.

## Other model files

- `Model/Page.lean`: one page's lists. `ThreadHeapLocal::alloc_from_page`,
  `LocalPage::free_block`, `LocalPage::collect_free_lists`,
  `ThreadHeapLocal::extend_page_free` (`core/src/allocator/alloc.rs`,
  `core/src/allocator/page/lifecycle.rs`, `core/src/allocator/page/extend.rs`,
  `core/src/allocator/free.rs`).
- `Model/Arena.lean`: `BinnedBitmapRef::try_find_and_clear` (C:
  `mi_bbitmap_try_find_and_clearN`), which clears field by field and rolls back
  on failure (`BitChunk::try_clear_range` / `mi_bchunk_try_clearN`), and
  `BinnedBitmapRef::set_range` (`mi_bbitmap_setN`). Its users are
  `ArenaRef::try_alloc_at`, `ArenaRef::try_purge_range` and `ArenaRef::purge_range`
  (`core/src/internal/bitmap.rs`, `core/src/allocator/arena.rs`,
  `core/src/allocator/arena/purge.rs`).
  - Real multi-slice claims can cross 512-bit chunk boundaries when
    `n > BCHUNK_BITS` (`BinnedBitmapRef::try_find_and_clear_multi_chunk` in
    `core/src/internal/bitmap.rs:1345`); the model allows any contiguous range,
    covering both intra-chunk and cross-chunk claims.
  - The chunkmap is only a search hint, so it does not affect exclusivity
    (though its Dekker synchronization does constrain relaxing bitmap atomics).
  - Every write to `slices_committed` is made by whoever holds the range in
    `slices_free` (`Arena.step .commit` checks the agent's claimed range
    `st ≤ i ∧ i < st + n`, and `committed_only_owner` derives exclusive
    ownership from `Inv`; rimalloc's `BitmapRef::for_each_run` sub-run updates
    in `ArenaRef::try_alloc_at` and `ArenaRef::purge_range` remain strictly within the
    claimed range). I checked `arena.c:253`, `292-293`, `1092`, `2036-2048` and
    arena initialisation at `1573`. The lazy page commit (`page.c:669`) does
    not touch the bitmap.
- `Model/Commit.lean` (L3b, commit and purge), step by step:

  | Act | rimalloc |
  |---|---|
  | `claim` | `ArenaRef::try_alloc_at` → `ClaimedArenaSlices::try_claim` (`core/src/allocator/arena.rs`); the claim-time popcounts that pick the branch |
  | `setupNext` | the rest of `try_alloc_at`, per slice: `charge_first_use`, `mark_dirty`, `commit_run` / `commit_uncommitted_runs` (`os::commit`), or the no-commit path's `os::decommit_effective` over committed runs |
  | `commitRest` | `try_alloc_at`'s no-commit path committing the rest when a decommit left memory committed |
  | `toPage` | `ThreadHeapLocal::alloc_fresh_page` taking `initially_committed` / `initially_zero` (`slice_committed`, `free_is_zero`) |
  | `extend` | `alloc_fresh_page`'s on-demand `PendingFreshPage::commit_prefix`, and `extend_page_free`'s `os::commit` of the gap (`core/src/allocator/page/extend.rs`) |
  | `release`, `reconcileNext` | `AllFreePage::release_to_arena` → `ArenaRef::reconcile_partial_commit` |
  | `scheduleNext`, `free` | `free_slices` → `ArenaRef::schedule_purge` (skip, immediate `purge_range`, or `slices_purge`) → `slices_free.set_range` (`core/src/allocator/arena/purge.rs`) |
  | `drain`, `purgeClaim`, `purgeNext`, `purgeFree` | `ArenaRef::try_purge` → `drain_aligned_ranges` → `try_purge_range` / `try_clear_in_chunk` → `purge_range` (`os::purge`) → `set_range` |
  | `State.init` | `Subproc::reserve_os_arena` (overcommit pre-adjust and restore, `core/src/allocator/arena/os_memory.rs`) and `init_arena` (`core/src/allocator/arena/metadata.rs`) |

  Each row's rimalloc site records its step in trace builds (`cclaim`,
  `crun`, `csetup`, `cextend`, `crelease`, `csched`, `cfree`, `cpclaim`,
  `cpfree`, and `carena` for `State.init`), replayed by
  `Rimalloc/CommitTrace.lean`.

  The explorer re-creates three bugs rimalloc had here and requires each to
  be caught: clearing committed bits without decommitting (d952a0d6), not
  reconciling a page's on-demand commits when it is given back (97b9bb3b),
  and accounting off from arena creation (6ea87c89).
- `Model/Bitmap.lean` (L3c, words and chunkmap):

  | Act | rimalloc (`core/src/internal/bitmap.rs`, `bitmap/chunkmap.rs`, `bitmap/bfield.rs`) |
  |---|---|
  | `free`, `freeMark` | `BitmapRef::set_range` / `BinnedBitmapRef::set_range`: `BitChunk::set_range` (`atomic_set_mask`), then `mark_chunk_nonempty` |
  | `check`, `read`, `clearMark`, `restore` | `BitmapRef::try_mark_chunk_empty`: `all_clear_relaxed`, `chunkmap.clear_bit`, `all_clear_relaxed`, `chunkmap.set_bit` |
  | `claim1`, `claim2`, `remark` | `BitChunk::try_clear_up_to_field` (`atomic_try_clear_mask` on each word, `atomic_set_mask` roll-back) and `BinnedBitmapRef::try_clear_in_chunk`'s `RolledBack` → `mark_chunk_nonempty` |

  The real code runs under loom in `core/src/internal/bitmap/loom_models.rs`
  (`--cfg loom`, from `scripts/check-concurrency-models.sh`), with copies of
  the three broken protocols the explorer also catches.
- `Proofs/Slices.lean`: the page model's `init` and `release` are exactly
  atomic claims and frees of slice runs, and `arena_refines` shows the
  bit-by-bit claim of `Model/Arena.lean` implements those.
- `Proofs/ThreadId.lean`, `Proofs/HeapThreadId.lean`: the thread-id word's
  invariant (`XPage`) and what a relaxed load of it may decide; the page map
  (`pmap`, registered on `init` for `min(n, regSlices)` slices and cleared on
  release and destroy) and `PagePtr::block_start_for` (C:
  `_mi_page_ptr_unalign`) resolve every pointer the program holds to its block.
- `Model/Lifecycle.lean` (L1.5, a thread heap's page queues; replayed by
  `Rimalloc/LifecycleTrace.lean`):

  | Lean | rimalloc (`core/src/allocator/page/queues.rs` unless noted) |
  |---|---|
  | `State.unlink`, `pushBack`, `pushFront`, `sync` | `unlink_node`, `push_back_node`, `push_front_node` with their callers' `sync_direct_cache` |
  | `State.move` | `PageQueuePtr::enqueue_from` |
  | `fresh`, `reclaim` | `push_page_front` (`alloc_fresh_page_for_queue`), `push_page_back` (`OwnedAbandonedPage::reclaim_for`) |
  | `select` | `QueuedPage::move_to_front` and `reset_retire_expire` in `find_free_page` (`page.rs`) |
  | `toFull`, `unfull` | `QueuedPage::into_full`, `QueuedPage::unfull` |
  | `destroy`, `abandon` | `PageQueuePtr::remove` from `free_from_normal`, `free_from_full`, `LocalClass::abandon` (`page.rs`) |
  | `retire`, `tick`, `unretire` | `set_retire_expire` (`page/model.rs`) from `AllFreePage::retire`, `collect_retired_pages` and the resets |
  | `teardown` | `detach_pages_for_teardown` (`thread_heap.rs`) |
  | `Proof` | `ActivePage`, `FullPage`, `QueuedPage<NormalQueue>`, `QueuedPage<FullQueue>`, `ActivePage` with a countdown (retired), `OwnedAbandonedPage` |

- `Spec/Arith.lean` (64-bit arithmetic; values checked by
  `core/src/allocator/spec_tables_tests.rs`):

  | Lean | rimalloc |
  |---|---|
  | `wordSizes`, `binOfWords`, `size` | `PAGE_QUEUE_WORD_SIZES`, `bin_index_for_wsize`, `bin_block_size` (`core/src/allocator/page/bins.rs`) |
  | `alignAdjust` | `align_adjust` (`core/src/allocator/alloc/aligned.rs`) |
  | `blockOffset` | `block_offset`, used by `PagePtr::block_start_for` (`core/src/allocator/free.rs`) |
  | `encode`, `decode` | `EncodedWord::encode_block`, `decode_raw` (`core/src/allocator/block.rs`) |
  | `registeredLen`, `registeredEnd` | `registered_slices`, used by `slice_range` (`core/src/allocator/page_map.rs`) |
  | `pageBlockStartOffset`, `alignUp` | `page_block_start_offset_with` (`core/src/allocator/arena.rs`), `align_up` |

  `direct_cache_start` has no Lean counterpart: its domain is finite and
  `const_bin_sizes_and_direct_cache_ranges_partition_small_bins`
  (`core/src/allocator/page/tests.rs`) checks all of it.
- `Proofs/Reuse.lean`: whoever has seen a page's memory has seen every access
  to the pages that held its slices before. Together with the slice
  invariant, this covers reuse of freed slices by pages of any size.
