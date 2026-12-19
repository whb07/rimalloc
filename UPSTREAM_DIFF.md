# Differences From Upstream mimalloc 3.3.2

This crate preserves the allocator behavior and C-facing layouts of vendored
mimalloc 3.3.2 while translating the implementation to Rust. The vendored C
allocator remains the differential and benchmark oracle; it is not linked into
the Rust allocator artifact.

Current intentional differences are:

- a minimalist 5-type safe Rust facade (`Rimalloc`, `Heap`, `Stats`, `Config`,
  `AllocError`) with zero unmangled exports in the default `rlib`, plus a
  separate sealed 14-symbol C/interposition crate (`rimalloc-capi`);
- crate-private semantic types colocated with their owning `src/allocator/`
  domains (`scalar`, `ptr`, `memid`, `layout`, `page/{model,queues,states}`,
  `block`, `arena/model`) around the translated C-compatible representation;
- opt-in C ABI/interposition build modes instead of unconditional symbol
  override in normal Rust-library builds;
- benchmark-only relaxed diagnostic counters and evidence probes, which do not
  participate in ordinary allocator behavior;
- repository release gates for Rust/C differential traces, layout and symbol
  parity, strict-type source shape, artifact-specific performance, and resource
  evidence.

Any intentional behavioral divergence from vendored C mimalloc 3.3.2 must be
added here with its compatibility and benchmark evidence.

## Documented divergences

### C++ `mi_new*` allocation failure aborts from Rust (C compiled as C++: throws `std::bad_alloc`)

`mi_new`, `mi_new_n`, `mi_heap_alloc_new`, and `mi_heap_alloc_new_n` run
installed `std::new_handler` callbacks, but abort on unrecoverable OOM instead
of throwing `std::bad_alloc` across an `extern "C"` Rust boundary. Global C++ `operator new`/`delete` overrides are implemented in the C++ shim
(`src/cxx_new_shim.cpp`) and throw `std::bad_alloc` like upstream C mimalloc
(verified by `scripts/check-release-cxx-artifacts.py`).

### Full pages wait at the end of their queue (C mimalloc: where they are)

Adopted 2026-12-18 by owner decision; replaces experiment X16, which set the
default of `page_full_retain` to 0. The default is C's again, 2, but used
differently. When a page-queue search meets a small-block page with no free
block, C leaves the first two such pages where they are, so every later search
walks past them again (65% of the pages examined on `larsonN-sized` yielded
nothing), and moves the rest to the full queue, which abandons them once other
threads exist. Rust moves such a page to the end of its queue instead, keeping
at most `page_full_retain` full pages waiting there; past that, the one that
filled first is abandoned (the one least likely to get blocks back from its
owner soon), and the walk stops at the first page it moved. A waiting page
stays where it is, and a search that already has a candidate stops at one that
no other thread has freed into instead of collecting it again (a page's free
list is extended a few blocks at a time, so searches come every few
allocations). X16's 0 avoided
C's repeated walks but abandoned every full page at once: on `rptestN` pages
were abandoned and reclaimed 4.4 times as often as in C (uprobe counts:
645,294 against 134,212 for the same work).

Evidence, upstream mimalloc-bench `bench.sh`, 21 tests, 3 processes per
allocator, against X16's default: geomean -2.3% (Google Axion), -1.6% (AMD
Ryzen 9 5950X), -1.9% and -1.9% (two Intel Xeon VMs); `larsonN` -13% to -18%
on Axion and -8% on the Ryzen, `rptestN` -8% to -9% on Axion, `alloc-testN`
-11% on the Ryzen; one test slower beyond noise (`sh8benchN` +4.3% on Axion).
Peak RSS stays within a point of X16's geomean (35% to 37% below C);
`larsonN` on Axion uses about 8 points more. Without the cap, pages
accumulated at the queue's end: `rptestN` used 29% more memory than C on Axion
and `glibc-thread` lost 1-2% to the extra pages its frees touched. Evicting
the newest full page instead of the oldest was slower on three Ryzen tests.

