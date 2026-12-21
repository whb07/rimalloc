#!/usr/bin/env python3
"""Verify exported ABI attributes stay in classified boundary files."""

from __future__ import annotations

import argparse
import pathlib
import re


ROOT = pathlib.Path(__file__).resolve().parents[1]

EXPORT_FILE_CLASSIFICATION = {
    "capi/src/lib.rs": "c-abi",
    "core/src/pal/arch.rs": "runtime-boundary",
    "core/src/pal/mod.rs": "runtime-boundary",
    "src/pal/backend/hooks.rs": "embedder-hooks",
    "src/pal/tls/elf.rs": "runtime-boundary",
    "src/raw/bench_diagnostics.rs": "benchmark-diagnostics",
    "src/raw/cxx.rs": "malloc-cxx-override",
    "src/raw/libc_unix.rs": "malloc-cxx-override",
    "src/raw/macos_interpose.rs": "runtime-boundary",
    "src/raw/msvc.rs": "malloc-cxx-override",
}

EXPORT_PATTERNS = [
    re.compile(r"unsafe\s*\(\s*no_mangle\s*\)"),
    re.compile(r"unsafe\s*\(\s*export_name\s*="),
    re.compile(r"unsafe\s*\(\s*naked\s*\)"),
    re.compile(r"\bglobal_asm!\s*\("),
    re.compile(r"\bnaked_asm!\s*\("),
]

BUILD_RS_REQUIRED_MARKERS = [
    "RIMALLOC_CAPI_EXPORTS",
    "LINUX_LIBC_EXPORTS",
    "ITANIUM_CXX_EXPORTS",
    "cargo:version_script=",
    "cargo:apple_exports=",
]

REENTRY_PATTERNS = [
    re.compile(r"\b(?:crate|\$crate)::raw::[A-Za-z0-9_]+(?:::[A-Za-z0-9_]+)*\s*\("),
    re.compile(r"\b(?:crate|\$crate)::abi::[A-Za-z0-9_]+(?:::[A-Za-z0-9_]+)*\s*\("),
]


def require(condition: bool, message: str) -> None:
    if not condition:
        raise AssertionError(message)


def source_lines(text: str) -> list[tuple[int, str]]:
    return [
        (line_number, line)
        for line_number, line in enumerate(text.splitlines(), start=1)
        if not line.strip().startswith("//")
    ]


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Verify and optionally list classified exported ABI sites."
    )
    parser.add_argument(
        "--list",
        action="store_true",
        help="print every classified exported ABI attribute or assembly alias site",
    )
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    offenders: list[str] = []
    classified: dict[str, int] = {}
    occurrences: list[tuple[str, int, str, str]] = []
    reentry_offenders: list[str] = []
    for path in sorted(
        [
            *(ROOT / "src").rglob("*.rs"),
            *(ROOT / "core/src").rglob("*.rs"),
            *(ROOT / "capi/src").rglob("*.rs"),
        ]
    ):
        rel = path.relative_to(ROOT).as_posix()
        text = path.read_text()
        if rel.startswith("core/src/"):
            require(
                not EXPORT_PATTERNS[0].search(text),
                f"rimalloc-core must contain zero #[no_mangle] symbols: {rel}",
            )
        if not any(pattern.search(text) for pattern in EXPORT_PATTERNS):
            classification = None
        else:
            classification = EXPORT_FILE_CLASSIFICATION.get(rel)
            if classification is None:
                offenders.append(rel)
            else:
                classified[classification] = classified.get(classification, 0) + 1
                for line_number, line in source_lines(text):
                    if any(pattern.search(line) for pattern in EXPORT_PATTERNS):
                        occurrences.append((rel, line_number, classification, line.strip()))

        if not rel.startswith("src/raw/"):
            for line_number, line in source_lines(text):
                if any(pattern.search(line) for pattern in REENTRY_PATTERNS):
                    reentry_offenders.append(f"{rel}:{line_number}: {line.strip()}")

    require(
        not offenders,
        "export ABI attributes outside classified boundary files: " + ", ".join(offenders),
    )
    require(
        not reentry_offenders,
        "internal source re-enters raw/ABI functions:\n"
        + "\n".join(reentry_offenders),
    )

    build_rs = (ROOT / "build.rs").read_text()
    for marker in BUILD_RS_REQUIRED_MARKERS:
        require(
            marker in build_rs,
            f"build.rs missing strict cdylib export table marker {marker}",
        )

    if args.list:
        for rel, line_number, classification, line in occurrences:
            print(f"{rel}:{line_number}: {classification}: {line}")

    summary = ", ".join(f"{name}={count}" for name, count in sorted(classified.items()))
    print(
        "ok: FFI/export boundary attributes limited to "
        f"{len(EXPORT_FILE_CLASSIFICATION)} classified files ({summary}); "
        f"{len(occurrences)} export sites checked"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
