#!/usr/bin/env python3
"""Run sustained release-thread stress against the c-abi artifact."""

from __future__ import annotations

import os
import pathlib
import shutil
import subprocess
import sys


ROOT = pathlib.Path(__file__).resolve().parents[1]
BUILD_DIR = ROOT / "target/release-thread-stress"

PROBE = r"""
#include <rimalloc.h>

#include <pthread.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#define STRESS_THREADS 8
#define STRESS_WAVES 5
#define STRESS_SLOTS 128
#define STRESS_INCOMING 32
#define STRESS_ROUNDS 4096
#define ABANDONED_BLOCKS 256

struct stress_arg {
  void* incoming[STRESS_INCOMING];
  size_t id;
  int ok;
};

struct abandoned_arg {
  rimalloc_heap_t* heap;
  void* blocks[ABANDONED_BLOCKS];
  int allocated;
};

static int check_block(void* p, size_t size, size_t alignment) {
  if (p == NULL) return 0;
  if (!rimalloc_owns(p)) return 0;
  if (rimalloc_usable_size(p) < size) return 0;
  if (alignment != 0 && ((uintptr_t)p % alignment) != 0) return 0;
  return 1;
}

static int churn_allocations(size_t id, size_t rounds) {
  void* slots[STRESS_SLOTS];
  memset(slots, 0, sizeof(slots));
  int ok = 1;

  for (size_t round = 0; round < rounds; round++) {
    size_t slot = (round * 19 + id * 7) % STRESS_SLOTS;
    if (slots[slot] != NULL) {
      if ((round % 4) == 0) {
        size_t new_size = 1 + ((round * 31 + id * 17) % 16384);
        void* resized = rimalloc_realloc(slots[slot], new_size, 0);
        if (!check_block(resized, new_size, 0)) {
          ok = 0;
          rimalloc_free(resized);
          slots[slot] = NULL;
        } else {
          slots[slot] = resized;
        }
      } else {
        rimalloc_free(slots[slot]);
        slots[slot] = NULL;
      }
    } else {
      size_t size = 1 + ((round * 41 + id * 29) % 32768);
      void* p = NULL;
      size_t alignment = 0;
      switch (round % 5) {
        case 0:
          p = rimalloc_alloc(size, 0);
          break;
        case 1:
          p = rimalloc_zalloc(size, 0);
          break;
        case 2:
          alignment = (size_t)16 << ((round + id) % 4);
          p = rimalloc_alloc(size, alignment);
          break;
        case 3:
          p = rimalloc_realloc(NULL, size, 0);
          break;
        default:
          alignment = 64;
          p = rimalloc_zalloc(size, alignment);
          break;
      }
      if (!check_block(p, size, alignment)) {
        ok = 0;
        rimalloc_free(p);
      } else {
        slots[slot] = p;
      }
    }

    if ((round % 257) == 0) {
      rimalloc_collect(false);
    }
  }

  for (size_t i = 0; i < STRESS_SLOTS; i++) {
    rimalloc_free(slots[i]);
  }
  rimalloc_collect(true);
  return ok;
}

static void* stress_worker(void* arg) {
  struct stress_arg* result = (struct stress_arg*)arg;
  result->ok = 1;

  for (size_t i = 0; i < STRESS_INCOMING; i++) {
    if (result->incoming[i] == NULL || !rimalloc_owns(result->incoming[i])) {
      result->ok = 0;
    }
    rimalloc_free(result->incoming[i]);
    result->incoming[i] = NULL;
  }

  if (!churn_allocations(result->id, STRESS_ROUNDS)) {
    result->ok = 0;
  }

  void* p = rimalloc_alloc(128 + result->id, 0);
  if (!check_block(p, 128 + result->id, 0)) {
    result->ok = 0;
  }
  rimalloc_free_sized(p, 128 + result->id, 0);
  return NULL;
}

static void* abandoned_worker(void* arg) {
  struct abandoned_arg* result = (struct abandoned_arg*)arg;
  result->allocated = 1;
  for (size_t i = 0; i < ABANDONED_BLOCKS; i++) {
    size_t size = 64 + ((i % 8) * 32);
    result->blocks[i] = rimalloc_heap_alloc(result->heap, size, 0);
    if (result->blocks[i] == NULL || !rimalloc_owns(result->blocks[i])) {
      result->allocated = 0;
    }
  }
  return NULL;
}

static int run_same_thread_stress(void) {
  return churn_allocations(1009, STRESS_ROUNDS * 2);
}

static int run_cross_thread_and_lifecycle_stress(void) {
  int all_started = 1;
  int all_workers = 1;

  for (size_t wave = 0; wave < STRESS_WAVES; wave++) {
    pthread_t threads[STRESS_THREADS];
    struct stress_arg args[STRESS_THREADS];
    size_t started = 0;
    memset(threads, 0, sizeof(threads));
    memset(args, 0, sizeof(args));

    for (size_t t = 0; t < STRESS_THREADS; t++) {
      args[t].id = t + (wave * STRESS_THREADS);
      for (size_t i = 0; i < STRESS_INCOMING; i++) {
        size_t size = 1 + (((wave + 1) * (t + 3) * (i + 5)) % 4096);
        args[t].incoming[i] = rimalloc_alloc(size, 0);
        if (!check_block(args[t].incoming[i], size, 0)) {
          all_workers = 0;
        }
      }
      if (pthread_create(&threads[t], NULL, stress_worker, &args[t]) == 0) {
        started++;
      } else {
        all_started = 0;
        all_workers = 0;
        for (size_t i = 0; i < STRESS_INCOMING; i++) {
          rimalloc_free(args[t].incoming[i]);
        }
      }
    }

    if (started != STRESS_THREADS) {
      all_started = 0;
    }
    for (size_t t = 0; t < started; t++) {
      if (pthread_join(threads[t], NULL) != 0 || !args[t].ok) {
        all_workers = 0;
      }
    }
    rimalloc_collect(true);
  }

  return all_started && all_workers;
}

static int run_abandoned_reclaim_stress(void) {
  rimalloc_heap_t* heap = rimalloc_heap_new();
  if (heap == NULL) {
    return 0;
  }

  struct abandoned_arg abandoned;
  memset(&abandoned, 0, sizeof(abandoned));
  abandoned.heap = heap;
  pthread_t thread;
  int started = pthread_create(&thread, NULL, abandoned_worker, &abandoned) == 0;
  int joined = started && pthread_join(thread, NULL) == 0;

  void* reclaimed = rimalloc_heap_alloc(heap, 96, 16);
  int reclaim_ok = reclaimed != NULL && rimalloc_owns(reclaimed);

  for (size_t i = 0; i < ABANDONED_BLOCKS; i++) {
    rimalloc_free(abandoned.blocks[i]);
  }
  rimalloc_free(reclaimed);
  rimalloc_heap_destroy(heap);

  return started && joined && abandoned.allocated && reclaim_ok;
}

static int run_stats_check(void) {
  rimalloc_stats_t before;
  rimalloc_stats_t after;
  int before_ok = rimalloc_stats(&before);

  void* p = rimalloc_alloc(8192, 0);
  if (!check_block(p, 8192, 0)) {
    rimalloc_free(p);
    return 0;
  }
  rimalloc_free_sized(p, 8192, 0);
  rimalloc_collect(true);

  int after_ok = rimalloc_stats(&after);
  return before_ok && after_ok &&
         after.peak_reserved_bytes >= after.reserved_bytes &&
         after.peak_committed_bytes >= after.committed_bytes;
}

int main(void) {
  int same_thread = run_same_thread_stress();
  int cross_thread = run_cross_thread_and_lifecycle_stress();
  int abandoned = run_abandoned_reclaim_stress();
  int stats = run_stats_check();
  if (!(same_thread && cross_thread && abandoned && stats)) {
    fprintf(stderr,
            "release thread stress failed: same_thread=%d cross_thread=%d abandoned=%d stats=%d\n",
            same_thread,
            cross_thread,
            abandoned,
            stats);
    return 1;
  }
  return 0;
}
"""