Compatibility: `RIMALLOC_PAGE_FULL_RETAIN=0` restores X16's behaviour (no page
waits); `-1` keeps full pages in the full queue and never abandons them, as in
C.

### Owner frees are reused first (C: after the page's free list runs dry)

Adopted 2026-10-14 by owner decision (experiment X26). C pushes
a block freed by its page's owner onto `local_free`, which is reused only once
the page's `free` list is empty; Rust pushes it onto `free`, so the next
allocation of that size reuses the still-cached block, as jemalloc and
tcmalloc do. `free_is_zero` is cleared on that push so `calloc` keeps zeroing.

C relies on `free` running dry to send allocation through the generic path,
which runs the periodic maintenance. With LIFO reuse, a thread whose size
classes churn without a page filling or emptying never reaches that path. For
such a thread: deferred-free callbacks (`mi_register_deferred_free`) are not
called (C: 1,047 calls over 20M malloc/free pairs of one size with 64 live
blocks; Rust: none), at most one retired page per size class waits to be freed,
pending arena purges wait for the next page free, abandon or collection by any
thread, and remote frees into its pages are collected when a page runs dry.
Callbacks still run whenever allocation reaches the generic path. Keeping C's
cadence while a callback is registered was measured and declined: the check on
every `free` cost about 2.5% on `sh8benchN`.

Evidence on the EPYC 4245P host: 21-scenario native held-out geomean -0.79%
(`glibc-thread` -8.9%, `larsonN-sized` -3.1%, `sh6benchN` -1.9%, `larsonN`
-1.5%, `rptestN` -1.3%), measured with the callback check, which only adds
cost. TechEmpower plaintext +1.1% over 6 interleaved rounds; Nginx (18 cases)
+0.6% throughput geomean.

Compatibility: allocation order for a size class differs from C after owner
frees (a debug-build wrong-thread allocation is caught only on the generic path,
which C reaches and Rust, with a free block available, does not).

### Transparent huge pages are requested only for large heaps (C: for every arena)

Adopted 2026-10-15 by owner decision (experiment X29). C
asks for transparent huge pages (`MADV_HUGEPAGE`) on every arena it reserves
when `allow_thp` is enabled (the default). On a host in `madvise` THP mode every
2 MiB region the process touches then becomes resident, and because arenas
start each thread's search in a different chunk, a small multi-threaded
process holds several mostly empty huge pages. Rust reserves arenas without the
request and makes it, once, the first time the arenas have handed out 32 MiB
of pages: then every arena and every later reservation asks for huge pages, and
what the arenas already hold is collapsed into them (`MADV_COLLAPSE`, Linux 6.1
and later; best effort, `errno` unchanged). `allow_thp=0` still disables huge
pages entirely.

Evidence on the EPYC 4245P host (THP `madvise`): the TechEmpower axum server
drops from 17.9 to 5.9 MiB PSS (json), 17.8 to 5.8 (plaintext) and 20.7 to 7.7
(fortunes), below jemalloc (10.9 to 11.1 MiB), with throughput +0.1%, +3.5% and
+0.1%; Nginx worker PSS drops 20.2 to 14.9 MiB (`download-4096`), 24.4 to 16.8
(`proxy-16384-on`) and 32.4 to 25.1 (`headers`) at equal throughput. Large
heaps keep C's huge-page coverage (`larsonN` 76 of 82 MiB) and speed; a process
whose heap stays below 32 MiB uses base pages, as glibc, jemalloc and tcmalloc
do by default, which costs `malloc-large-old` (a single 2 MiB buffer written in
full 5000 times) 11 to 13% in short runs while its steady state is unchanged.

Compatibility: an arena reserved by another thread at the moment the request is
armed may miss it and run without huge pages.

### A free from another thread adopts an abandoned page only when the mode allows it (C 3.3.2: also into an empty queue)

