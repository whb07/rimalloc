# Strict Internal Types

The crate-private types co-located under `src/allocator/` (shared scalars,
layouts, pointers, and memory-ID descriptors in
`src/allocator/{config,layout,memid,ptr,scalar}.rs`, plus domain models in
`block`, `page`, `arena`, `heap`, `thread_heap`, and `free`) encode allocator
invariants without changing the C ABI or hot-path representation. Internal
constants and layout definitions live in `src/allocator/config.rs` and each
domain's model; the sealed public C surface lives in `include/rimalloc.h` and
`capi/`.

## Design rules

- Scalar wrappers distinguish sizes, alignments, counts, bins, indexes, and
  packed words when the distinction prevents invalid internal calls.
- Pointer wrappers are non-null identities with explicit accessors. Allocator
  metadata wrappers do not implement `Deref` or `DerefMut`.
- Metadata structs (`Page`, `PageQueue`, `Block`, `ThreadHeap`, `Tld`,
  `HeapMeta`, `Subproc`, `Arena`, `ArenaPages`) keep their fields private to
  their module tree, so the `*Ptr` accessors are the only way in; statics are
  built by `const fn` constructors in the defining module. Pointer fields are
  `Option<NonNull<T>>`, which has the layout of `*mut T` (`None` is null), even
  where the pointer is never null once initialized, because the metadata is
  carved out of zeroed memory. Offsets the release assembly hard-codes are
  exported as constants (`page::offsets`, `Block::NEXT_OFFSET`,
  `ThreadHeap::PAGES_FREE_DIRECT_OFFSET`) and asserted there; layout checks
  that need private fields live in the defining module's tests.
- Metadata that lives until exit teardown is reached through `&'static`
  references, so its accessors are safe: the one subprocess (`SUBPROC_MAIN`;
  none is ever created or freed) is `&'static Subproc`, and every subprocess
  back-pointer names it; a published arena is an `ArenaRef` (compared by
  address), made only from a registry entry, an arena `MemId`, or by
  `init_arena` after it publishes the arena, which it sets up through a raw
  pointer until then. An `ArenaRef` reads the arena's header as a
  `&'static Arena` but keeps the pointer the arena was set up through, and
  slice addresses come from that pointer: the header sits at the start of the
  arena's memory, and a reference to it may only reach the header's own bytes.
  Only `unsafe_destroy_all` (`init/subproc.rs`) frees such metadata, and its
  contract forbids any later use.
- Linear capabilities represent validated pointers, page state, queue
  membership, detached lists, and ownership transitions. They implement
  neither `Copy` nor `Clone`.
- Context proofs are different: `ThreadHeapLocal<'t>` (the current thread's
  initialized heap, with local mutation rights) and `ThreadHeapProbe<'t>` (that
  heap or the read-only uninitialized sentinel) are `Copy`, like `&'t T`, and
  `!Send`. Their lifetime borrows a `ThreadScope` created by the function that
  makes the proof, so a proof cannot outlive that function; the unsafe
  constructor's contract covers the scope's lifetime. Finding an available page
  in a probe's direct cache yields the `ThreadHeapLocal` it implies.
  `LocalNormalQueue<'t>` (from `ThreadHeapLocal::normal_queue`) proves a queue
  is that heap's normal queue and carries its block size, and `HugeAlignment`
  (an `Alignment` above `PAGE_MAX_OVERALLOC_ALIGN`) is the only form a
  huge-page alignment takes, so neither is a caller obligation.
- A thread heap is read as `&ThreadHeap`: its fields are atomics, cells, or
  fixed once it is published, so its accessors are ordinary `&self` methods.
  Cells hold what only the owning thread writes (page count, retire bounds,
  collection counters, policy, the direct page cache, each queue's links and
  count); heap destroy, the one other writer, cannot run while the thread uses
  the heap (`formal/Rimalloc/Proofs/HeapAccess.lean`). The list links, which
  other threads rewire under the list locks, are cells only the lists reach.
  A thread's own statistics are cell counters (`ThreadStats`), updated
  through `ThreadHeap::stats()` without `unsafe`; `take` and `snapshot` turn
  them into a plain `LocalStats` for merging and reporting.
  `ThreadHeapLocal<'t>` and `ThreadHeapProbe<'t>` dereference to
  `&ThreadHeap`; they keep the raw handle and lend the reference. Writes that
  other code trusts stay `unsafe` (`set_page_count`, `fill_direct_pages`,
  `set_heap`, `set_tld`); policy, the collection counters and the retire
  bounds have safe setters. The retire bounds are a hint:
  `collect_retired_pages` checks each bin they name, so no value can lead it
  outside the normal queues. Code that holds only a `ThreadHeapPtr` (TLS
  lookups, initialization, teardown) makes the one promise
  `ThreadHeapPtr::as_ref` asks for.
