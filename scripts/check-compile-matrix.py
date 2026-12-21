#!/usr/bin/env python3
"""Compile gate for the supported and rejected target matrix.

Each row names a target, a feature set and what `cargo build --lib` must do:

- `required`: the build must succeed.
- `expected-fail`: the build is known broken and must still fail. A row that
  starts passing fails the gate so the table is promoted instead of rotting.
- `rejected`: the target is unsupported and must emit exactly one error, the
  crate's `compile_error!`.

`--list-targets` prints the rustup targets the table needs.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys

REQUIRED = "required"
EXPECTED_FAIL = "expected-fail"
REJECTED = "rejected"

NO_FEATURES: tuple[str, ...] = ()
STD: tuple[str, ...] = ("std",)

HOSTED_GATED = [
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-musl",
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
]
FREESTANDING_GATED = ["x86_64-unknown-none", "aarch64-unknown-none"]
HOSTED_PORTED = [
    "x86_64-pc-windows-msvc",
    "aarch64-pc-windows-msvc",
    "riscv64gc-unknown-linux-gnu",
    "aarch64-linux-android",
    "x86_64-unknown-freebsd",
]
REJECTED_TARGETS = [
    "i686-unknown-linux-gnu",
    "wasm32-wasip1",
    "thumbv7em-none-eabihf",
    "aarch64-apple-ios",
]

# Rows that do not build yet; each fails the gate when it starts building, so
# the table is promoted. Every planned target has landed, so there are none.
PENDING: set[tuple[str, tuple[str, ...]]] = set()


def status_of(target: str, features: tuple[str, ...]) -> str:
    return EXPECTED_FAIL if (target, features) in PENDING else REQUIRED


# (target, features, status). Keep in step with `supported_target!` in `src/lib.rs`.
# Hosted `rimalloc` rejects freestanding `*-unknown-none` targets (embedders
# depend directly on `rimalloc-core`, verified in the core matrix below).
MATRIX: list[tuple[str, tuple[str, ...], str]] = [
    *[
        (target, features, status_of(target, features))
        for target in HOSTED_GATED + HOSTED_PORTED
        for features in (NO_FEATURES, STD)
    ],
    *[(target, NO_FEATURES, REJECTED) for target in [*FREESTANDING_GATED, *REJECTED_TARGETS]],
]

REJECTION_MARKER = "rimalloc does not support this target"


def targets() -> list[str]:
    return sorted({target for target, _, _ in MATRIX})


def cargo_check(
    target: str, features: tuple[str, ...], *, pkg: str = "rimalloc"
) -> tuple[bool, list[str]]:
    # `build`, not `check`: only code generation assembles the inline assembly.
    command = [
        "cargo",
        "build",
        "-p",
        pkg,
        "--lib",
        "--quiet",
        "--message-format=json",
        "--target",
        target,
    ]
    if features:
        command += ["--features", ",".join(features)]
    result = subprocess.run(command, capture_output=True, text=True, check=False)
    errors = []
    for line in result.stdout.splitlines():
        try:
            record = json.loads(line)
        except json.JSONDecodeError:
            continue
        if record.get("reason") != "compiler-message":
            continue
        message = record["message"]
        if message.get("level") != "error" or message["message"].startswith("aborting due to"):
            continue
        errors.append(message["message"])
    if result.returncode != 0 and not errors:
        errors.append(result.stderr.strip().splitlines()[-1] if result.stderr.strip() else "failed")
    return result.returncode == 0, errors


def main() -> int:
    if sys.argv[1:] == ["--list-targets"]:
        print("\n".join(targets()))
        return 0

    only = set(sys.argv[1:])
    failures = []
    for target, features, status in MATRIX:
        if only and target not in only:
            continue
        label = f"{target} [{','.join(features) or 'no features'}]"
        ok, errors = cargo_check(target, features)
        if status == REQUIRED:
            verdict = ok
            detail = "" if ok else f"{len(errors)} error(s): {errors[0]}"
        elif status == EXPECTED_FAIL:
            verdict = not ok
            detail = "" if not ok else "now builds; promote this row to required"
        else:
            verdict = not ok and len(errors) == 1 and REJECTION_MARKER in errors[0]
            detail = "" if verdict else f"want exactly one compile_error!, got {len(errors)} error(s)"
            if not verdict and errors:
                detail += f": {errors[0]}"
        print(f"{'ok  ' if verdict else 'FAIL'} {status:13} {label}{' -- ' + detail if detail else ''}")
        if not verdict:
            failures.append(label)

    if failures:
        print(f"compile matrix failed for {len(failures)} row(s)", file=sys.stderr)
        return 1

    # `rimalloc-core` compiles on every 64-bit little-endian target with 64-bit
    # atomics (even OSes without a hosted backend, such as aarch64-apple-ios),
    # and rejects 32-bit targets with a single compile_error!.
    core_required = [*HOSTED_GATED, *HOSTED_PORTED, *FREESTANDING_GATED, "aarch64-apple-ios"]
    core_rejected = [t for t in REJECTED_TARGETS if t != "aarch64-apple-ios"]
    for target in core_required:
        if only and target not in only:
            continue
        ok, errors = cargo_check(target, NO_FEATURES, pkg="rimalloc-core")
        detail = "" if ok else f"{len(errors)} error(s): {errors[0]}"
        print(f"{'ok  ' if ok else 'FAIL'} core-required {target}{' -- ' + detail if detail else ''}")
        if not ok:
            failures.append(f"rimalloc-core:{target}")
    for target in core_rejected:
        if only and target not in only:
            continue
        ok, errors = cargo_check(target, NO_FEATURES, pkg="rimalloc-core")
        verdict = not ok and len(errors) == 1 and "rimalloc-core requires" in errors[0]
        detail = "" if verdict else f"want exactly one compile_error!, got {len(errors)} error(s)"
        print(f"{'ok  ' if verdict else 'FAIL'} core-rejected {target}{' -- ' + detail if detail else ''}")
        if not verdict:
            failures.append(f"rimalloc-core:{target}")

    if failures:
        print(f"compile matrix failed for {len(failures)} row(s)", file=sys.stderr)
        return 1
    print("ok: compile matrix")
    return 0


if __name__ == "__main__":
    os.chdir(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
    raise SystemExit(main())