Fixed 2026-12-18. When a thread frees a block into an abandoned page, C's
`mi_abandoned_page_try_reclaim` starts from `long max_reclaim = 0` and keeps
that value whenever the page came from another thread and cross-thread reclaim
is not allowed, or the page fails its checks (mostly used, threadpool, arena).
The test that follows, `count <= max_reclaim`, then passes whenever the freeing
thread holds no page of that size, so the page is adopted anyway: under the
default `page_reclaim_on_free` 0, documented as "only reclaim into the
originating theap", and past every check that the cross-thread branch applies.
Rust refuses there instead; the page stays abandoned until a thread that
allocates its size takes it (`try_find_abandoned_page`). The originating
thread's reclaim and the cross-thread branch are unchanged.

Evidence: a thread with no page of a size used to adopt another thread's
abandoned page on free, with mode 0 and with mode 1 for a mostly used page
(`cross_thread_free_does_not_adopt_an_abandoned_page_into_an_empty_queue`).
Upstream mimalloc-bench on Google Axion, 15 processes each, geomean -0.64%
[-1.10, +0.27] over 8 tests, `xmalloc-testN` -2.1%; within noise on two Intel
Xeon VMs.

### The main thread's heap is initialized (C 3.3.2: never)

Fixed 2026-10-15 by owner decision (experiment X30). C declares
the main thread's statically allocated theap with `MI_MEMID_STATIC`, and
`mi_theap_main_init` runs its one-time initialization only while the memid is
not static, so it never runs. The main thread then ignores the options read by
`_mi_theap_options_init` (it keeps `page_full_retain` 2 and abandonment
enabled whatever `MIMALLOC_PAGE_FULL_RETAIN` says, and therefore never received
X16's default of 0) and its theap cookie stays 0; its random state is
still reseeded by process initialization. Rust starts the static with an empty
memid, so the initialization runs once and marks it static. This changes the
main thread's behavior only where options or the cookie matter: Nginx workers,
Redis and other single-threaded programs now use the configured
`page_full_retain`. Evidence: native screen +0.27% geomean (all within
+/-1.4%), Nginx throughput +0.5% to +1.0% at equal PSS.

### The main thread can be released and re-initialized (C 3.3.2: null dereference)

Fixed 2026-12-12. C hands the statically allocated main thread heap to any
thread whose id equals `tld_main.thread_id`. `mi_thread_done` on that thread
detaches the heap (`_mi_theap_free` clears its `heap` and `tld`) but the id
still matches, so its next allocation is handed the detached static heap and
dereferences null; so is a later thread that the platform gives the same id
(a reused Windows TEB, or a reused context on the no-OS backend). Rust hands
the static heap out only while it is still attached: it serves one thread
lifetime, and afterwards that thread gets a heap from the ordinary path, like
every other thread. The second `mi_thread_done` in a row, which failed an
internal assertion in debug builds of both, is ignored as documented.

Compatibility: a main thread that calls `mi_thread_done` and allocates again
counts as a second thread for the single-thread optimization below.

### Full pages stay with their owner while only one thread uses the allocator (C: always abandoned)

Adopted 2026-10-15 by owner decision (experiment X31). C
abandons a page as soon as it moves to the full queue, so that other threads
freeing into it can reclaim it; when the owner frees into it instead, the owner
reclaims it, which costs a thread-free CAS, an owner CAS, list collection and a
queue push for every page that fills and empties again. Until a thread other
than the main thread initializes its allocator state, no other thread exists to
reclaim anything, so Rust moves such pages to the owner's full queue without
abandoning them (as C does for heaps that cannot abandon), and the owner's next
free returns the page with a queue move. The first non-main thread sets a
process-wide flag for good; afterwards pages are abandoned as in C, and the
generic path's periodic maintenance abandons the pages kept before (C asserts
that only non-abandoning heaps have full-queue pages; that assertion is dropped).

Evidence: Redis SET (single-threaded server) +4.6% interleaved against master,
1.747M against tcmalloc's 1.754M requests/s in the application suite (Redis
-2.6% and RocksDB -4.7% time against tcmalloc, -4.9% and -0.4% against C);
native screen +0.15% (no scenario outside noise), Nginx +0.2% to +1.4% at equal
memory. Multi-threaded processes behave as before (X21's `xmalloc-testN`
regression came from never abandoning in a multi-threaded process).