- A page is read through a reference too. `Page`'s field types say who writes
  each field once the page is published: plain fields are fixed at set-up,
  atomics are written by any thread, `Cell`s by the thread that holds the page,
  and the queue links are `UnsafeCell` slots for the queue and list kernels. A
  capability that holds its page lends a `HeldPage`, which dereferences to
  `&Page`: every field reads safely. One that only keeps the page live lends a
  `PageRef`, which dereferences to `&SharedPage`: the fixed and atomic fields.
  Both views keep the raw handle and lend the reference one use at a time,
  because the code that releases a page frees its metadata through that
  handle. Writing a held field is an `unsafe` method of `Page` only when
  unsafe code relies on the value (a free list must belong to its page, `used`
  must count its blocks); its contract is about the value alone. `PagePtr`
  keeps what a reference cannot do: set-up and release writes of the fixed
  fields, the queue links, and the atomic words for the protocols that publish
  a page. Code that has only a `PagePtr` makes one promise, with
  `PagePtr::as_held` or `PagePtr::as_live`. The empty-page sentinel is not a
  set-up page and is reached only as a `PagePtr`.
- A page of the current thread's heap is in one of three queue states, and the
  moves between them are safe methods of the proofs: `DetachedPage` (owned,
  linked nowhere: fresh, reclaimed or just unlinked), `ActivePage` (linked in
  its home queue) and `FullPage` (linked in the full queue). `push_front` and
  `push_back` link a detached page into the queue its own thread heap and
  block size select; `unlink` gives a detached page back; `into_full`,
  `unfull` and `move_to_front` relink a queued one. None takes a queue or a
  heap from its caller, so a page cannot be linked where its owner would not
  look for it. The link writes themselves (`unlink_node`, `push_front_node`,
  `push_back_node`) are private to `page/queues.rs` and are checked against a
  `Vec` model in every state of a four-page queue.
- Arena functions do not ask their callers to promise that platform
  callbacks stay valid and do not unwind: that is the contract of the platform
  itself (`unsafe trait Platform` for the hooks backend, the OS primitives
  otherwise), made once. So claiming slices (`ClaimedArenaSlices::try_claim`,
  `try_alloc_at`), finding or reserving an arena, and purging
  (`collect_arenas`, `try_purge*`) are safe: each acts only on a range it has
  itself claimed in the free bitmap. `slice_start` and `page_at_slice` check
  their index and stop the process for one outside the arena. What stays
  `unsafe` in the arena is acting on a range someone else claimed
  (`purge_range`, `schedule_purge`, `free_slices`, `reconcile_partial_commit`),
  which the caller must own.
- A heap's page table for an arena is an `ArenaPagesRef<'a>`: it names its
  arena and lives as long as the heap it is borrowed from, so its bitmaps are
  read safely. Claiming an abandoned page from it
  (`ArenaPagesRef::find_and_claim_abandoned`) and a page's membership
  (`PageArenaMembership::of`, from a held page) are safe. A fresh page's
  transaction (`PendingFreshPage<'a>`) owns its slices until it is registered:
  setting its page bit, zeroing its metadata slot and committing its first
  bytes are safe methods that act only on what it owns, and dropping it rolls
  everything back.
- Destroying a heap is a typestate: `OwnedHeap` (the one `unsafe` promise,
  that the heap is quiescent and nobody else destroys it) is unlinked and
  drained into a `DrainedHeap`, out of every list and with no thread heaps,
  whose `destroy_pages` and `free_meta` are safe.
- A thread's local data is a plain `&'t Tld` from `ThreadHeapLocal::tld()`.
  Once a TLD is published only its thread-heap list (under its lock) and the
  main thread's id (an atomic) change, so its accessors are ordinary `&self`
  methods. `TldPtr` remains for the stored field, for creation, and for the
  thread-exit code that frees the TLD, which keeps the raw handle; code that
  holds only a `TldPtr` makes the one promise `TldPtr::as_ref` asks for.
- A heap's metadata is read the same way, as `&HeapMeta`: once a heap is
  published only its atomics, the lists under its locks and its
  subprocess-list links change. Those links sit in cells that only the list
  reaches, because other threads rewire them under the list's lock while the
  heap is in use. The main heap names its subprocess from compile time.
  `HeapPtr` remains the stored and compared handle, with `HeapPtr::as_ref` as
  the one promise of liveness.
- `HeapRef<'a>` is a heap known to stay live for `'a`: the main heap
  (`heap_main()`, `'static`), the heap of a `ThreadHeapLocal<'t>`, the heap of
  a held page (`HeldPage::heap`), each heap visited under the subprocess heap
  list's lock, and a public `Heap` while it is borrowed. It keeps the heap's
  own pointer (`ptr()`, for storing and comparing) and dereferences to
  `&HeapMeta`. Thread-heap lookup (`theap`, `theap_peek`), ownership checks
  (`contains_ptr`), the per-arena page tables and arena iteration take it and
  are safe. Allocation, reallocation and collection through a `HeapRef` stay
  `unsafe` for one remaining reason: no token or page proof of that heap's
  thread heap may be live on the calling thread. The C entry points make a
  `HeapRef` from the caller's pointer in one place.
- A heap proof does not prove that a page proof is still valid: being `Copy`,
  `ThreadHeapLocal` cannot stop one from being held across a call that
  allocates from, retires, frees or abandons that page. `HeapToken<'t>` can.
  It is not `Copy`, and the methods that may act on any of the heap's pages
  (`alloc_request`, `alloc_generic`, `alloc_guarded`, `alloc_guarded_aligned`,
  `malloc_generic_request`, `malloc_generic_guarded_request`,
  `find_page_for_size`, `collect_local`, `collect_retired_pages`,
  `abandon_kept_full_pages`, `collect`) take it mutably and are safe. Code
  that consumes a token (the out-of-line generic path takes it by value, so
  the heap still travels in one register) is lent one with
  `HeapToken::reborrow`. The page
  proofs (`ActivePage<'h>`, `AvailablePage<'h>`, `FullPage<'h>`, `LocalPage<'h>`,
  `AllFreePage<'h, S>`, `QueuedPage<'h, K>`) carry the
  lifetime of a borrow of it, so none of those methods compiles while one is
  live. `formal/Rimalloc/Proofs/Lifecycle.lean` (`proofs_survive`) shows that
  rule suffices: an operation on one page keeps every proof of every other
  page. The obligations moved to `HeapToken::new`, minted where the current
  thread's heap is resolved. Internal helpers whose results the borrow checker
  cannot yet tie (a proof returned on one branch while another reuses the
  token) stay `unsafe` with the contract that their caller ties the proof, as
  do the over-aligned paths on `ThreadHeapProbe` (the heap may be the
  uninitialized sentinel there) and `direct_available_page` on the fast path,
  where minting a token would add a load. An abandoned page's `AllFreePage` is
  `'static`: it belongs to no heap.
