#!/usr/bin/env python3
"""Keep the release allocation and free entry points frameless on their fast paths.

The fast paths end in the first `ret` of each entry point (or in a tail call,
for one that never returns itself). A stack frame set up before that point is
paid by every call. It appears when a slow path is inlined into the entry
point, or when a slow path that used to be tail-called is called and returned
from instead; neither changes any result, so only the machine code shows it.

Checks the artifact `scripts/capture-release-assembly.sh` builds for the host.
"""

from __future__ import annotations

import os
import pathlib
import platform
import re
import subprocess

ROOT = pathlib.Path(__file__).resolve().parents[1]
ASM_DIR = ROOT / os.environ.get("MIMALLOC_ASM_OUT_DIR", "target/strict-type-assembly")

# Instruction ceilings, about 1.3 times the larger of the aarch64 and x86_64
# counts when they were set: a backstop for code growth that stays frameless.
ENTRY_POINTS = {
    "rimalloc_alloc": 60,
    "rimalloc_zalloc": 74,
    "rimalloc_free": 4,
    "route_free": 84,
}

# Frames that are there today, by (system, machine); each entry fails once its
# frame is gone, so the table shrinks. On aarch64 Linux the remote-free CAS is
# an out-of-line `__aarch64_cas8_acq_rel` call, which gives `route_free` a
# frame at entry.
KNOWN_FRAMES = {("Linux", "aarch64"): {"route_free"}}

INSTRUCTION = re.compile(r"^\s*[0-9a-f]+:")
# What the linker and assembler put between functions.
PADDING = re.compile(r"^(?:int3|nop\w*|cs nopw|data16)\b")
# x86_64 in either syntax (`rsp`, `%rsp`, `push`, `pop`) and aarch64 (`sp`).
STACK_USE = re.compile(r"\b(?:rsp|sp)\b|^(?:push|pop)")
RETURNS = {"ret", "retq"}


def instructions(listing: str) -> list[str]:
    """Mnemonic and operands of each instruction in an `objdump -d` listing."""
    found = []
    for line in listing.splitlines():
        if not INSTRUCTION.match(line):
            continue
        fields = line.split("\t")
        # GNU objdump separates the address from the bytes with a tab; LLVM
        # prints them in one field. A line of bytes alone continues the last.
        text = " ".join(fields[2 if fields[0].rstrip().endswith(":") else 1 :]).strip()
        if text:
            found.append(text)
    while found and PADDING.match(found[-1]):
        found.pop()
    return found


def fast_path_stack_use(code: list[str]) -> str | None:
    """The first stack instruction at or before the first return, if any."""
    for text in code:
        if STACK_USE.search(text):
            return text
        if text.split()[0] in RETURNS:
            return None
    return None


def self_test() -> None:
    llvm = (
        "    10bc: f100083f     \tcmp\tx1, #0x2\n"
        "    10c0: f9000001     \tstr\tx1, [x0]\n"
        "    10c4: d65f03c0     \tret\n"
        "    10c8: a9bf7bfd     \tstp\tx29, x30, [sp, #-0x10]!\n"
    )
    gnu = (
        "   0:\t48 83 ec 18          \tsub    $0x18,%rsp\n"
        "   4:\t48 8b 07             \tmov    (%rdi),%rax\n"
        "   7:\t00 00 00 \n"
        "   a:\tc3                   \tret\n"
        "   b:\tcc                   \tint3\n"
    )
    if (
        fast_path_stack_use(instructions(llvm)) is not None
        or len(instructions(gnu)) != 3
        or fast_path_stack_use(instructions(gnu)) != "sub    $0x18,%rsp"
    ):
        raise AssertionError("fast-path stack-frame detector regressed on synthetic listings")


def main() -> int:
    self_test()
    subprocess.run([ROOT / "scripts" / "capture-release-assembly.sh"], check=True, cwd=ROOT)

    known_frames = KNOWN_FRAMES.get((platform.system(), platform.machine()), set())
    failures = []
    for symbol, ceiling in ENTRY_POINTS.items():
        code = instructions((ASM_DIR / f"{symbol}.asm").read_text())
        if not code:
            failures.append(f"{symbol}: no instructions captured")
            continue
        stack_use = fast_path_stack_use(code)
        if stack_use and symbol not in known_frames:
            failures.append(f"{symbol}: stack frame on the fast path (`{stack_use}`)")
        if not stack_use and symbol in known_frames:
            failures.append(f"{symbol}: its known frame is gone; remove it from KNOWN_FRAMES")
        if len(code) > ceiling:
            failures.append(f"{symbol}: {len(code)} instructions exceed the ceiling of {ceiling}")
    if failures:
        raise AssertionError("hot-path assembly check failed:\n  " + "\n  ".join(failures))
    print(
        f"ok: {len(ENTRY_POINTS) - len(known_frames)} release entry points keep a frameless"
        f" fast path ({len(known_frames)} known frame(s))"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
