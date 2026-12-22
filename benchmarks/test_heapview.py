"""Check the viewer against a program whose allocations are known exactly."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

import bench
import heapview

PROGRAM = r"""
#define _GNU_SOURCE
#include <dlfcn.h>
#include <malloc.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

/* Allocate `count` blocks, free every `drop`-th, and report what is left. */
static void hold(const char* who, size_t size, int count, int drop) {
  size_t usable = 0;
  int held = 0;
  for (int i = 0; i < count; i++) {
    char* block = malloc(size);
    block[0] = 1;
    usable = malloc_usable_size(block);
    if (drop && i % drop == 0) free(block); else held++;
  }
  printf("%s %zu %d\n", who, usable, held);
}

static void hold_in_second_heap(size_t size, int count) {
  void* (*create)(void) = (void* (*)(void))dlsym(RTLD_DEFAULT, "rimalloc_heap_new");
  void* (*allocate)(void*, size_t, size_t) = (void* (*)(void*, size_t, size_t))dlsym(RTLD_DEFAULT, "rimalloc_heap_alloc");
  void* heap = create();
  size_t usable = 0;
  for (int i = 0; i < count; i++) usable = malloc_usable_size(allocate(heap, size, 0));
  printf("heap %zu %d\n", usable, count);
}

static pthread_barrier_t holding, done;

static void* stay(void* unused) {
  hold("stay", 40000, 50, 0);
  pthread_barrier_wait(&holding);
  pthread_barrier_wait(&done);
  return unused;
}

static void* leave(void* unused) {
  hold("leave", 7000, 300, 0);
  return unused;
}

int main(void) {
  pthread_t staying, leaving;
  static char output[4096];
  setvbuf(stdout, output, _IOFBF, sizeof output);
  pthread_barrier_init(&holding, NULL, 2);
  pthread_barrier_init(&done, NULL, 2);
  hold("main", 1500, 5000, 2);
  hold("main", 200000, 20, 0);
  hold("main", 30u << 20, 2, 0);
  hold("main", (size_t)3 << 30, 1, 0);
  hold_in_second_heap(3500, 70);
  pthread_create(&leaving, NULL, leave, NULL);
  pthread_join(leaving, NULL);
  pthread_create(&staying, NULL, stay, NULL);
  pthread_barrier_wait(&holding);
  printf("ready\n");
  fflush(stdout);
  getchar();
  pthread_barrier_wait(&done);
  pthread_join(staying, NULL);
  return 0;
}
"""


@unittest.skipUnless(sys.platform == "linux", "the viewer reads /proc")
class KnownProgram(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.directory = tempfile.TemporaryDirectory()
        cls.addClassCleanup(cls.directory.cleanup)
        root = Path(cls.directory.name)
        cls.program = root / "program"
        (root / "program.c").write_text(PROGRAM)
        subprocess.run(["cc", "-O1", "-fno-builtin", "-pthread", root / "program.c", "-o", cls.program, "-ldl"], check=True)
        library = Path(os.environ.get("HEAPVIEW_LIBRARY") or bench.build(bench.default_jobs(), harness=False)["rust_library"])
        stripped = root / "librenamed.so"
        subprocess.run(["strip", "-s", library, "-o", stripped], check=True)
        cls.libraries = {"built": library, "stripped and renamed": stripped}

    def look(self, library: Path, freeze: bool) -> tuple[list[list[str]], dict]:
        environment = {**os.environ, "LD_PRELOAD": str(library)}
        with subprocess.Popen([self.program], env=environment, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              text=True) as process:
            try:
                held = [line.split() for line in iter(process.stdout.readline, "ready\n")]
                sample = heapview.Viewer(process.pid, freeze).sample()
            finally:
                process.communicate("\n", timeout=10)
            self.assertEqual(process.returncode, 0)
        self.assertIsNotNone(sample)
        return held, sample

    def test_every_block_is_reported_exactly(self):
        for name, library in self.libraries.items():
            for freeze in (False, True):
                with self.subTest(library=name, freeze=freeze):
                    held, sample = self.look(library, freeze)
                    self.assertEqual(len(held), 7)
                    for who, usable, count in held:
                        row = sample["sizes"][int(usable)]
                        self.assertEqual(row["in_use"], int(usable) * int(count), (who, usable))
                        self.assertLessEqual(row["in_use"], row["touched"])
                        self.assertLessEqual(row["touched"], row["handed_out"])
                    self.assertEqual(sample["skipped"], 0)
                    # Found by walking the arenas and lists; counted by the allocator.
                    self.assertEqual(sample["total"]["pages"], sample["counters"]["pages.current"])

    def test_blocks_belong_to_their_threads(self):
        held, sample = self.look(self.libraries["built"], True)
        size = {who: int(usable) * int(count) for who, usable, count in held if who in ("stay", "leave")}
        owners = {sample["names"].get(owner, "abandoned"): row for owner, row in sample["owners"].items()}
        abandoned = owners.pop("abandoned")
        self.assertEqual(sample["counters"]["pages_abandoned.current"], abandoned["pages"])
        # The thread that left holds nothing; the one that stayed also gave up its full pages.
        self.assertGreaterEqual(abandoned["in_use"], size["leave"])
        # The main thread owns pages in both heaps.
        self.assertEqual(sorted("heap" in name for name in owners), [False, False, True])
        stayed, = (row for name, row in owners.items() if f"({sample['pid']})" not in name)
        self.assertGreater(stayed["in_use"], 0)
        other = abandoned["in_use"] + stayed["in_use"] - size["leave"] - size["stay"]
        self.assertTrue(0 <= other < 4096, other)


class Records(unittest.TestCase):
    def test_impossible_page_records_are_counted_not_trusted(self):
        layout = heapview.Layout.__new__(heapview.Layout)
        layout.offsets = {"Page": {"start": 0, "used": 8, "capacity": 10, "reserved": 12, "block_size": 16}}
        layout.sizes = {"Page": 24}
        reader = heapview.Reader(None, layout)
        pack = reader.page_struct.pack
        self.assertEqual(reader.page(64, pack(4096, 1, 2, 3, 16))["used"], 1)
        for broken in ((4096, 3, 2, 3, 16), (4096, 1, 4, 3, 16), (4096, 1, 2, 3, 0), (0, 1, 2, 3, 16)):
            self.assertIsNone(reader.page(64, pack(*broken)))
        self.assertEqual(reader.skipped, 4)


if __name__ == "__main__":
    unittest.main()
