#!/usr/bin/env python3
"""Verify ASan manual shadow-poisoning (`track-asan`) against rimalloc-capi."""

from __future__ import annotations

import os
import subprocess
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

PROBE_SOURCE = r"""
#include <assert.h>
#include <stdint.h>
#include <string.h>
#include "rimalloc.h"

int main(int argc, char **argv) {
  if (argc != 2) return 2;

  if (strcmp(argv[1], "clean") == 0) {
    for (size_t align = 16; align <= 4096; align *= 16) {
      uint8_t *p = (uint8_t *)rimalloc_zalloc(48, align);
      assert(p != NULL && ((uintptr_t)p % align) == 0);
      for (size_t i = 0; i < 48; i++) assert(p[i] == 0);
      memset(p, 0x5A, 48);
      p = (uint8_t *)rimalloc_realloc(p, 128, align);
      assert(p != NULL && ((uintptr_t)p % align) == 0);
      for (size_t i = 0; i < 48; i++) assert(p[i] == 0x5A);
      rimalloc_free_sized(p, 128, align);
    }
    /* Keep blocks live while later allocations extend their page several
       times: an extension must not poison the blocks already handed out. */
    enum { LIVE = 300 };
    uint8_t *live[LIVE];
    for (size_t i = 0; i < LIVE; i++) {
      live[i] = (uint8_t *)rimalloc_alloc(64, 8);
      assert(live[i] != NULL);
      memset(live[i], (int)(i & 0xFF), 64);
    }
    for (size_t i = 0; i < LIVE; i++) {
      for (size_t j = 0; j < 64; j++) assert(live[i][j] == (uint8_t)(i & 0xFF));
    }
    for (size_t i = 0; i < LIVE; i++) rimalloc_free(live[i]);
    return 0;
  }

  if (strcmp(argv[1], "uaf") == 0) {
    volatile uint8_t *p = (volatile uint8_t *)rimalloc_alloc(64, 64);
    assert(p != NULL);
    p[0] = 0x7F;
    rimalloc_free((void *)p);
    return p[0] == 0x7F ? 0 : 1;
  }

  if (strcmp(argv[1], "oob") == 0) {
    /* 10-byte request lives in a 24-byte block (16-byte usable + 8-byte trailer);
       intra-block slack [10..16) and trailer [16..24) must stay poisoned. */
    volatile uint8_t *p = (volatile uint8_t *)rimalloc_alloc(10, 1);
    assert(p != NULL);
    p[9] = 0x42;
    p[12] = 0x99;
    rimalloc_free((void *)p);
    return 0;
  }

  return 3;
}
"""


def run(
    cmd: list[str],
    *,
    env: dict[str, str] | None = None,
    check: bool = True,
    capture_output: bool = False,
) -> subprocess.CompletedProcess[str]:
    print("+", " ".join(cmd), flush=True)
    return subprocess.run(
        cmd, cwd=ROOT, env=env, text=True, capture_output=capture_output, check=check
    )


def main() -> int:
    cc = os.environ.get("CC", "cc")
    target_dir = ROOT / "target" / "asan-tracking"

    # 1. Verify `cargo test --features std,track-asan` builds and passes WITHOUT
    # `-fsanitize=address` (proving weak/lazy ASan hook resolution). Omit
    # `--target-dir` so cached dev-dependencies are reused.
    run(
        [
            "cargo",
            "test",
            "--lib",
            "--features",
            "std,track-asan",
            "--",
            "safe::tests::rimalloc_allocate_grow_shrink_and_zeroed",
        ]
    )

    # 2. Build `rimalloc-capi` (`cdylib` + `staticlib`) with `c-abi,track-asan`.
    run(
        [
            "cargo",
            "build",
            "-p",
            "rimalloc-capi",
            "--release",
            "--features",
            "c-abi,track-asan",
            "--target-dir",
            str(target_dir),
        ]
    )
    lib_dir = target_dir / "release"
    dylib = lib_dir / ("librimalloc.dylib" if os.uname().sysname == "Darwin" else "librimalloc.so")
    assert dylib.is_file(), f"missing dylib: {dylib}"

    with tempfile.TemporaryDirectory(prefix="rimalloc-asan-") as tmp:
        work = Path(tmp)
        src = work / "probe.c"
        exe = work / "probe"
        src.write_text(PROBE_SOURCE)
        compile_cmd = [
            cc,
            "-std=c11",
            "-O1",
            "-g",
            "-fsanitize=address",
            "-fno-omit-frame-pointer",
            "-I",
            str(ROOT / "include"),
            str(src),
            str(dylib),
            f"-Wl,-rpath,{lib_dir}",
            "-o",
            str(exe),
        ]
        run(compile_cmd)

        env = os.environ.copy()
        env["ASAN_OPTIONS"] = "detect_leaks=0"

        run([str(exe), "clean"], env=env)

        uaf = run([str(exe), "uaf"], env=env, check=False, capture_output=True)
        assert uaf.returncode != 0 and "AddressSanitizer" in uaf.stderr, (
            f"expected ASan use-after-poison failure, got rc={uaf.returncode}:\n{uaf.stderr}"
        )

        oob = run([str(exe), "oob"], env=env, check=False, capture_output=True)
        assert oob.returncode != 0 and "AddressSanitizer" in oob.stderr, (
            f"expected ASan intra-block slack OOB failure, got rc={oob.returncode}:\n{oob.stderr}"
        )

    print("ok: track-asan links cleanly without ASan and catches UAF + slack OOB under -fsanitize=address")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