### Explicit thread teardown clears the destructor association

Fixed 2026-10-22 (experiment X40). Both C 3.3.2 and the prior Rust
translation reset the default heap to the empty sentinel during `mi_thread_done`
but leave the pthread destructor's old heap pointer registered. The metadata can
then be reused by another thread before the exiting thread's destructor reads
it. Rust now clears the primitive destructor association before releasing any
thread-heap metadata. Later initialization registers the new live heap normally.

The sustained release TSan probe reproduced this boundary in three runs of each
library; the fixed Rust probe passed ten runs. A diagnostic copy of C with the
same association clear also passed. A deterministic pthread-key regression and
a maintained concurrent lifecycle test cover the defect. No lock or atomic
ordering changed, and normalized native allocation/free assembly is unchanged.

### Blocks that are a multiple of the OS page size start on an OS page (C: only guarded builds, otherwise 4 KiB)

Fixed 2026-12-12. C places the first block of a page on an OS-page boundary
only in guarded builds and only for blocks larger than one OS page; any other
block size that is a multiple of 4 KiB starts 4 KiB into the page. On a host
with 16 KiB pages that leaves 16 KiB-multiple blocks 4 KiB-aligned. When the OS
page size is at most `MI_PAGE_ALIGN / 4` (16 KiB), Rust starts every block size
that is a multiple of the OS page size on an OS page, in every build, sizes
singleton pages from that same start, and treats OS-page alignment of such
sizes as natural in `mi_malloc_is_naturally_aligned`. Larger OS page sizes keep
C's rules, including the guarded one, which the translation previously lacked.

Compatibility: nothing changes on 4 KiB hosts, where C's 4 KiB rule already
gives this layout. On 16 KiB hosts the first such block moves from 4 KiB to
16 KiB into its page, page-aligned requests of page-multiple sizes are no
longer over-allocated, and guard pages of guarded blocks fall on page
boundaries. Covered by `prop_aligned_alloc_and_posix_memalign_contracts` and
`prop_guarded_usable_size_and_realloc_safety`. No benchmark was run.

### Large OS pages are reported unavailable outside Linux and Android (C: 2 MiB on every Unix)

Fixed 2026-12-12. C sets `large_page_size` to 2 MiB on every Unix target. This
crate requests large pages only through `MAP_HUGETLB`, on Linux and Android, so
elsewhere the value promised something no allocation could deliver. It is now 0
there: `_mi_os_large_page_size()` falls back to the OS page size,
`_mi_os_canuse_large_page` is false, and large OS allocations are no longer
aligned to 2 MiB. Linux and Android are unchanged. No benchmark was run.

### Guarded blocks never count their guard page as usable (C: only with padding)

Fixed 2026-12-12. Without `MI_PADDING` (a release build with `MI_GUARDED` but
neither debug nor secure mode), C's `mi_page_usable_size_of` ignores its
`is_guarded` argument, so `mi_usable_size` of a guarded block includes the
protected guard page and `mi_realloc` may copy from it. Rust subtracts the guard
page in every build. Builds with padding are unchanged. The case is exercised
by `guarded_usable_size_excludes_guard_page_and_realloc_succeeds` and
`prop_guarded_usable_size_and_realloc_safety` when run as
`cargo test --release --features guarded`.

### Thread-heap teardown does not block on the second list lock (C: claims the heap, then blocks)

Fixed 2026-12-12. A thread heap is on its heap's list and its thread's list.
Thread exit holds the thread's lock and needs the heap's; heap deletion holds
the heap's and needs the thread's. C claims the thread heap by clearing its
heap pointer and then blocks on the other lock. Rust try-locks the other lock
before claiming and reports failure, and both callers, which already retried
after releasing their own lock, retry. The outcome is the same and no thread
waits for one list lock while holding the other; `heaps_delete_wait` counts the
additional retries. Covered by
`concurrent_heap_destroy_and_thread_exit_no_deadlock` and
`prop_concurrent_heap_default_switching_and_destroy_no_deadlock`.

### A declined abandoned-page claim restores the chunkmap bit (C: only the chunk bit)

