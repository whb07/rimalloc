#!/usr/bin/env python3
"""Report where production `unsafe` lives, module by module.

`unsafe` is meant to live only at the boundary (`BOUNDARY`: entry points, the
OS and FFI, which cannot lose it) and in the trusted kernels listed in
`KERNELS` (docs/unsafe-audit.md); every other module should reach zero and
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
SOURCES = (ROOT / "src", ROOT / "capi" / "src")

_spec = importlib.util.spec_from_file_location(
    "layer_boundaries", ROOT / "scripts" / "check-layer-boundaries.py"
)
assert _spec is not None and _spec.loader is not None
_layers = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(_layers)
production_source = _layers.production_source

# Path prefixes (relative to the repository root) where `unsafe` cannot go
# away: a fact enters the system from outside it.
BOUNDARY = (
    # OS memory and the platform layer.
    "src/allocator/os.rs",
    "src/allocator/os/",
    "src/pal/",
    # Process and thread initialization, TLS, token minting.
    "src/allocator/init.rs",
    "src/allocator/init/",
    "src/allocator/thread_local.rs",
    # Entry points: C ABI, the Rust API, platform exports, bench fixtures.
    "src/lib.rs",
    "src/safe/",
    "src/raw/",
    "src/allocator/bench_diagnostics",
    "capi/src/",
)

# The allocator's own kernels: where a proved protocol is encoded.
KERNELS = (
    # Page metadata: the `Page` struct, the page proofs and their reads.
    "src/allocator/page/model.rs",
    "src/allocator/page/states.rs",
    "src/allocator/page/access.rs",
    # Page queues: a queue's own fields, the link operations, and the typed
    # moves of a page between queue states.
    "src/allocator/page/queues.rs",
    # Arena metadata and the page map.
    "src/allocator/arena/model.rs",
    "src/allocator/arena/metadata.rs",
    "src/allocator/page_map.rs",
    # Blocks and free lists, and low-level containers.
    "src/allocator/block.rs",
    "src/allocator/block/",
    "src/allocator/free/padding.rs",
    "src/allocator/page/batch.rs",
    "src/internal/",
)

# Capabilities whose unchecked constructors move an obligation to the caller.
CAPABILITIES = (
    "ThreadHeapLocal", "ThreadHeapProbe", "ActivePage", "DetachedPage", "LocalPage", "FullPage",
    "AvailablePage", "AllFreePage", "OwnedAbandonedPage", "QueuedPage", "HeldPage",
    "PageRef", "NormalPageQueue", "FullPageQueue", "LocalNormalQueue", "PageHandle",
    "LivePtr", "LiveBlock", "LocatedPtr", "ValidatedFree",
)  # fmt: skip
MINT = re.compile(
    rf"\b(?:{'|'.join(CAPABILITIES)})(?:::<[^>]*>)?::new_unchecked\(|\bHeapToken::new\("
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


def is_test_file(path: pathlib.Path) -> bool:
    return (
        "tests" in path.name
        or path.name.endswith("_tests.rs")
        or "/tests/" in path.as_posix()
    )


def is_kernel(relative: str) -> bool:
    return relative.startswith(KERNELS)


def side_of(relative: str) -> str:
    if relative.startswith(BOUNDARY):
        return "boundary"
    return "kernel" if is_kernel(relative) else "outside"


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
    for source in SOURCES:
        for path in sorted(source.rglob("*.rs")):
            if is_test_file(path):
                continue
            text = path.read_text()
            prod = production_source(text)
            counts = {name: len(p.findall(prod)) for name, p in PATTERNS.items()}
            relative = path.relative_to(ROOT).as_posix()
            rows.append((relative, counts, denies_unsafe(path)))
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
