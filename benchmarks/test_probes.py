"""Check the probes in src/pal/probe.rs with gdb, which needs no root, against what a program knows it did."""
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import unittest

import bench
import test_heapview as known

PROGRAM = r"""
#define _GNU_SOURCE
#include <dlfcn.h>
#include <malloc.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

enum { COUNT = 20000 };
static char* blocks[COUNT];

static void* fill(void* unused) {
  for (int i = 0; i < COUNT; i++) blocks[i] = memset(malloc(1000), 1, 1000);
  return NULL;
}

int main(void) {
  struct { uint64_t reserved, peak_reserved, committed, peak_committed, pages, abandoned, arenas; } stats;
  void (*collect)(_Bool) = (void (*)(_Bool))dlsym(RTLD_DEFAULT, "rimalloc_collect");
  void (*count)(void*) = (void (*)(void*))dlsym(RTLD_DEFAULT, "rimalloc_stats");
  pthread_t thread;
  setvbuf(stdout, NULL, _IONBF, 0); /* or it allocates a buffer after the count */
  pthread_create(&thread, NULL, fill, NULL);
  pthread_join(thread, NULL);
  size_t usable = malloc_usable_size(blocks[0]);
  uintptr_t kept = (uintptr_t)blocks[0];
  for (int i = 1; i < COUNT; i++) free(blocks[i]);
  blocks[1] = malloc(1000); /* takes over the page with the block that is left */
  if (malloc((size_t)-1 / 2 + 4096)) return 1;
  collect(1);
  count(&stats);
  printf("{\"kept\": %zu, \"usable\": %zu, \"pages\": %zu, \"arenas\": %zu, \"reserved\": %zu}\n",
         (size_t)kept, usable, (size_t)stats.pages, (size_t)stats.arenas, (size_t)stats.reserved);
  _Exit(0);
}
"""

# Runs inside gdb.
RECORD = r"""
import gdb, json
events = []
class Probe(gdb.Breakpoint):
    def __init__(self, name):
        super().__init__("-probe-stap rimalloc:" + name)
        self.name, self.silent = name, True
    def stop(self):
        count = int(gdb.parse_and_eval("$_probe_argc"))
        arguments = [int(gdb.parse_and_eval(f"$_probe_arg{i}")) % 2**64 for i in range(count)]
        events.append([self.name, gdb.selected_thread().ptid[1], arguments])
        return False
gdb.execute("set breakpoint pending on")
gdb.execute("set startup-with-shell off")
for name in NAMES:
    Probe(name)
gdb.execute("run")
with open(OUTPUT, "w") as file:
    json.dump(events, file)
"""


def notes(library: Path) -> dict[str, int]:
    """The probes in a file, with how many arguments each has."""
    text = subprocess.run(["readelf", "-nW", library], capture_output=True, text=True, check=True).stdout
    found = re.findall(r"Provider: rimalloc\s+Name: (\w+)\s+Location: \w+, Base: (\w+), .*\s+Arguments: (.*)", text)
    assert all(int(base, 16) for _, base, _ in found), "tracers need the base to find a probe in a moved file"
    return {name: len(arguments.split()) for name, _, arguments in found}


@unittest.skipUnless(sys.platform == "linux" and shutil.which("gdb"), "reads the probes with gdb")
class Probes(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        directory = tempfile.TemporaryDirectory()
        cls.addClassCleanup(directory.cleanup)
        root = Path(directory.name)
        library = bench.build(bench.default_jobs(), harness=False)["rust_library"]
        cls.notes = notes(library)
        program = known.compile_c(root, "program", PROGRAM)
        (root / "record.py").write_text(f"NAMES, OUTPUT = {list(cls.notes)!r}, {str(root / 'events')!r}\n{RECORD}")
        output = subprocess.run(
            ["gdb", "-nx", "-batch", "-iex", "set debuginfod enabled off", "-ex", f"set environment LD_PRELOAD {library}",
             "-x", root / "record.py", program], capture_output=True, text=True, timeout=60).stdout
        cls.program = json.loads(re.search(r"^\{.*\}$", output, re.MULTILINE)[0])
        cls.events = json.loads((root / "events").read_text())

    def seen(self, name: str) -> list[list[int]]:
        return [arguments for event, _, arguments in self.events if event == name]

    def test_every_declared_probe_is_in_the_library(self):
        source = (bench.ROOT / "src/pal/probe.rs").read_text()
        declared = re.findall(r"^    (\w+)\(([\w, ]+)\);$", source, re.MULTILINE)
        self.assertEqual(self.notes, {name: len(arguments.split(",")) for name, arguments in declared})

    def test_the_script_uses_probes_that_exist(self):
        script = (bench.ROOT / "benchmarks/trace.bt").read_text()
        used = {}
        for heads, body in re.findall(r"^usdt:\$1:rimalloc:(\w+)[^{]*(\{.*?\})$", script, re.MULTILINE | re.DOTALL):
            used[heads] = max([int(n) + 1 for n in re.findall(r"\barg(\d)", body)], default=0)
        self.assertGreater(len(used), 5)
        for name, arguments in used.items():
            self.assertLessEqual(arguments, self.notes[name], name)

    def test_pages_and_arenas_add_up(self):
        self.assertEqual(len(self.seen("page_new")) - len(self.seen("page_free")), self.program["pages"])
        self.assertEqual(len(self.seen("arena_new")), self.program["arenas"])
        # The rest is the allocator's own.
        self.assertLessEqual(sum(size for _, size in self.seen("arena_new")), self.program["reserved"])
        kept, usable = self.program["kept"], self.program["usable"]
        self.assertTrue(any(start <= kept < start + size for start, size in self.seen("arena_new")))
        self.assertIn(usable, [block for start, block, size in self.seen("page_new") if start <= kept < start + size])

    def test_pages_change_owner(self):
        abandoned = [event for event in self.seen("page_abandon") if event[1] == self.program["usable"]]
        self.assertTrue(abandoned)
        for _, _, used, reserved in abandoned:
            self.assertTrue(0 < used <= reserved)
        reclaimed = [event for event in self.seen("page_reclaim") if event[1] == self.program["usable"]]
        self.assertLessEqual({start for start, *_ in reclaimed}, {start for start, *_ in abandoned})
        start, _, used, on_free = reclaimed[-1]
        self.assertTrue(start <= self.program["kept"] < start + 65536)
        self.assertEqual((used, on_free), (1, 0))

    def test_waits_have_a_beginning_and_an_end(self):
        for what in ("purge", "huge_pages"):
            waiting = {}
            for name, thread, arguments in self.events:
                if name == f"{what}_begin":
                    self.assertNotIn(thread, waiting)
                    waiting[thread] = arguments
                elif name == f"{what}_end":
                    self.assertEqual(waiting.pop(thread), arguments)
            self.assertFalse(waiting)
        self.assertTrue(self.seen("purge_begin"))
        if "[never]" not in Path("/sys/kernel/mm/transparent_hugepage/enabled").read_text():
            self.assertEqual(len(self.seen("huge_pages_begin")), 1)

    def test_errors_have_their_kind(self):
        self.assertEqual({kind for kind, in self.seen("error")}, {2, 3})


if __name__ == "__main__":
    unittest.main()
