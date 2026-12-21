#!/usr/bin/env python3
"""Report where production `unsafe` lives, module by module.

`unsafe` is meant to live only at the boundary (`BOUNDARY`: entry points, the
OS and FFI, which cannot lose it) and in the trusted kernels listed in
`KERNELS`; every other module should reach zero and
then carry `#![deny(unsafe_code)]`, which the compiler enforces. This script
only reports: lexical counts are a guide to the remaining work, not a safety
result. The figures that track what callers still have to promise are the
allocator's own `unsafe fn` count (everything but the boundary), the places a
capability is minted unchecked, the places a raw page handle is read as a held
or live page on the caller's word (`.as_held()`, `.as_live()`), and the places
a capability is turned back into a raw handle (`.ptr().`).

    scripts/unsafe-report.py            per-module table, then totals
    scripts/unsafe-report.py --summary  totals only (for commit messages)
"""

from __future__ import annotations

import importlib.util
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parents[1]

_spec = importlib.util.spec_from_file_location(
    "layer_boundaries", ROOT / "scripts" / "check-layer-boundaries.py"
)
assert _spec is not None and _spec.loader is not None
_layers = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(_layers)
production_files = _layers.production_files

# Path prefixes (relative to the repository root) where `unsafe` cannot go
# away: a fact enters the system from outside it.
BOUNDARY = (
    # OS memory and the platform layer.
    "core/src/allocator/os.rs",
    "core/src/allocator/os/",
    "core/src/allocator/region.rs",
    "core/src/pal/",
    "src/pal/",
    # Process and thread initialization, TLS, token minting.
    "core/src/allocator/init.rs",
    "core/src/allocator/init/",
    "core/src/allocator/thread_local.rs",
    # Entry points: C ABI, the Rust API, platform exports, bench fixtures.
    "core/src/lib.rs",
    "core/src/api.rs",
    "core/src/allocator/bench_diagnostics",
    "src/lib.rs",
    "src/safe/",
    "src/raw/",
    "capi/src/",
)

# The allocator's own kernels: where a proved protocol is encoded.
KERNELS = (
    # Page metadata: the `Page` struct, the page proofs and their reads.
    "core/src/allocator/page/model.rs",
    "core/src/allocator/page/states.rs",
    "core/src/allocator/page/access.rs",
    # Page queues: a queue's own fields, the link operations, and the typed
    # moves of a page between queue states.
    "core/src/allocator/page/queues.rs",
    # Arena metadata and the page map.
    "core/src/allocator/arena/model.rs",
    "core/src/allocator/arena/metadata.rs",
    "core/src/allocator/page_map.rs",
    # Blocks and free lists, and low-level containers.
    "core/src/allocator/block.rs",
    "core/src/allocator/block/",
    "core/src/allocator/free/padding.rs",
    "core/src/allocator/page/batch.rs",
    "core/src/internal/",
)

# Capabilities whose unchecked constructors (`new_unchecked`, any other
# `*_unchecked`, `assume_*`) move an obligation to the caller.
CAPABILITIES = (
    "ThreadHeapLocal", "ThreadHeapProbe", "HeapRef", "OwnedHeap", "MainHeap",
    "ActivePage", "DetachedPage", "LocalPage", "FullPage", "AvailablePage", "AllFreePage",
    "ForeignPage", "AbandonedPage", "AbandonedMappedPage", "DestroyedPage",
    "OwnedAbandonedPage", "QueuedPage", "HeldPage", "PageRef", "PageHandle",
    "NormalPageQueue", "FullPageQueue", "LocalNormalQueue",
    "LivePtr", "LiveBlock", "LocatedPtr", "ValidatedFree", "BlockForFree", "PoppedBlock",
    "FreeBlock",
)  # fmt: skip
MINT = re.compile(
    rf"\b(?:{'|'.join(CAPABILITIES)})(?:::<[^>]*>)?::(?:\w+_unchecked|assume_\w+)\("
    r"|\bHeapToken::new\("
)
RAW_ESCAPE = re.compile(r"\.ptr\(\)\s*\.")
RAW_VIEW = re.compile(r"\.as_(?:held|live)\(\)")

