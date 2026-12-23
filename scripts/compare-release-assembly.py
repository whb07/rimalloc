#!/usr/bin/env python3
"""Compare two builds of the library function by function.

    scripts/compare-release-assembly.py BASE_LIB HEAD_LIB [NAME_REGEX]
    scripts/compare-release-assembly.py --hot NAME_REGEX BASE_LIB HEAD_LIB

Each function is reported as identical, changed (with instruction counts),
renamed with an identical body, or present on one side only. Rust hash
suffixes, branch targets and static-data offsets are normalized and the
padding after a function is dropped, so a function that only moved does not
count as changed. With `--hot`, the whole library is reported, then the
functions NAME_REGEX selects on their own; the exit status is 3 if any of those
changed.

`scripts/check-hot-path-assembly.py` gates the hot entry points; this is the
wider report a refactor quotes to show what else moved. Build the two
libraries with `scripts/capture-release-assembly.sh` (set
`MIMALLOC_ASM_OUT_DIR`, and build the base from its own checkout).
"""

from __future__ import annotations

import os
import re
import subprocess
import sys

OBJDUMP = os.environ.get("MIMALLOC_OBJDUMP", "objdump")
HEADER = re.compile(r"^[0-9a-f]+ <(.+)>:$")
ADDRESS = re.compile(r"^[0-9a-f]+:\s*")
RUST_HASH = re.compile(r"17h[0-9a-f]{16}E")
# An `adrp` page address is completed by the low 12 bits in the next use of
# that register; both halves move with the layout.
PAGE_USE = re.compile(
    r"(add|ldr|ldrb|ldrh|str|strb|strh|ldp|stp|ldrsw) ([^#]*?)\[?(\w+)(?:, )?#(0x[0-9a-f]+|\d+)\]?"
)
# What the linker puts between functions to align the next one.
PADDING = re.compile(r"^(udf #0x0|int3|(cs |data16 )*nop\w*( .*)?)$")


def functions(library: str) -> dict[str, list[str]]:
    """Normalized instructions of every function in `library`, by name."""
    listing = subprocess.run(
        [OBJDUMP, "-d", "--no-show-raw-insn", library],
        capture_output=True,
        text=True,
        check=True,
    ).stdout
    result: dict[str, list[str]] = {}
    current: list[str] | None = None
    page_registers: set[str] = set()
    for raw in listing.splitlines():
        line = raw.strip()
        header = HEADER.match(line)
        if header:
            current = result.setdefault(RUST_HASH.sub("", header.group(1)), [])
            page_registers.clear()
            continue
        if current is None or not ADDRESS.match(line):
            continue
        ins = ADDRESS.sub("", line)
        # GNU objdump prints these addresses without the `0x` of LLVM's.
        ins = re.sub(r"\b(0x)?[0-9a-f]+ <[^>]*>", "ADDR <sym>", ins)
        ins = re.sub(r"<[^>]*>", "<sym>", ins)
        ins = RUST_HASH.sub("", ins)
        ins = re.sub(r"\b0x[0-9a-f]{4,}\b", "ADDR", ins)
        ins = re.sub(r"\s+", " ", ins)
        adrp = re.match(r"adrp (\w+),", ins)
        if adrp:
            page_registers.add(adrp.group(1))
        else:
            use = PAGE_USE.match(ins)
            if use and use.group(3) in page_registers:
                ins = ins.replace("#" + use.group(4), "#PAGEOFF")
                page_registers.discard(use.group(3))
        current.append(ins)
    for body in result.values():
        while body and PADDING.match(body[-1]):
            body.pop()
    return result


def demangle(name: str) -> str:
    """Readable path of a Rust legacy-mangled symbol whose hash was removed."""
    match = re.match(r"_*ZN(.*)", name)
    if not match:
        return name
    rest, parts = match.group(1), []
    while (length := re.match(r"\d+", rest)) is not None:
        start = length.end()
        end = start + int(length.group())
        parts.append(rest[start:end])
        rest = rest[end:]
    path = "::".join(parts)
    for escaped, plain in (("$LT$", "<"), ("$GT$", ">"), ("$u20$", " "), ("..", "::")):
        path = path.replace(escaped, plain)
    return path.replace("::_<", "::<") or name


def report(base: dict[str, list[str]], head: dict[str, list[str]], name_filter) -> bool:
    """Print how the functions `name_filter` selects changed; whether none did."""
    same, changed = 0, []
    only_base: dict[str, list[str]] = {}
    only_head: dict[str, list[str]] = {}
    for name in sorted(set(base) | set(head)):
        if name_filter and not name_filter.search(demangle(name)):
            continue
        b, h = base.get(name), head.get(name)
        if b is None:
            only_head[name] = h or []
        elif h is None:
            only_base[name] = b
        elif b == h:
            same += 1
        else:
            changed.append((name, len(b), len(h)))

    # A function whose symbol changed but whose body did not.
    renamed = []
    for old, body in list(only_base.items()):
        new = next((n for n, other in only_head.items() if other == body), None)
        if new is not None:
            renamed.append((old, new, len(body)))
            del only_base[old], only_head[new]

    total_base = sum(len(v) for v in base.values())
    total_head = sum(len(v) for v in head.values())
    print(
        f"total instructions: base {total_base}, head {total_head} "
        f"({total_head - total_base:+d})"
    )
    print(
        f"functions: identical {same}, renamed {len(renamed)}, changed {len(changed)}, "
        f"only base {len(only_base)}, only head {len(only_head)}"
    )
    if changed:
        print("\nchanged (base -> head instructions):")
        for name, nb, nh in sorted(changed, key=lambda c: c[2] - c[1]):
            print(f"  {nb:5d} -> {nh:5d} ({nh - nb:+4d})  {demangle(name)[:150]}")
    if renamed:
        print("\nrenamed, identical body:")
        for old, new, n in renamed:
            print(f"  {n:5d}  {demangle(old)[:150]}\n      -> {demangle(new)[:150]}")
    for title, side in (("only in base", only_base), ("only in head", only_head)):
        if side:
            print(f"\n{title}:")
            for name, body in side.items():
                print(f"  {len(body):5d}  {demangle(name)[:150]}")
    return not (changed or only_base or only_head)


def main() -> int:
    args = sys.argv[1:]
    hot = None
    if args[:1] == ["--hot"] and len(args) >= 2:
        hot = re.compile(args[1])
        args = args[2:]
    if len(args) not in (2, 3) or (hot and len(args) != 2):
        print(__doc__, file=sys.stderr)
        return 2
    base, head = functions(args[0]), functions(args[1])
    report(base, head, re.compile(args[2]) if len(args) == 3 else None)
    if hot:
        print("--- hot path")
        if not report(base, head, hot):
            return 3
    return 0

if __name__ == "__main__":
    sys.exit(main())
