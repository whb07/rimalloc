#!/usr/bin/env python3
"""Keep Stage 2 compatibility decisions inside allocator policy modules."""

from __future__ import annotations

import pathlib
import re


ROOT = pathlib.Path(__file__).resolve().parents[1]
POLICY_ROOT = ROOT / "src" / "allocator" / "policy"
# Raw option reads are private to the options module, whose typed readers
# (`options/typed.rs`) decode these options through the policy formulas.
OPTIONS_ROOT = ROOT / "src" / "allocator" / "options"
SCOPED_OPTIONS = (
    "GenericCollect",
    "PageReclaimOnFree",
    "PageFullRetain",
    "PageMaxCandidates",
    "PageMaxReclaim",
    "PageCrossThreadMaxReclaim",
)
# The `OptionId::` path is optional so a glob import (`use OptionId::*`) and a
# bare variant name cannot slip a scoped read past the check.
OPTION_READ_RE = re.compile(
    r"\b(?:OptionId::)?(?:"
    + "|".join(SCOPED_OPTIONS)
    + r")\s*\.\s*(?:get_fast|get|get_clamp|get_size|is_enabled)\s*\(",
    re.DOTALL,
)
OLD_CONSTANT_RE = re.compile(r"\b(?:MI_MAX_EXTEND_SIZE|MI_MIN_EXTEND|MI_RETIRE_CYCLES)\b")


def check_self_test() -> None:
    for sample in (
        "let x = OptionId::PageFullRetain.get();",
        "let y = PageMaxCandidates.get_fast();",
        "let z = OptionId::PageReclaimOnFree.is_enabled();",
    ):
        assert OPTION_READ_RE.search(sample), f"policy boundary regex missed synthetic violation: {sample}"
    assert not OPTION_READ_RE.search("let x = OptionId::Verbose.is_enabled();")


def main() -> int:
    check_self_test()
    failures: list[str] = []
    for path in sorted((ROOT / "src" / "allocator").rglob("*.rs")):
        if path.is_relative_to(POLICY_ROOT) or path.is_relative_to(OPTIONS_ROOT):
            continue
        text = path.read_text(encoding="utf-8")
        if match := OPTION_READ_RE.search(text):
            line = text.count("\n", 0, match.start()) + 1
            failures.append(f"{path.relative_to(ROOT)}:{line}: direct scoped option read")
        if match := OLD_CONSTANT_RE.search(text):
            line = text.count("\n", 0, match.start()) + 1
            failures.append(f"{path.relative_to(ROOT)}:{line}: old hardcoded policy constant")
    if failures:
        raise AssertionError("policy boundary check failed:\n" + "\n".join(failures))
    print("ok: compatibility policy boundaries are centralized")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
