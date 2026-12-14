#!/usr/bin/env python3
"""Validate focused dlopen/dlsym behavior for the release C ABI cdylib."""

from __future__ import annotations

import json
import os
import pathlib
import shutil
import subprocess
import tempfile


ROOT = pathlib.Path(__file__).resolve().parents[1]
RELEASE_DIR = ROOT / "target/release-artifacts"


def build_release_artifacts() -> dict[str, object]:
    path = RELEASE_DIR / "release-artifacts.json"
    if not (os.environ.get("RIMALLOC_REUSE_RELEASE_ARTIFACTS") and path.exists()):
        subprocess.run(["scripts/build-release-artifacts.py"], cwd=ROOT, check=True)
    return json.loads(path.read_text())


def staged_manifest_path(staged: pathlib.Path, path: str) -> pathlib.Path:
    release_relative = RELEASE_DIR.relative_to(ROOT)
    relative = pathlib.Path(path).relative_to(release_relative)
    return staged / relative


def artifact_path(data: dict[str, object], staged: pathlib.Path, name: str) -> pathlib.Path:
    for artifact in data["artifacts"]:
        if artifact["name"] == name:
            return staged_manifest_path(staged, str(artifact["path"]))
    raise SystemExit(f"missing release artifact in manifest: {name}")


def write_probe(work_dir: pathlib.Path) -> pathlib.Path:
    work_dir.mkdir(parents=True, exist_ok=True)
    source = work_dir / "dlopen_probe.c"
    source.write_text(
        """\
#include <rimalloc.h>

#include <assert.h>
#include <dlfcn.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>

typedef void* (*rimalloc_alloc_fn)(size_t, size_t);
typedef void (*rimalloc_free_fn)(void*);
typedef size_t (*rimalloc_usable_size_fn)(const void*);
typedef bool (*rimalloc_owns_fn)(const void*);
typedef bool (*rimalloc_stats_fn)(rimalloc_stats_t*);

static void* required_symbol(void* handle, const char* name) {
  dlerror();
  void* symbol = dlsym(handle, name);
  const char* error = dlerror();
  if (error != NULL || symbol == NULL) {
    fprintf(stderr, "missing required symbol %s: %s\\n", name, error);
    exit(10);
  }
  return symbol;
}

static void assert_missing_symbol(void* handle, const char* name) {
  dlerror();
  void* symbol = dlsym(handle, name);
  const char* error = dlerror();
  if (error == NULL || symbol != NULL) {
    fprintf(stderr, "unexpected clean C ABI symbol: %s\\n", name);
    exit(11);
  }
}

int main(int argc, char** argv) {
  assert(argc == 2);
  void* handle = dlopen(argv[1], RTLD_NOW | RTLD_LOCAL);
  if (handle == NULL) {
    fprintf(stderr, "dlopen failed: %s\\n", dlerror());
    return 12;
  }

  rimalloc_alloc_fn resolved_alloc =
      (rimalloc_alloc_fn)required_symbol(handle, "rimalloc_alloc");
  rimalloc_free_fn resolved_free =
      (rimalloc_free_fn)required_symbol(handle, "rimalloc_free");
  rimalloc_usable_size_fn resolved_usable =
      (rimalloc_usable_size_fn)required_symbol(handle, "rimalloc_usable_size");
  rimalloc_owns_fn resolved_owns =
      (rimalloc_owns_fn)required_symbol(handle, "rimalloc_owns");
  rimalloc_stats_fn resolved_stats =
      (rimalloc_stats_fn)required_symbol(handle, "rimalloc_stats");

  void* p = resolved_alloc(96, 16);
  assert(p != NULL);
  assert(resolved_owns(p));
  assert(resolved_usable(p) >= 96);
  resolved_free(p);

  rimalloc_stats_t stats;
  assert(resolved_stats(&stats));
  assert(stats.peak_reserved_bytes >= stats.reserved_bytes);

  void* libc_p = malloc(96);
  assert(libc_p != NULL);
  assert(!resolved_owns(libc_p));
  free(libc_p);

  assert_missing_symbol(handle, "mi_malloc");
  assert_missing_symbol(handle, "rust_eh_personality");
  dlclose(handle);
  return 0;
}
"""
    )
    return source


def main() -> int:
    cc = os.environ.get("CC") or shutil.which("cc") or shutil.which("gcc")
    if cc is None:
        raise SystemExit("no C compiler found; set CC")

    data = build_release_artifacts()
    with tempfile.TemporaryDirectory(prefix="rimalloc-dlopen-") as tmp:
        tmp_dir = pathlib.Path(tmp)
        staged = tmp_dir / RELEASE_DIR.name
        shutil.copytree(RELEASE_DIR, staged, ignore=shutil.ignore_patterns("build"))
        library = artifact_path(data, staged, "c-abi-cdylib")
        source = write_probe(tmp_dir / "probe")
        binary = source.parent / "dlopen_probe"
        subprocess.run(
            [
                cc,
                "-std=c11",
                "-I",
                str(staged / "include"),
                str(source),
                "-ldl",
                "-o",
                str(binary),
            ],
            cwd=source.parent,
            check=True,
        )
        subprocess.run([str(binary), str(library)], cwd=source.parent, check=True)
    print("ok: focused dlopen/dlsym C ABI checks passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
