#!/usr/bin/env python3
"""Verify high-level source layer boundaries stay deliberate."""

from __future__ import annotations

import pathlib
import re


ROOT = pathlib.Path(__file__).resolve().parents[1]
ALLOWED_SAFE_BACKENDS = {
    "allocator::alloc",
    "allocator::arena",
    "allocator::free",
    "allocator::heap",
    "allocator::init",
    "allocator::layout",
    "allocator::options",
    "allocator::region",
    "allocator::stats",
    "allocator::thread_heap",
    "pal",
}

OWNING_BACKEND_ROOTS = {"allocator", "internal", "pal", "raw"}


def require(condition: bool, message: str) -> None:
    if not condition:
        raise AssertionError(message)


def cfg_requires_test(predicate: str) -> bool:
    """True when a cfg predicate can only hold in a test build."""
    predicate = predicate.strip()
    if predicate == "test":
        return True
    if predicate.startswith("all(") and predicate.endswith(")"):
        return any(cfg_requires_test(part) for part in split_top_level(predicate[4:-1]))
    return False


def split_top_level(text: str) -> list[str]:
    parts, depth, current = [], 0, []
    for char in text:
        if char == "," and depth == 0:
            parts.append("".join(current))
            current = []
            continue
        depth += char == "("
        depth -= char == ")"
        current.append(char)
    parts.append("".join(current))
    return [part for part in (part.strip() for part in parts) if part]


def matching_close(text: str, open_index: int, open_char: str, close_char: str) -> int:
    depth = 0
    for index in range(open_index, len(text)):
        depth += text[index] == open_char
        depth -= text[index] == close_char
        if depth == 0:
            return index
    return len(text) - 1


def item_end(text: str, index: int) -> int:
    """Index just past the item starting at `index`, attributes included."""
    while True:
        while index < len(text) and text[index].isspace():
            index += 1
        if text.startswith("#[", index):
            index = matching_close(text, index + 1, "[", "]") + 1
            continue
        break
    depth = 0
    while index < len(text):
        char = text[index]
        if char in "([":
            depth += 1
        elif char in ")]":
            depth -= 1
        elif char == ";" and depth == 0:
            return index + 1
        elif char == "{" and depth == 0:
            return matching_close(text, index, "{", "}") + 1
        index += 1
    return index


def production_source(text: str) -> str:
    """`text` without items that only exist in test builds."""
    output = []
    index = 0
    for match in re.finditer(r"#\[cfg\(", text):
        if match.start() < index:
            continue
        close = matching_close(text, match.end() - 1, "(", ")")
        if not cfg_requires_test(text[match.end() : close]):
            continue
        attribute_end = matching_close(text, match.start() + 1, "[", "]") + 1
        output.append(text[index : match.start()])
        index = item_end(text, attribute_end)
    output.append(text[index:])
    return "".join(output)


def backend_modules_used(text: str) -> set[str]:
    modules = set()
    for match in re.finditer(r"\bcrate::([A-Za-z_][A-Za-z0-9_]*)::", text):
        module = match.group(1)
        if module in OWNING_BACKEND_ROOTS:
            owner = re.match(r"([a-z][a-z0-9_]*)(?:::|;|\s+as\b)", text[match.end() :])
            modules.add(module if owner is None else f"{module}::{owner.group(1)}")
    return modules


def uses_core_raw_bridge(text: str) -> bool:
    """True when `text` names `rimalloc_core::__raw`, the core's unstable internal bridge.

    The hosted safe facade wraps the core's public API only.
    """
    return re.search(r"\b__raw\b", strip_strings_and_comments(text)) is not None


def uses_core_testing_bridge(text: str) -> bool:
    """True when `text` names `rimalloc_core::__raw::testing`, on its own or in an import group."""
    code = strip_strings_and_comments(text)
    for match in re.finditer(r"\b__raw\b[^;]*", code):
        if re.search(r"\btesting\b", match.group(0)):
            return True
    return False


# Where target predicates may appear.
PLATFORM_LAYER = ("src/pal/", "core/src/pal/")
# Tier C: C ABI symbol aliases and fast-override assembly. `src/lib.rs` and
# `core/src/lib.rs` hold the supported-target gates.
TIER_C = {
    "src/raw/bootstrap.rs",
    "src/raw/cxx.rs",
    "src/raw/libc_unix.rs",
    "src/raw/macos_interpose.rs",
    "src/raw/msvc.rs",
}
SEAM_EXEMPT = TIER_C | {"src/lib.rs", "core/src/lib.rs"}
MIRI_THREAD_LOCAL = "src/pal/tls/std_tls.rs"

OS_ARCH_PREDICATE = re.compile(
    r"\b(?:target_os|target_vendor|target_env|target_family|target_arch|target_feature|unix|windows)\b"
)

