#!/usr/bin/env python3
"""Verify Valgrind client-request tracking against rimalloc-capi (`include/rimalloc.h`)."""

from __future__ import annotations

import os
import shutil
import subprocess
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

PROBE_SOURCE = r"""
#include <assert.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include "rimalloc.h"

int main(int argc, char **argv) {
  if (argc != 2) return 2;

  if (strcmp(argv[1], "clean") == 0) {
    uint8_t *p = (uint8_t *)rimalloc_zalloc(64, 16);
    assert(p != NULL);
    for (size_t i = 0; i < 64; i++) assert(p[i] == 0);
    memset(p, 0x5A, 64);
    p = (uint8_t *)rimalloc_realloc(p, 128, 16);
    assert(p != NULL);
    for (size_t i = 0; i < 64; i++) assert(p[i] == 0x5A);
    rimalloc_free_sized(p, 128, 16);

    for (size_t align = 64; align <= 4096; align *= 64) {
      uint8_t *ap = (uint8_t *)rimalloc_zalloc(32, align);
      assert(ap != NULL && ((uintptr_t)ap % align) == 0);
      for (size_t i = 0; i < 32; i++) assert(ap[i] == 0);
      memset(ap, 0x33, 32);
      ap = (uint8_t *)rimalloc_realloc(ap, 96, align);
      assert(ap != NULL && ((uintptr_t)ap % align) == 0);
      for (size_t i = 0; i < 32; i++) assert(ap[i] == 0x33);
      rimalloc_free_sized(ap, 96, align);
    }

    rimalloc_heap_t *heap = rimalloc_heap_new();
    assert(heap != NULL);
    void *h = rimalloc_heap_alloc(heap, 48, 8);
    assert(h != NULL);
    memset(h, 0xA5, 48);
    rimalloc_heap_destroy(heap);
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

  if (strcmp(argv[1], "zalloc-defined") == 0) {
    uint8_t *p = (uint8_t *)rimalloc_zalloc(32, 8);
    assert(p != NULL);
    volatile uint8_t value = p[0];
    rimalloc_free(p);
    return value == 0 ? 0 : 16;
  }

  if (strcmp(argv[1], "uninit") == 0) {
    uint8_t *p = (uint8_t *)rimalloc_alloc(32, 8);
    assert(p != NULL);
    volatile uint8_t value = p[0];
    if (value == 0xFF) {
      fputs("hit\n", stderr);
    }
    rimalloc_free(p);
    return 0;
  }

  if (strcmp(argv[1], "use-after-free") == 0) {
    uint8_t *p = (uint8_t *)rimalloc_alloc(32, 8);
    assert(p != NULL);
    rimalloc_free(p);
    p[0] = 0xA5;
    return 0;
  }

  if (strcmp(argv[1], "leak") == 0) {
    uint8_t *volatile p = (uint8_t *)rimalloc_alloc(123, 8);
    assert(p != NULL);
    p[0] = 0xA5;
    p = NULL;
    return 0;
  }

  fprintf(stderr, "unknown case: %s\n", argv[1]);
  return 3;
}
"""

CASES = [
    ("clean", False, "ERROR SUMMARY: 0 errors"),
    ("zalloc-defined", False, "All heap blocks were freed -- no leaks are possible"),
    ("uninit", True, "uninitialised"),
    ("use-after-free", True, "Invalid write"),
    ("leak", False, "still reachable: 123 bytes in 1 blocks"),
]


def run(
    cmd: list[str], *, env: dict[str, str] | None = None, check: bool = True
) -> subprocess.CompletedProcess[str]:
    print("+", " ".join(cmd))
    return subprocess.run(cmd, cwd=ROOT, env=env, text=True, capture_output=True, check=check)


def main() -> None:
    if shutil.which("valgrind") is None:
        raise SystemExit("valgrind is required to run check-valgrind-tracking.py")
    cc = os.environ.get("CC", "cc")
    target_dir = ROOT / "target" / "valgrind-tracking"
    run(
        [
            "cargo",
            "build",
            "-p",
            "rimalloc-capi",
            "--release",
            "--features",
            "c-abi,track-valgrind",
            "--target-dir",
            str(target_dir),
        ]
    )
    lib_dir = target_dir / "release"
    env = os.environ.copy()
    env["LD_LIBRARY_PATH"] = f"{lib_dir}:{env.get('LD_LIBRARY_PATH', '')}"

    with tempfile.TemporaryDirectory(prefix="rimalloc-valgrind-") as tmp:
        tmp_path = Path(tmp)
        c_file = tmp_path / "probe.c"
        exe = tmp_path / "probe"
        c_file.write_text(PROBE_SOURCE, encoding="utf-8")
        run(
            [
                cc,
                "-O1",
                "-g",
                f"-I{ROOT / 'include'}",
                str(c_file),
                f"-L{lib_dir}",
                "-lrimalloc",
                f"-Wl,-rpath,{lib_dir}",
                "-o",
                str(exe),
            ]
        )
        for case, expect_error, expected_marker in CASES:
            res = run(
                [
                    "valgrind",
                    "--tool=memcheck",
                    "--leak-check=full",
                    "--show-leak-kinds=definite",
                    "--errors-for-leak-kinds=definite",
                    "--error-exitcode=99",
                    str(exe),
                    case,
                ],
                env=env,
                check=False,
            )
            if expect_error:
                if res.returncode != 99:
                    raise SystemExit(
                        f"expected Valgrind to flag `{case}` (exit 99), got {res.returncode}\n{res.stderr}"
                    )
            elif res.returncode != 0:
                raise SystemExit(
                    f"unexpected Valgrind error on `{case}` (exit {res.returncode})\n{res.stderr}"
                )
            if expected_marker and expected_marker not in res.stderr:
                raise SystemExit(
                    f"expected `{expected_marker}` in Valgrind output for `{case}`\n{res.stderr}"
                )
            print(f"ok: valgrind `{case}`")
    print("ok: Valgrind tracking verified clean, zalloc-defined, uninit, use-after-free, and leak cases")


if __name__ == "__main__":
    main()
