#!/usr/bin/env python3
"""Compile matrix gate for PAL_SPEC.md (G1 and G2).

Each row names a target, a feature set and what `cargo check --lib` must do:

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

# Rows that do not build yet. Each phase of PAL_SPEC.md section 11 removes the
# rows it fixes; the table is done when this set is empty.
PENDING: set[tuple[str, tuple[str, ...]]] = {
    ("x86_64-unknown-linux-musl", NO_FEATURES),
    ("riscv64gc-unknown-linux-gnu", NO_FEATURES),
    *[(target, NO_FEATURES) for target in FREESTANDING_GATED],
    *[
        (target, features)
        for target in HOSTED_PORTED
        if target != "riscv64gc-unknown-linux-gnu"
        for features in (NO_FEATURES, STD)
    ],
}


def status_of(target: str, features: tuple[str, ...]) -> str:
    return EXPECTED_FAIL if (target, features) in PENDING else REQUIRED


# (target, features, status). Keep in step with PAL_SPEC.md section 5.
MATRIX: list[tuple[str, tuple[str, ...], str]] = [
    *[
        (target, features, status_of(target, features))
        for target in HOSTED_GATED + HOSTED_PORTED
        for features in (NO_FEATURES, STD)
    ],
    *[(target, NO_FEATURES, status_of(target, NO_FEATURES)) for target in FREESTANDING_GATED],
    *[(target, NO_FEATURES, REJECTED) for target in REJECTED_TARGETS],
]

REJECTION_MARKER = "rimalloc does not support this target"


def targets() -> list[str]:
    return sorted({target for target, _, _ in MATRIX})


def cargo_check(target: str, features: tuple[str, ...]) -> tuple[bool, list[str]]:
    command = ["cargo", "check", "--lib", "--quiet", "--message-format=json", "--target", target]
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
    print("ok: compile matrix")
    return 0


if __name__ == "__main__":
    os.chdir(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
    raise SystemExit(main())
