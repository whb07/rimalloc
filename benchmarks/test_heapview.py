"""Check the viewer against a program whose allocations are known exactly."""
import contextlib
import os
from pathlib import Path
import shutil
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
#include <signal.h>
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

static void* free_it(void* block) {
  free(block);
  return NULL;
}

/* Blocks in every state, of a size nothing else uses: 12 of them fill a page. */
static void report_addresses(void) {
  pthread_t other;
  char* blocks[8];
  for (int i = 0; i < 8; i++) blocks[i] = memset(malloc(5000), 'a' + i, 5000);
  free(blocks[2]);
  pthread_create(&other, NULL, free_it, blocks[5]);
  pthread_join(other, NULL);
  size_t usable = malloc_usable_size(blocks[0]);
  printf("address %p in use\n", (void*)(blocks[1] + 100));
  printf("address %p free\n", (void*)blocks[2]);
  printf("address %p freed by another thread\n", (void*)blocks[5]);
  printf("address %p never handed out\n", (void*)(blocks[0] + 11 * usable));
  printf("address %p not memory that rimalloc manages\n", (void*)&other);
}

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

int main(int argc, char** argv) {
  (void)argv;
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
  report_addresses();
  printf("ready\n");
  fflush(stdout);
  if (argc > 1) raise(SIGTRAP);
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

    @contextlib.contextmanager
    def running(self, library: Path):
        """The program, holding its blocks, and what it printed about them."""
        with subprocess.Popen([self.program], env={**os.environ, "LD_PRELOAD": str(library)},
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as process:
            try:
                yield process.pid, list(iter(process.stdout.readline, "ready\n"))
            finally:
                process.communicate("\n", timeout=10)
            self.assertEqual(process.returncode, 0)

    def look(self, library: Path, freeze: bool) -> tuple[list[list[str]], dict]:
        with self.running(library) as (pid, lines):
            sample = heapview.Viewer(pid, freeze).sample()
        self.assertIsNotNone(sample)
        return held_blocks(lines), sample

    def check_blocks(self, held: list[list[str]], sample: dict) -> None:
        self.assertEqual(len(held), 7)
        for who, usable, count in held:
            row = sample["sizes"][int(usable)]
            self.assertEqual(row["in_use"], int(usable) * int(count), (who, usable))
            self.assertLessEqual(row["in_use"], row["touched"])
            self.assertLessEqual(row["touched"], row["handed_out"])
        self.assertEqual(sample["skipped"], 0)
        # Found by walking the arenas and lists; counted by the allocator.
        self.assertEqual(sample["total"]["pages"], sample["counters"]["pages.current"])

    def check_addresses(self, reader: heapview.Reader, lines: list[str]) -> None:
        reported = [line.split(maxsplit=2)[1:] for line in lines if line.startswith("address")]
        self.assertEqual(len(reported), 5)
        for address, state in reported:
            answer = heapview.explain(reader, int(address, 16))
            self.assertTrue(answer[0].startswith(f"{address}: {state.strip()}"), answer)
        used = "\n".join(heapview.explain(reader, int(reported[0][0], 16)))
        self.assertIn("the address is 100 bytes into it", used)
        self.assertIn("6262626262626262", used)  # what the program wrote there

    def test_every_block_is_reported_exactly(self):
        for name, library in self.libraries.items():
            for freeze in (False, True):
                with self.subTest(library=name, freeze=freeze):
                    self.check_blocks(*self.look(library, freeze))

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


    def test_addresses_are_explained(self):
        with self.running(self.libraries["built"]) as (pid, lines):
            with contextlib.closing(heapview.LiveMemory(pid)) as memory:
                self.check_addresses(heapview.open_reader(memory), lines)

    @unittest.skipUnless(shutil.which("gdb"), "needs gdb to write a core dump")
    def test_a_core_dump_shows_the_same(self):
        core = Path(self.directory.name) / "core"
        library = self.libraries["stripped and renamed"]
        output = subprocess.run(
            ["gdb", "-nx", "-batch", "-ex", "set startup-with-shell off", "-ex", f"set environment LD_PRELOAD {library}",
             "-ex", "run stop", "-ex", f"gcore {core}", "-ex", "kill", str(self.program)],
            stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=60).stdout
        self.assertTrue(core.is_file(), output)
        lines = [line for line in output.splitlines()
                 if line.startswith(("main ", "heap ", "stay ", "leave ", "address "))]
        with contextlib.closing(heapview.CoreMemory(core)) as memory:
            reader = heapview.open_reader(memory)
            self.check_blocks(held_blocks(lines), heapview.describe(reader))
            self.check_addresses(reader, lines)
            # Another build in the library's place must not be read as if it were this one.
            original = library.read_bytes()
            self.addCleanup(library.write_bytes, original)
            library.write_bytes(original[:64] + b"other build" + original[75:])
            with self.assertRaisesRegex(heapview.ViewError, "has changed"):
                memory.check_unchanged(str(library))


def held_blocks(lines: list[str]) -> list[list[str]]:
    return [line.split() for line in lines if not line.startswith("address")]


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
