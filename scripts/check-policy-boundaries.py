#!/usr/bin/env python3
"""Keep Stage 2 compatibility decisions inside allocator policy modules."""

from __future__ import annotations

import pathlib
import re


ROOT = pathlib.Path(__file__).resolve().parents[1]
ALLOCATOR_ROOT = ROOT / "core" / "src" / "allocator"
POLICY_ROOT = ALLOCATOR_ROOT / "policy"
# Raw option reads are private to the options module, whose typed readers
# (`options/typed.rs`) decode these options through the policy formulas.
OPTIONS_ROOT = ALLOCATOR_ROOT / "options"
SCOPED_OPTIONS = (
    "GenericCollect",
    "PageReclaimOnFree",
    "PageFullRetain",
    "PageMaxCandidates",
    "PageMaxReclaim",
    "PageCrossThreadMaxReclaim",
)
# The `OptionId::` path is optional so a glob import (`use OptionId::*`) and a
# bare variant name cannot slip a scoped read past the check. The readers that
# initialize an option from the environment take the platform as a turbofish
# (`.get::<P>()`), so that is optional too.
OPTION_READ_RE = re.compile(
    r"\b(?:OptionId::)?(?:"
    + "|".join(SCOPED_OPTIONS)
    + r")\s*\.\s*(?:get_fast|get|get_clamp|get_size|is_enabled)\s*(?:::\s*<[^()]*?>\s*)?\(",
    re.DOTALL,
)
OLD_CONSTANT_RE = re.compile(r"\b(?:MI_MAX_EXTEND_SIZE|MI_MIN_EXTEND|MI_RETIRE_CYCLES)\b")


def check_self_test() -> None:
    for sample in (
        "let x = OptionId::PageFullRetain.get();",
        "let y = PageMaxCandidates.get_fast();",
        "let z = OptionId::PageReclaimOnFree.is_enabled();",
        "let a = OptionId::GenericCollect.get::<P>();",
        "let b = OptionId::PageReclaimOnFree.is_enabled::<P>();",
        "let c = PageMaxReclaim\n    .get_clamp::<crate::test_pal::TestPal>(0, 8);",
        "let d = OptionId::PageFullRetain.get_size :: < P > ();",
    ):
        assert OPTION_READ_RE.search(sample), f"policy boundary regex missed synthetic violation: {sample}"
    assert not OPTION_READ_RE.search("let x = OptionId::Verbose.is_enabled();")
    assert not OPTION_READ_RE.search("let x = OptionId::Verbose.is_enabled::<P>();")
    assert not OPTION_READ_RE.search("PageReclaimOnFree::from_raw(raw).is_enabled()")


def main() -> int:
    check_self_test()
    failures: list[str] = []
    scanned = 0
    for path in sorted(ALLOCATOR_ROOT.rglob("*.rs")):
        if path.is_relative_to(POLICY_ROOT) or path.is_relative_to(OPTIONS_ROOT):
            continue
        scanned += 1
        text = path.read_text(encoding="utf-8")
        if match := OPTION_READ_RE.search(text):
            line = text.count("\n", 0, match.start()) + 1
            failures.append(f"{path.relative_to(ROOT)}:{line}: direct scoped option read")
        if match := OLD_CONSTANT_RE.search(text):
            line = text.count("\n", 0, match.start()) + 1
            failures.append(f"{path.relative_to(ROOT)}:{line}: old hardcoded policy constant")
    if scanned == 0:
        raise AssertionError(f"policy boundary check scanned no files under {ALLOCATOR_ROOT.relative_to(ROOT)}")
    if failures:
        raise AssertionError("policy boundary check failed:\n" + "\n".join(failures))
    print("ok: compatibility policy boundaries are centralized")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