PATTERNS = {
    "fn": re.compile(r"\bunsafe\s+fn\b"),
    "extern fn": re.compile(r"\bunsafe\s+extern\s+\"[^\"]*\"\s+fn\b"),
    "block": re.compile(r"\bunsafe\s*\{"),
    "impl/trait": re.compile(r"\bunsafe\s+(?:impl|trait)\b"),
}
DENY = re.compile(r"#!\[(?:deny|forbid)\([^)]*\bunsafe_code\b")


def side_of(relative: str) -> str:
    if relative.startswith(BOUNDARY):
        return "boundary"
    return "kernel" if relative.startswith(KERNELS) else "outside"


def module_files(path: pathlib.Path) -> list[pathlib.Path]:
    """`path` and the files of its ancestor modules: a lint attribute on a
    parent module covers its children."""
    files = [path]
    directory = path.parent if path.name != "mod.rs" else path.parent.parent
    while directory.name != "src" and directory != directory.parent:
        for parent in (directory / "mod.rs", directory.with_suffix(".rs")):
            if parent.exists() and parent != path:
                files.append(parent)
                break
        directory = directory.parent
    return files


def denies_unsafe(path: pathlib.Path) -> bool:
    return any(DENY.search(f.read_text()) for f in module_files(path))


def main() -> int:
    summary = "--summary" in sys.argv[1:]
    rows = []
    mints = escapes = views = 0
    for relative, prod in production_files(("core/src", "src", "capi/src")):
        counts = {name: len(p.findall(prod)) for name, p in PATTERNS.items()}
        rows.append((relative, counts, denies_unsafe(ROOT / relative)))
        if side_of(relative) != "boundary":
            mints += len(MINT.findall(prod))
            escapes += len(RAW_ESCAPE.findall(prod))
            views += len(RAW_VIEW.findall(prod))

    totals = {side: dict.fromkeys(PATTERNS, 0) for side in ("boundary", "kernel", "outside")}
    for relative, counts, _ in rows:
        for name, n in counts.items():
            totals[side_of(relative)][name] += n

    if not summary:
        print(f"{'module':58} {'fn':>5} {'block':>6} {'impl':>5}  kind")
        for relative, counts, denied in sorted(
            rows, key=lambda r: -(r[1]["fn"] + r[1]["block"])
        ):
            if not any(counts.values()) and not denied:
                continue
            side = side_of(relative)
            kind = side if side != "outside" else "deny" if denied else ""
            print(
                f"{relative:58} {counts['fn'] + counts['extern fn']:5d} "
                f"{counts['block']:6d} {counts['impl/trait']:5d}  {kind}"
            )
        print()

    def line(label: str, c: dict) -> str:
        return (
            f"{label:9} unsafe fn {c['fn']:4d} (+{c['extern fn']} extern), "
            f"blocks {c['block']:5d}, impl/trait {c['impl/trait']:3d}"
        )

    every = {k: sum(totals[side][k] for side in totals) for k in PATTERNS}
    own = {k: totals["kernel"][k] + totals["outside"][k] for k in PATTERNS}
    print(line("all", every))
    print(line("boundary", totals["boundary"]))
    print(line("kernel", totals["kernel"]))
    print(line("outside", totals["outside"]))
    print(line("allocator", own) + "  (kernel + outside)")
    print(
        f"capability mints {mints}, raw page views {views}, "
        f"raw `.ptr().` escapes {escapes}  (allocator)"
    )
    denied = [r for r, _, d in rows if d]
    zero_outside = [
        r for r, c, d in rows if side_of(r) == "outside" and not d and not any(c.values())
    ]
    print(f"deny(unsafe_code): {len(denied)} modules; "
          f"{len(zero_outside)} non-kernel modules already at zero without it")
    return 0


if __name__ == "__main__":
    sys.exit(main())
