#!/usr/bin/env python3
"""Validate no-unwind behavior and hidden personality routine at the release c-abi cdylib boundary."""

from __future__ import annotations

import os
import pathlib
import shutil
import subprocess
import sys


ROOT = pathlib.Path(__file__).resolve().parents[1]
BUILD_DIR = ROOT / "target/no-unwind-artifact"

PROBE = r"""
#include <rimalloc.h>

#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

static int run_release_paths(void) {
  void* p = rimalloc_alloc(64, 0);
  if (p == NULL) return 10;
  if (!rimalloc_owns(p) || rimalloc_usable_size(p) < 64) return 11;
  rimalloc_free_sized(p, 64, 0);

  void* oom = rimalloc_alloc(SIZE_MAX, 0);
  if (oom != NULL) {
    rimalloc_free(oom);
    return 12;
  }

  void* bad_align = rimalloc_alloc(64, 3);
  if (bad_align != NULL) {
    rimalloc_free(bad_align);
    return 13;
  }

  rimalloc_collect(false);
  rimalloc_collect(true);

  rimalloc_stats_t stats;
  if (!rimalloc_stats(&stats)) return 14;
  return 0;
}

int main(void) {
  int release_paths = run_release_paths();
  if (release_paths != 0) {
    fprintf(stderr, "release path check failed: %d\n", release_paths);
    return release_paths;
  }
  return 0;
}
"""


def run(
    cmd: list[str],
    *,
    cwd: pathlib.Path = ROOT,
    env: dict[str, str] | None = None,
    check: bool = True,
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        cmd,
        cwd=cwd,
        env=env,
        check=check,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )


def cc() -> str:
    compiler = os.environ.get("CC") or shutil.which("cc") or shutil.which("gcc") or shutil.which("clang")
    if compiler is None:
        raise SystemExit("no C compiler found; set CC")
    return compiler


def build_c_abi_cdylib() -> pathlib.Path:
    target_dir = BUILD_DIR / "rust-target"
    env = dict(os.environ)
    env["CARGO_TARGET_DIR"] = str(target_dir)
    run(
        [
            "cargo",
            "rustc",
            "-p",
            "rimalloc-capi",
            "--features",
            "c-abi",
            "--release",
            "--crate-type",
            "cdylib",
        ],
        env=env,
    )
    return target_dir / "release" / "librimalloc.so"


def assert_release_profile_aborts() -> None:
    cargo_toml = (ROOT / "Cargo.toml").read_text()
    if "[profile.release]\npanic = \"abort\"" not in cargo_toml:
        raise AssertionError("release profile must use panic = \"abort\"")


def assert_no_unwind_exports(cdylib: pathlib.Path) -> None:
    completed = run(["readelf", "-W", "--dyn-syms", str(cdylib)])
    forbidden = [
        "rust_eh_personality",
        "_Unwind_",
        "panic_unwind",
        "__gcc_personality_v0",
        "__gxx_personality_v0",
    ]
    found = [symbol for symbol in forbidden if symbol in completed.stdout]
    if found:
        raise AssertionError(
            "release c-abi cdylib exports unwind/personality symbols: " + ", ".join(found)
        )


def compile_probe(compiler: str, cdylib: pathlib.Path) -> pathlib.Path:
    probe_dir = BUILD_DIR / "probe"
    probe_dir.mkdir(parents=True, exist_ok=True)
    source = probe_dir / "no_unwind_probe.c"
    binary = probe_dir / "no_unwind_probe"
    source.write_text(PROBE)
    run(
        [
            compiler,
            "-std=c11",
            "-I",
            str(ROOT / "include"),
            str(source),
            str(cdylib),
            "-Wl,-rpath," + str(cdylib.parent),
            "-pthread",
            "-ldl",
            "-lm",
            "-o",
            str(binary),
        ]
    )
    return binary


def run_probe(binary: pathlib.Path, cdylib: pathlib.Path) -> None:
    env = dict(os.environ)
    ld_library_path = str(cdylib.parent)
    if env.get("LD_LIBRARY_PATH"):
        ld_library_path = ld_library_path + os.pathsep + env["LD_LIBRARY_PATH"]
    env["LD_LIBRARY_PATH"] = ld_library_path
    run([str(binary)], env=env)


def main() -> int:
    if sys.platform != "linux":
        raise SystemExit("no-unwind artifact check currently requires Linux")

    shutil.rmtree(BUILD_DIR, ignore_errors=True)
    BUILD_DIR.mkdir(parents=True, exist_ok=True)

    assert_release_profile_aborts()
    cdylib = build_c_abi_cdylib()
    assert_no_unwind_exports(cdylib)
    binary = compile_probe(cc(), cdylib)
    run_probe(binary, cdylib)

    print("ok: release c-abi cdylib no-unwind artifact checks passed")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except subprocess.CalledProcessError as err:
        sys.stderr.write(err.stdout or "")
        sys.stderr.write(err.stderr or "")
        raise
