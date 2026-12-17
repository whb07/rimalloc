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
- A heap proof does not prove that a page proof is still valid. Being `Copy`,
  it cannot stop a page proof (`AvailablePage`, `ActivePage`, ...) from being
  held across a call that allocates from, retires, frees or abandons that page.
  Methods that can do so (`alloc_request`, `alloc_generic`, `find_page_for_size`,
  `find_free_page_*`, `collect_local`, `collect_retired_pages`,
  `abandon_kept_full_pages`, the guarded and aligned allocation paths) are
  `unsafe fn` whose contract is that no page proof of the heap is live, and
  `direct_available_page` is `unsafe` because its proof must be consumed before
  any of them runs. Methods that only read the heap, or only create and touch a
  new page (`alloc_page_from_arenas`, `alloc_huge_page`), are safe. Making the
  rest safe needs a non-`Copy` heap token that mutating methods borrow mutably
  and page proofs borrow shared. `formal/Rimalloc/Proofs/Lifecycle.lean`
  states the rule such a token enforces (`proofs_survive`): an operation on
  one page keeps every page proof of every other page, so only operations
  that may act on any page need exclusive access.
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