- Proofs the page-queue invariants imply are derived, not trusted:
  `LocalPage::classify` reads the in-full flag to give an `ActivePage` or a
  `FullPage` (the flag is set exactly for pages in the full queue,
  `in_full_iff`), and `ActivePage::into_queued` / `FullPage::into_queued`
  compute the queue the page is in. `QueuedPage::new_unchecked` is private to
  `page/queues.rs`, whose pushes are the only other source.
- `OwnedAbandonedPage<S>` is an abandoned page whose thread-free owner bit
  the caller holds, and `S` says whether the page is still in its heap's
  abandoned set. `Published` (the default): it is counted, and mapped in its
  arena's abandoned bitmap or linked in its heap's OS-abandoned list where
  that applies; a claim won from another thread's abandoned page starts here.
  `Unpublished`: it is in no abandoned set; a page being abandoned starts
  here, as does one an allocation search took by clearing its arena bit. The
  moves consume the claim: `unpublish` takes a page out, `abandon_to_arena`
  puts one in and gives the claim up. So a page cannot be unlinked from its
  heap's list twice or linked twice, and those operations, with
  `release_claim`, `try_reabandon_to_arena` and the free path's `try_free`,
  `try_reabandon_mapped` and `release_ownership`, are safe. Only an
  unpublished page can be reclaimed or, once every block is free, released:
  `AllFreePage<Abandoned>::release_to_arena` is safe too. Reclaiming stays
  `unsafe`: it gives a page to the calling thread's heap, which the caller
  must be free to change.
- A user pointer is tied to its page once, where its owner hands it in (a
  free, a reallocation, a size query) or where the allocator has just made the
  allocation: `LivePtr<'a>` (`free/validation.rs`) says the pointer is in a
  live allocation of that page which only the caller frees or reallocates for
  `'a`. Locating it gives a `LocatedPtr<'a>` (the allocation's block and the
  pointer's offset into it), whose block is a `LiveBlock<'a>`. Neither
  `LivePtr` nor `LocatedPtr` is `Copy`, so one pointer cannot become two
  frees. The operations that read or mark the allocation's own bytes are safe
  methods of these: the block start, the usable size, the padding checks and
  shrink, unguarding, the free accounting, and the double-free check (on the
  `HeldPage`). The page-side frees (`LocalPage::free_block`,
  `ForeignPage::free_block`) stay `unsafe`: they take the block and the page
  separately, and the block must be one of that page's.
- Fallible state transitions return the original capability on failure.
- Raw compatibility entry points validate or classify input once before
  entering typed internal operations.
- Wrappers used on allocation and free paths must compile away; layout and
  release assembly checks apply when their representation or hot behavior
  changes.

## Enforcement

Compiler assertions in `src/allocator/linearity_tests.rs` verify that ownership
capabilities are not `Copy` or `Clone`. Unit tests cover constructors, layout,
state transitions, and boundary values.

`scripts/check-strict-types.py` is intentionally narrow. It checks only
architectural rules Rust visibility cannot currently express:

- memid union interpretation stays behind `MemId` helpers;
- raw block-link access stays behind free-list helpers;
- packed thread-owner and thread-free bit operations stay behind typed owners;
- pointer-to-atomic casts stay in atomic owner modules;
- unchecked raw page-state construction is private to the allocator subtree;
- metadata pointer wrappers do not implement `Deref`;
- allocator internals do not introduce dynamic dispatch.

The checker has no debt allowlist, per-file caps, wildcard counts, or
documentation snapshot. Rust privacy, rather than the checker, confines raw
page-state construction.

Run:

```sh
scripts/check-strict-types.py
scripts/check-symbols.py
cargo test --lib --all-features
```