# Ceilings ratchet: a count above its ceiling fails, and so does a count below
# it until the ceiling is lowered to match. Both end at zero (gates G3 and G8).
SEAM_PREDICATE_CEILING = 0
THREAD_LOCAL_CEILING = 0

DEAD_CODE_SUPPRESSION = re.compile(
    r"\b(?:allow|expect)\s*\([^)]*\b(?:dead_code|unused_imports)\b"
)
FAKE_FN_PTR_USE = re.compile(
    r"\bconst\s+_:\s*(?:unsafe\s+)?(?:extern\s+\"\"?\s+)?fn\s*\("
)
MIRI_SYS_EXEMPTION = re.compile(
    r"cfg_attr\s*\(\s*miri\s*,\s*allow\s*\(\s*dead_code\s*\)\s*\)"
)


def is_test_file(rel: str) -> bool:
    return (
        "/tests/" in rel
        or "/host_tests/" in rel
        or rel.endswith(("/tests.rs", "_tests.rs", "/concurrency_models.rs", "/test_pal.rs"))
    )


def production_files(roots: tuple[str, ...] = ("src", "core/src")) -> list[tuple[str, str]]:
    files = []
    for root in roots:
        root_dir = ROOT / root
        if not root_dir.exists():
            continue
        for path in sorted(root_dir.rglob("*.rs")):
            rel = path.relative_to(ROOT).as_posix()
            if is_test_file(rel):
                continue
            files.append((rel, production_source(path.read_text())))
    return files


def strip_strings_and_comments(text: str) -> str:
    without_raw = re.sub(r'b?r(#*)"[\s\S]*?"\1', '""', text)
    without_str = re.sub(r'b?"(?:\\.|[^"\\])*"', '""', without_raw)
    without_block = re.sub(r"/\*[\s\S]*?\*/", "", without_str)
    return re.sub(r"//[^\n]*", "", without_block)


def dead_code_suppressions(rel: str, prod_text: str) -> list[str]:
    """Return disallowed `dead_code` / `unused_imports` suppressions in `prod_text`."""
    code = strip_strings_and_comments(prod_text)
    found = []
    index = 0
    for match in re.finditer(r"#!?\[", code):
        if match.start() < index:
            continue
        open_bracket = match.end() - 1
        close = matching_close(code, open_bracket, "[", "]")
        index = close + 1
        body = re.sub(r"\s+", " ", code[open_bracket + 1 : close]).strip()
        if not DEAD_CODE_SUPPRESSION.search(body):
            continue
        if rel.startswith("src/pal/sys/") and MIRI_SYS_EXEMPTION.fullmatch(body):
            continue
        prefix = "#!" if match.group(0) == "#![" else "#"
        found.append(f"{prefix}[{body}]")
    for match in FAKE_FN_PTR_USE.finditer(code):
        stmt_end = code.find(";", match.start())
        snippet = code[match.start() : (stmt_end + 1 if stmt_end != -1 else match.end())]
        found.append(re.sub(r"\s+", " ", snippet).strip())
    return found


def check_dead_code_suppressions(files: list[tuple[str, str]]) -> None:
    synthetic_bad = production_source(
        '#![allow(dead_code)]\n'
        '#[allow(\n    non_camel_case_types,\n    dead_code\n)]\nmod m;\n'
        '#[allow(unused_imports)]\nuse core::ptr;\n'
        '#[cfg_attr(not(test), allow(dead_code))]\nfn f() {}\n'
        '#[expect(dead_code)]\nfn g() {}\n'
        '#![cfg_attr(miri, allow(dead_code))]\n'
        'const _: unsafe extern "C" fn() = f;\n'
        '// #[allow(dead_code)]\n'
        'const DOC: &str = "#![allow(dead_code)]";\n'
        '#[cfg(test)]\n#[allow(dead_code)]\nfn test_only() {}\n'
    )
    require(
        len(dead_code_suppressions("src/allocator/alloc.rs", synthetic_bad)) == 7,
        "dead_code suppression detector regressed on synthetic violations",
    )
    require(
        dead_code_suppressions(
            "src/pal/sys/linux.rs",
            production_source("#![cfg_attr(miri, allow(dead_code))]\n"),
        )
        == [],
        "dead_code suppression detector rejected Miri PAL sys exemption",
    )

    offenders = []
    for rel, prod_text in files:
        hits = dead_code_suppressions(rel, prod_text)
        if hits:
            offenders.append(f"{rel}: {', '.join(hits)}")
    require(
        not offenders,
        "dead_code / unused_imports suppressions are banned in production code; "
        "delete unreachable items or scope them with narrow #[cfg(...)]:\n  "
        + "\n  ".join(offenders),
    )
    print(
        f"ok: zero dead_code / unused_imports suppressions across {len(files)} production file(s)"
    )


