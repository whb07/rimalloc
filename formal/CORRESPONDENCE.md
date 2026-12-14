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
| `init` | slices claimed from the arena | `_mi_arenas_page_alloc`, `mi_page_init`, `_mi_page_map_register` | `src/allocator/arena.rs` (`_mi_arenas_page_alloc`), `src/allocator/page_map.rs` |
| `release` | holder; not mapped; `used == 0` | `_mi_arenas_page_free`, `_mi_page_map_unregister` | `src/allocator/arena.rs` (`_mi_arenas_page_free`), `src/allocator/page_map.rs` |
| `alloc` | holder | `_mi_page_malloc` (`alloc.c`) | `src/allocator/alloc.rs` (`_mi_page_malloc_zero_typed`) |
| `freeLocal` | holder frees a block it uses | `mi_free_block_local` (`free.c`) | `src/allocator/free.rs` |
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
  by collecting until the list is empty or the page is all free. In the
  partial-collect path it does so by collecting fully when `used == 1`.
- **A claimed page is never unowned.** It must be reclaimed or released
  (`unown` excludes `claimed`). Unowning it would leave a page flagged as mapped
  that is in no bitmap, and the next `unmap` would wait forever (`waitEnds`).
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

Sites in **bold** could be weakened from acq_rel to the single ordering shown.
On x86-64 this changes nothing: every locked read-modify-write is a full
barrier. On AArch64 it lets the compiler use the one-sided forms of the
LSE instructions. Measure with `benches/` before taking this. The bitmap
helpers in `src/internal/bitmap/bfield.rs` are shared by all bitmaps, so a
weaker ordering there needs per-call-site variants.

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
  `src/allocator/page_map.rs`), which removes that race. The model needs only
  that the entry's write happens before a free of a block of the page, which
  the block's hand-off already gives (`userView`: `hdr`), so a relaxed store
  would also be enough.
- No divergence from the modelled protocol was found.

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
