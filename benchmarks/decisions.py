"""Why the allocator did what it did: explains the counters of a `bench-diagnostics` build
(`src/allocator/bench_diagnostics/mod.rs`), which `heapview.py --decisions` runs a program with."""
from __future__ import annotations

# Each part: a title, the counter that all others in it are shares of, and rows. A row has a text and a
# counter; where the counter is an amount, so that an average says more than a share, also its unit.
PARTS = (
    ("Looking for a page with a free block, when the first page of its size has none", "page_queue_searches", (
        ("pages looked at", "page_queue_candidates_scanned", "for each search"),
        ("used the first page looked at", "page_queue_selected_first"),
        ("used the 2nd to 4th", "page_queue_selected_2_to_4"),
        ("used the 5th to 8th", "page_queue_selected_5_to_8"),
        ("used a later one", "page_queue_selected_9_plus"),
        ("found none and started a new page", "page_queue_fresh_allocations"),
        ("could not add memory to the page", "page_queue_failed_extend"),
        ("found nothing at all and searched again", "page_queue_retries"),
    ), "page_max_candidates, page_full_retain"),
    ("Making blocks of untouched memory available in a page", "free_list_extend_calls", (
        ("blocks added", "free_list_extend_blocks", "each time"),
    ), ""),
    ("Collecting a page's freed blocks", "page_free_collect_calls", (
        ("made blocks available again", "page_free_collect_moved_to_free"),
        ("its own thread had freed none", "page_free_collect_local_empty"),
        ("not needed yet, the page still had free blocks", "page_free_collect_noop_local_blocked"),
        ("in an abandoned page", "page_free_collect_abandoned_no_force"),
        ("in an abandoned page, forced", "page_free_collect_abandoned_force"),
    ), ""),
    ("Taking back lists of blocks that other threads freed", "remote_lists_detached", (
        ("blocks taken back", "remote_list_blocks_scanned", "in each list"),
        ("lists of 1 block", "remote_list_len_1"),
        ("2 to 4 blocks", "remote_list_len_2_to_4"),
        ("5 to 8 blocks", "remote_list_len_5_to_8"),
        ("9 to 16 blocks", "remote_list_len_9_to_16"),
        ("17 to 32 blocks", "remote_list_len_17_to_32"),
        ("33 to 64 blocks", "remote_list_len_33_to_64"),
        ("65 blocks or more", "remote_list_len_65_plus"),
    ), ""),
    ("Freeing blocks in other threads' pages", "remote_list_blocks_scanned", (
        ("contention: another thread freed one in the same page at the same moment", "remote_free_cas_retries"),
    ), ""),
    ("Freeing a block in an abandoned page: may this thread take the page over?", "abandoned_reclaim_attempts", (
        ("taken over", "abandoned_reclaim_success"),
        ("no: it has enough pages of this size", "abandoned_reclaim_fail_queue_limit"),
        ("no: another thread's page, which the options, its NUMA node or its fill rule out", "abandoned_reclaim_fail_reclaim_disabled"),
        ("no: this thread has no heap for it", "abandoned_reclaim_fail_no_theap"),
        ("no: this thread is starting or ending", "abandoned_reclaim_fail_thread_uninit"),
    ), "page_reclaim_on_free, page_max_reclaim, page_cross_thread_max_reclaim"),
    ("Offering an abandoned page to threads that need one", "reabandon_attempts", (
        ("offered", "reabandon_success"),
        ("no: it is mostly full", "reabandon_fail_mostly_used"),
        ("no: it is offered already", "reabandon_fail_already_mapped"),
        ("no: it is not in an arena", "reabandon_fail_non_arena"),
        ("no: its arena refused", "reabandon_fail_arena_reject"),
    ), ""),
    ("Letting go of an abandoned page after freeing into it", "ownership_release_cas_attempts", (
        ("contention: another thread changed it meanwhile", "ownership_release_cas_retries"),
        ("blocks had arrived and were collected first", "ownership_release_nested_collections"),
    ), ""),
    ("Looking for free memory in an arena", "bitmap_find_clear_attempts", (
        ("found", "bitmap_find_clear_success"),
        ("none that is large enough", "bitmap_find_clear_fail"),
    ), ""),
    ("Damaged lists of blocks that other threads freed", "", (
        ("longer than its page", "remote_validation_too_long"),
        ("more blocks than are in use", "remote_validation_exceeds_used"),
        ("leads to another page", "remote_validation_different_page"),
        ("leads to no block", "remote_validation_invalid_link"),
    ), ""),
)
# In `--json` only: parts of the counters above, or of interest to the allocator's own benchmarks.
NOT_SHOWN = {
    "page_queue_success", "page_free_collect_force", "page_free_collect_no_force", "page_free_collect_force_splice",
    "page_free_collect_partly_calls", "page_free_collect_partly_null_head", "page_free_collect_partly_detached",
    "page_free_collect_partly_final_collect", "page_free_collect_local_force", "page_free_collect_local_no_force",
    "local_tail_scan_calls", "local_tail_blocks_scanned", "option_reads_total", "option_reads_page_reclaim_on_free",
    "option_reads_page_max_reclaim", "option_reads_page_cross_thread_max_reclaim", "option_reads_page_max_candidates",
}


def shown() -> set[str]:
    """The counters that `lines` explains."""
    return {name for _, whole, rows, _ in PARTS for name in (whole, *(row[1] for row in rows)) if name}


def lines(counters: dict[str, int]) -> list[str]:
    """What the counters say, without the parts where nothing happened."""
    result = []
    for title, whole, rows, options in PARTS:
        count = counters.get(whole, 0) if whole else 0
        rows = [(text, counters.get(name, 0), unit) for text, name, *unit in rows]
        happened = [row for row in rows if row[1]]
        if not count and not happened:
            continue
        rows = happened or rows  # that nothing went wrong is also worth knowing
        result += ["", f"{title}{f': {count:,} times' if whole else ''}"]
        width = max((len(f"{number:,}") for _, number, _ in rows), default=0)
        for text, number, unit in rows:
            share = "" if not count else f"{number / count:.3g} {unit[0]}" if unit else f"{100 * number / count:.1f}%"
            result.append(f"  {number:>{width},}  {share:>6}  {text}" if not unit else f"  {number:>{width},}  {text}, {share}")
        if options:
            result.append(f"  options: {options}")
    return result