def cfg_predicates(text: str) -> list[str]:
    """Bodies of every `cfg(..)`, `cfg!(..)` and `cfg_attr(..)` in `text`."""
    bodies = []
    for match in re.finditer(r"\bcfg(?:_attr)?!?\(", text):
        close = matching_close(text, match.end() - 1, "(", ")")
        bodies.append(re.sub(r'"[^"]*"', '""', text[match.end() : close]))
    return bodies


def seam_predicate_counts(src_files: list[tuple[str, str]]) -> dict[str, int]:
    counts = {}
    for rel, text in src_files:
        if rel.startswith(PLATFORM_LAYER) or rel in SEAM_EXEMPT:
            continue
        count = sum(len(OS_ARCH_PREDICATE.findall(body)) for body in cfg_predicates(text))
        if count:
            counts[rel] = count
    return counts


def thread_local_counts(src_files: list[tuple[str, str]]) -> dict[str, int]:
    counts = {}
    for rel, text in src_files:
        code = strip_strings_and_comments(text)
        count = 0 if rel == MIRI_THREAD_LOCAL else len(re.findall(r"\bthread_local!", code))
        if count:
            counts[rel] = count
    return counts


def check_ceiling(name: str, counts: dict[str, int], ceiling: int) -> None:
    total = sum(counts.values())
    detail = ", ".join(f"{rel}={count}" for rel, count in sorted(counts.items()))
    require(total <= ceiling, f"{name}: {total} exceeds the ceiling of {ceiling}: {detail}")
    require(total == ceiling, f"{name}: {total} is below the ceiling of {ceiling}; lower the ceiling")
    print(f"ok: {name}: {total} in {len(counts)} file(s) (ceiling {ceiling})")


def check_platform_seam(src_files: list[tuple[str, str]]) -> None:
    sample = (
        "#[cfg(all(\n    test,\n    target_os = \"macos\"\n))]\nmod tests {\n    #[cfg(unix)]\n    fn t() {}\n}\n"
        "#[cfg(any(windows, target_os = \"linux\"))]\nfn keep() {}\n"
    )
    kept = production_source(sample)
    require("mod tests" not in kept and "fn keep" in kept, "production_source test-cfg stripping regressed")
    require(
        sum(len(OS_ARCH_PREDICATE.findall(body)) for body in cfg_predicates(kept)) == 2,
        "seam predicate counting regressed",
    )
    check_ceiling(
        "OS/arch predicates outside the platform layer",
        seam_predicate_counts(src_files),
        SEAM_PREDICATE_CEILING,
    )
    check_ceiling(
        "thread_local! in production code",
        thread_local_counts(src_files),
        THREAD_LOCAL_CEILING,
    )


# Tests change process-global options through `OptionOverrides`, which serializes
# them and restores the options; a bare setter races with every other test.
BARE_OPTION_SETTER = re.compile(
    r"\bOptionId::[A-Za-z0-9_]+\s*\.\s*(?:set|set_enabled|enable|disable)\s*(?:::<[^>]+>)?\s*\("
)
OPTIONS_MODULE = "core/src/allocator/options"

# Core allocator / internal production code reaches the platform only through
# its `P: Pal` parameter: it never names the test platform or a shipped part,
# which only the `parts` module gives out. (The hosted platform is in another
# crate, so the compiler rules that out.)
CORE_PAL_CONCRETE = re.compile(r"\bTestPal\b|\btest_pal\b|\bparts\b")
CORE_PAL_GENERIC_ROOTS = ("core/src/allocator/", "core/src/internal/")


def core_pal_concrete_names(prod_text: str) -> list[str]:
    return sorted(set(CORE_PAL_CONCRETE.findall(strip_strings_and_comments(prod_text))))


def check_core_pal_genericity(src_files: list[tuple[str, str]]) -> None:
    sample = production_source(
        "use crate::pal::parts::SpinLock;\n"
        "fn bad() { let _ = crate::test_pal::TestPal::page_size(); write_parts::<P>(); }\n"
        "/// Used with [`FixedRegion`](crate::parts::FixedRegion).\n"
        "fn generic<P: Pal>() {}\n"
        "#[cfg(test)]\nmod tests {\n    type P = crate::test_pal::TestPal;\n"
        "    use crate::parts::ManualExit;\n}\n"
    )
    require(
        core_pal_concrete_names(sample) == ["TestPal", "parts", "test_pal"],
        "core Pal-genericity detector regressed on synthetic violations",
    )
    offenders = []
    scanned = 0
    for rel, prod_text in src_files:
        if not rel.startswith(CORE_PAL_GENERIC_ROOTS):
            continue
        scanned += 1
        hits = core_pal_concrete_names(prod_text)
        if hits:
            offenders.append(f"{rel}: {', '.join(hits)}")
    require(scanned > 0, f"no production files found under {', '.join(CORE_PAL_GENERIC_ROOTS)}")
    require(
        not offenders,
        "core production code must reach the platform only through `P: Pal` "
        "(no TestPal, test_pal or parts):\n  "
        + "\n  ".join(offenders),
    )
    print(f"ok: {scanned} core production file(s) name no concrete platform or shipped part")