def run(
    cmd: list[str],
    *,
    cwd: pathlib.Path = ROOT,
    env: dict[str, str] | None = None,
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        cmd,
        cwd=cwd,
        env=env,
        check=True,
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
    ext = ".dylib" if sys.platform == "darwin" else ".so"
    return target_dir / "release" / f"librimalloc{ext}"


def compile_probe(compiler: str, cdylib: pathlib.Path) -> pathlib.Path:
    probe_dir = BUILD_DIR / "probe"
    probe_dir.mkdir(parents=True, exist_ok=True)
    source = probe_dir / "release_thread_stress.c"
    binary = probe_dir / "release_thread_stress"
    source.write_text(PROBE)
    cmd = [
        compiler,
        "-std=c11",
        "-I",
        str(ROOT / "include"),
        str(source),
        str(cdylib),
        "-Wl,-rpath," + str(cdylib.parent),
        "-pthread",
    ]
    if sys.platform == "linux":
        cmd.extend(["-ldl", "-lm"])
    cmd.extend(["-o", str(binary)])
    run(cmd)
    return binary


def run_probe(binary: pathlib.Path, cdylib: pathlib.Path) -> None:
    env = dict(os.environ)
    if sys.platform == "linux":
        ld_library_path = str(cdylib.parent)
        if env.get("LD_LIBRARY_PATH"):
            ld_library_path = ld_library_path + os.pathsep + env["LD_LIBRARY_PATH"]
        env["LD_LIBRARY_PATH"] = ld_library_path
    run([str(binary)], env=env)


def main() -> int:
    if sys.platform not in ("linux", "darwin"):
        raise SystemExit("release thread stress requires Linux or macOS")

    shutil.rmtree(BUILD_DIR, ignore_errors=True)
    BUILD_DIR.mkdir(parents=True, exist_ok=True)

    cdylib = build_c_abi_cdylib()
    probe = compile_probe(cc(), cdylib)
    run_probe(probe, cdylib)
    print("ok: release c-abi thread stress passed")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except subprocess.CalledProcessError as err:
        sys.stderr.write(err.stdout or "")
        sys.stderr.write(err.stderr or "")
        raise