Fixed 2026-12-12. `mi_bitmap_try_find_and_claim` clears a bit, offers it to the
claim callback, and sets it again when the callback declines. C sets only the
chunk bit. A concurrent scan that found the chunk empty in between may have
cleared its chunkmap bit, after which the restored bit is invisible to later
scans and the abandoned page is not found for reclaim. Rust restores through
`mi_bitmap_set`, which also sets the chunkmap bit. Covered by
`prop_try_find_and_claim_visit_keeps_chunkmap_consistent`.

### OS memory configuration is initialized on first use (C: at process initialization)

Fixed 2026-12-12. In C, a query that runs before `_mi_os_init` sees the static
defaults, including a 4 KiB page size. In Rust the first read of the
configuration runs the one-time initialization, so `mi_good_size`, `mi_valloc`
and `mi_pvalloc` use the host's page size however early they are called. Each
configuration read costs one atomic load.

### A thread in a subprocess without a main heap can exit (C: reads the missing heap)

Fixed 2026-12-12. `_mi_thread_done` lowers the thread count on the main heap of
the thread's subprocess, and a subprocess created by `mi_subproc_new` has none.
Rust lowers it on the heap of the exiting thread heap instead, which is where
thread initialization raised it. `mi_heap_main()` on such a thread still aborts in debug builds as in C.
Covered by `thread_in_custom_subprocess_exits_cleanly`.

### macOS interposition closes the allocator from the zone's fork hooks (C: the hooks do nothing)

Fixed 2026-12-12. C's zone leaves `force_lock` and `force_unlock` empty. This
crate quiesces its locks around `fork` (see `docs/ffi-linking.md`), and under
macOS interposition it does so from `force_lock`, `force_unlock` and
`reinit_lock` rather than from `pthread_atfork` handlers. The interposition
consumer in `tests/macos/interpose.c` forks while other threads allocate.

### `arena_purge_mult` option removed (C 3.3.2: defaults to 1, multiplies `purge_delay`)

Adopted 2026-12-18. Upstream mimalloc keeps `arena_purge_mult` (default `1` in
3.3.2) as a v2 holdover from when segments and arenas had separate purge delays.
Because this crate purges only arenas (and direct OS allocations directly),
`purge_delay` is the single canonical purge-delay control; `arena_purge_mult`
and its `MIMALLOC_ARENA_PURGE_MULT` environment variable are removed. Changing
`purge_delay` downwards or to `0` (`Immediate`) also tightens already-scheduled
arena purge deadlines so previously queued slices drain without requiring a
forced `collect(true)`.

### `RIMALLOC_*` environment prefix, strict option parsing, and `rimalloc:` diagnostics (C 3.3.2: `MIMALLOC_*` prefix, permissive numeric parser)

Adopted 2026-12-18. Environment options read `RIMALLOC_<NAME>` exclusively
(no `MIMALLOC_*` fallback or legacy aliases). Option values are validated
according to each option's `OptionKind` (`Bool`, `Signed`, `Unsigned`, `Bytes`,
or `Enum`) rather than accepting boolean words for numeric options or malformed
size suffixes; size options are stored internally in bytes, `destroy_on_exit` is
a boolean (`0`/`1`, see below), and diagnostic messages use the `rimalloc:`
prefix.

### `destroy_on_exit` is `0`/`1` only (C 3.3.2: `> 1` skips the automatic teardown)

Adopted 2026-12-18. In C, `destroy_on_exit` above 1 makes the exit hook
(`_mi_auto_process_done`) return without running `mi_process_done`, so that an
embedder can call `mi_process_done` itself at a time it chooses. rimalloc has
no explicit teardown entry point (none in the C API or `Config`), so the mode
could only ever switch exit teardown off: no exit statistics, thread-state
cleanup or heap destruction. It is removed. `RIMALLOC_DESTROY_ON_EXIT=2` (or
any value other than `0`/`1`) is an invalid value, reported under `show_errors`
or `verbose`, and keeps the default `0`: teardown runs at exit, and heaps are
not destroyed.