def bare_option_setters_in_tests(rel: str, text: str) -> int:
    code = strip_strings_and_comments(text)
    if is_test_file(rel):
        return len(BARE_OPTION_SETTER.findall(code))
    return len(BARE_OPTION_SETTER.findall(code)) - len(
        BARE_OPTION_SETTER.findall(production_source(code))
    )


def check_test_option_setters() -> None:
    sample = (
        "fn production() { OptionId::Verbose.set(1); }\n"
        "#[cfg(test)]\nmod tests {\n    fn t() { OptionId::Verbose.set_enabled(true); }\n}\n"
    )
    require(
        bare_option_setters_in_tests("src/allocator/os.rs", sample) == 1
        and bare_option_setters_in_tests("src/allocator/os/tests.rs", sample) == 2
        and bare_option_setters_in_tests("src/allocator/page/batch_tests.rs", sample) == 2,
        "bare option setter detector regressed on synthetic test code",
    )
    offenders = []
    for path in sorted([*(ROOT / "src").rglob("*.rs"), *(ROOT / "core/src").rglob("*.rs")]):
        rel = path.relative_to(ROOT).as_posix()
        if rel.startswith(OPTIONS_MODULE):
            continue
        count = bare_option_setters_in_tests(rel, path.read_text())
        if count:
            offenders.append(f"{rel}={count}")
    require(
        not offenders,
        "tests must change options through OptionOverrides, not a bare setter: "
        + ", ".join(offenders),
    )
    print("ok: tests change process-global options only through OptionOverrides")


def check_testing_bridge(files: list[tuple[str, str]]) -> None:
    """What the core exports for tests alone stays out of production code."""
    require(
        uses_core_testing_bridge("use rimalloc_core::__raw::testing::MemId;")
        and uses_core_testing_bridge("use rimalloc_core::__raw::{free::free, testing::os::zalloc};")
        and not uses_core_testing_bridge("use rimalloc_core::__raw::free::free; mod testing;"),
        "testing-bridge detector regressed on synthetic code",
    )
    offenders = [rel for rel, text in files if uses_core_testing_bridge(text)]
    require(
        not offenders,
        "production code uses `rimalloc_core::__raw::testing`: " + ", ".join(offenders),
    )
    print("ok: production code does not use the core's testing exports")


def main() -> int:
    src_files = production_files()
    capi_files = production_files(("capi/src",))

    offenders = []
    facade_files = 0
    for rel, text in src_files:
        if pathlib.Path(rel).parent != pathlib.Path("src/safe") and rel != "core/src/api.rs":
            continue
        facade_files += 1
        actual = backend_modules_used(text)
        forbidden = actual - ALLOWED_SAFE_BACKENDS
        if forbidden:
            offenders.append(f"{rel}: forbidden={sorted(forbidden)}")
        if rel != "core/src/api.rs" and uses_core_raw_bridge(text):
            offenders.append(f"{rel}: forbidden=['rimalloc_core::__raw']")

    synthetic = (
        "fn bad() { let _ = crate::internal::DEBUG_MODE; "
        "let _ = crate::allocator::options::OptionId::Verbose; "
        "let _ = crate::allocator::unknown_owner::bad; }"
    )
    require(
        backend_modules_used(synthetic)
        == {"internal", "allocator::options", "allocator::unknown_owner"},
        "layer-boundary regression failed to detect synthetic root and owning imports",
    )
    require(
        uses_core_raw_bridge("use rimalloc_core::__raw::free::usable_size;")
        and uses_core_raw_bridge("use rimalloc_core::{Allocator, __raw as bridge};")
        and not uses_core_raw_bridge(
            "// not rimalloc_core::__raw\nuse rimalloc_core::{Allocator, Heap};"
        ),
        "layer-boundary regression failed to detect a synthetic `rimalloc_core::__raw` use",
    )
    require(facade_files >= 2, "safe facade check did not find src/safe/*.rs and core/src/api.rs")
    require(
        not offenders,
        "safe facade imports unsupported backend modules: " + "; ".join(offenders),
    )

    print(
        "ok: safe facade imports only the supported backend API roots"
    )
    check_platform_seam(src_files)
    check_core_pal_genericity(src_files)
    check_dead_code_suppressions([*src_files, *capi_files])
    check_test_option_setters()
    hosted = [(rel, text) for rel, text in src_files if not rel.startswith("core/")]
    check_testing_bridge([*hosted, *capi_files])
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
