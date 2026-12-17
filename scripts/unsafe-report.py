#!/usr/bin/env python3
"""Report where production `unsafe` lives, module by module.

`unsafe` is meant to live only in the trusted kernels listed in `KERNELS`
(docs/unsafe-audit.md); every other module should reach zero and then carry
`#![deny(unsafe_code)]`, which the compiler enforces. This script only
reports: lexical counts are a guide to the remaining work, not a safety
result.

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

# Path prefixes (relative to the repository root) where `unsafe` is expected
# to stay: where a fact enters the system or a proved protocol is encoded.
KERNELS = (
    # Page metadata: the `Page` struct, its field cells and page proofs.
    "src/allocator/page/model.rs",
    "src/allocator/page/cell.rs",
    # Arena metadata, OS memory and the page map.
    "src/allocator/arena/model.rs",
    "src/allocator/arena/metadata.rs",
    "src/allocator/os.rs",
    "src/allocator/os/",
    "src/allocator/page_map.rs",
    "src/pal/",
    # Process and thread initialization, TLS, token minting.
    "src/allocator/init.rs",
    "src/allocator/init/",
    "src/allocator/thread_local.rs",
    # Blocks and free lists, and low-level containers.
    "src/allocator/block.rs",
    "src/allocator/block/",
    "src/allocator/free/padding.rs",
    "src/allocator/page/batch.rs",
    "src/internal/",
    # Entry points: C ABI, the Rust API, platform exports, bench fixtures.
    "src/lib.rs",
    "src/safe/",
    "src/raw/",
    "src/allocator/bench_diagnostics",
    "capi/src/",
)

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
    for source in SOURCES:
        for path in sorted(source.rglob("*.rs")):
            if is_test_file(path):
                continue
            text = path.read_text()
            prod = production_source(text)
            counts = {name: len(p.findall(prod)) for name, p in PATTERNS.items()}
            relative = path.relative_to(ROOT).as_posix()
            rows.append((relative, counts, denies_unsafe(path)))

    totals = {"kernel": dict.fromkeys(PATTERNS, 0), "outside": dict.fromkeys(PATTERNS, 0)}
    for relative, counts, _ in rows:
        side = "kernel" if is_kernel(relative) else "outside"
        for name, n in counts.items():
            totals[side][name] += n

    if not summary:
        print(f"{'module':58} {'fn':>5} {'block':>6} {'impl':>5}  kind")
        for relative, counts, denied in sorted(
            rows, key=lambda r: -(r[1]["fn"] + r[1]["block"])
        ):
            if not any(counts.values()) and not denied:
                continue
            kind = "kernel" if is_kernel(relative) else "deny" if denied else ""
            print(
                f"{relative:58} {counts['fn'] + counts['extern fn']:5d} "
                f"{counts['block']:6d} {counts['impl/trait']:5d}  {kind}"
            )
        print()

    def line(label: str, c: dict) -> str:
        return (
            f"{label:8} unsafe fn {c['fn']:4d} (+{c['extern fn']} extern), "
            f"blocks {c['block']:5d}, impl/trait {c['impl/trait']:3d}"
        )

    every = {k: totals["kernel"][k] + totals["outside"][k] for k in PATTERNS}
    print(line("all", every))
    print(line("kernel", totals["kernel"]))
    print(line("outside", totals["outside"]))
    denied = [r for r, _, d in rows if d]
    zero_outside = [
        r for r, c, d in rows if not is_kernel(r) and not d and not any(c.values())
    ]
    print(f"deny(unsafe_code): {len(denied)} modules; "
          f"{len(zero_outside)} non-kernel modules already at zero without it")
    return 0


if __name__ == "__main__":
    sys.exit(main())
