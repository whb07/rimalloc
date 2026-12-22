"""Check who the recorder says allocated what against a program that knows."""
import contextlib
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

import bench
import callers
import heapview
import test_heapview as known

PROGRAM = r"""
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define FUNCTION __attribute__((noinline))
static void* kept[40000];
static int count;
static pthread_barrier_t done;

FUNCTION static void* keep(void* block) { memset(block, 'k', 8); return kept[count++] = block; }
FUNCTION static void small(void) { for (int i = 0; i < 30000; i++) keep(malloc(100)); }
FUNCTION static void* large(void) { return keep(calloc(1, 300000)); }
FUNCTION static void aligned(void) { void* block; for (int i = 0; i < 50; i++) keep(posix_memalign(&block, 256, 3000) ? NULL : block); }
FUNCTION static void* first(void) { return malloc(1000); }
FUNCTION static void* grown(void* block) { return keep(realloc(block, 50000)); }
FUNCTION static void freed(void) { for (int i = 0; i < 20000; i++) free(malloc(200 + i % 5000)); }
FUNCTION static void failed(void* block) { if (realloc(block, (size_t)1 << 62)) abort(); }

/* Blocks go round between threads, so that most are freed by another thread than allocated them. */
static _Atomic(void*) shared[1024];
FUNCTION static void* exchange(void* seed) {
  unsigned state = (unsigned)(size_t)seed;
  for (int i = 0; i < 100000; i++) free(__atomic_exchange_n((void**)&shared[rand_r(&state) % 1024], malloc(8 + rand_r(&state) % 900), __ATOMIC_ACQ_REL));
  return NULL;
}

int main(int argc, char** argv) {
  (void)argv;
  static char output[4096], input[64];
  setvbuf(stdout, output, _IOFBF, sizeof output);
  setvbuf(stdin, input, _IOFBF, sizeof input);
  pthread_t threads[8];
  small();
  void* big = large();
  aligned();
  failed(big);
  grown(first());
  freed();
  for (size_t i = 0; i < 8; i++) pthread_create(&threads[i], NULL, exchange, (void*)(i + 1));
  for (int i = 0; i < 8; i++) pthread_join(threads[i], NULL);
  for (int i = 0; i < 1024; i++) free(shared[i]);
  printf("%p\n", big);
  fflush(stdout);
  if (argc > 1) abort();
  getchar();
  return 0;
}
"""
HELD = {"small": (30000, 100), "large": (1, 300000), "aligned": (50, 3000), "grown": (1, 50000)}


@unittest.skipUnless(sys.platform == "linux", "uses LD_PRELOAD and /proc")
class Recorded(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        directory = tempfile.TemporaryDirectory()
        cls.addClassCleanup(directory.cleanup)
        cls.directory = Path(directory.name)
        cls.program = known.compile_c(cls.directory, "program", PROGRAM)
        cls.library = f"{callers.build()}:{bench.build(bench.default_jobs(), harness=False)['rust_library']}"

    def look(self, interval: int) -> tuple[dict[str, dict], list[str], str]:
        """What each function holds, an explanation of the large block, and its address."""
        with known.started(self.program, library=self.library, HEAPVIEW_INTERVAL=str(interval)) as (process, line):
            sample = heapview.Viewer(process.pid, True).sample()
            callers.resolve([sample])
            with contextlib.closing(heapview.LiveMemory(process.pid)) as memory:
                explained = heapview.explain(heapview.open_reader(memory), int(line, 16))
        self.assertEqual(sample["callers"]["dropped"], 0)
        functions = {}
        for frames, stack in callers.by_stack(sample).items():
            function = frames[0].split(" ")[0]
            self.assertNotIn(function, functions)
            functions[function] = stack
        return functions, explained, line.strip()

    def test_every_block_is_attributed_exactly(self):
        functions, explained, address = self.look(1)
        for name, (blocks, size) in HELD.items():
            stack = functions.pop(name)
            self.assertEqual((stack["blocks"], stack["variance"]), (blocks, 0), name)
            self.assertEqual(len(stack["sizes"]), 1)
            self.assertGreaterEqual(stack["bytes"], blocks * size)
        # What was freed, by whichever thread, or reallocated is gone. The C library holds a little.
        self.assertFalse({"first", "freed", "exchange", "failed"} & set(functions), functions)
        self.assertLess(sum(stack["bytes"] for stack in functions.values()), 20000)
        self.assertEqual(explained[0], f"{address}: in use")
        self.assertEqual([line.split()[0] for line in explained[explained.index("  allocated by") + 1:]], ["large", "main"])

    def test_estimates_are_close(self):
        expected = 30000 * 112
        estimates, stated = [], []
        for _ in range(6):
            functions, _, _ = self.look(8192)
            self.assertGreater(functions["large"]["blocks"], .99)  # always recorded, so it stands for itself
            estimates.append(functions["small"]["bytes"])
            stated.append(functions["small"]["variance"] ** .5 / expected)
            self.assertLess(functions["large"]["variance"] ** .5 / 300000, .01)
            self.assertFalse({"first", "freed", "exchange"} & set(functions))
        # One block in 82 is recorded, about 370 of them, so an estimate is typically off by 5%, and says so.
        self.assertTrue(all(.04 < error < .07 for error in stated), stated)
        self.assertLess(abs(sum(estimates) / len(estimates) / expected - 1), .1, estimates)
        self.assertGreater(len(set(estimates)), 1)

    @unittest.skipUnless(shutil.which("gdb"), "needs gdb to write a core dump")
    def test_core_dumps_have_the_callers(self):
        core = self.directory / "core"
        output = subprocess.run(
            ["gdb", "-nx", "-batch", "-ex", "set startup-with-shell off", "-ex", f"set environment LD_PRELOAD {self.library}",
             "-ex", "set environment HEAPVIEW_INTERVAL 1", "-ex", "run stop", "-ex", f"gcore {core}", "-ex", "kill", str(self.program)],
            stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=60).stdout
        address = next(line for line in output.splitlines() if line.startswith("0x") and " " not in line)
        with contextlib.closing(heapview.CoreMemory(core)) as memory:
            explained = heapview.explain(heapview.open_reader(memory), int(address, 16))
        self.assertIn("  allocated by", explained)
        self.assertTrue(explained[explained.index("  allocated by") + 1].startswith("    large"), explained)

    @unittest.skipUnless(shutil.which("c++"), "needs a C++ compiler")
    def test_cplusplus_operators_are_recorded(self):
        source = self.directory / "operators.cpp"
        source.write_text("#include <cstdio>\n#include <new>\n#include <string>\n#include <vector>\n"
                          "struct alignas(64) Wide { char data[128]; };\n"
                          "__attribute__((noinline)) void* vectors() { return new std::vector<std::string>(500, std::string(700, 'x')); }\n"
                          "__attribute__((noinline)) void* wide() { return new Wide[30]; }\n"
                          "__attribute__((noinline)) void gone() { delete new Wide; delete[] new int[900]; delete new (std::nothrow) std::string(99, 'y'); }\n"
                          "void* volatile kept[2];\n"
                          "int main() { kept[0] = vectors(); kept[1] = wide(); gone();\n"
                          "  try { kept[0] = operator new(size_t(1) << 62); } catch (std::bad_alloc&) { std::puts(\"caught\"); }\n"
                          "  std::fflush(stdout); std::getchar(); }\n")
        program = self.directory / "operators"
        subprocess.run(["c++", "-O1", source, "-o", program], check=True)
        with known.started(program, library=self.library, HEAPVIEW_INTERVAL="1") as (process, line):
            self.assertEqual(line, "caught\n")
            sample = heapview.Viewer(process.pid, True).sample()
        callers.resolve([sample])
        held = {}
        for frames, stack in callers.by_stack(sample).items():
            function = next((name.split("(")[0] for name in frames if name.startswith(("vectors", "wide", "gone"))), None)
            held[function] = held.get(function, 0) + stack["blocks"]
        self.assertEqual({name: held.get(name) for name in ("vectors", "wide", "gone")}, {"vectors": 502, "wide": 1, "gone": None})

    def test_a_forked_child_can_allocate(self):
        """A child must not inherit the recorder's lock from a thread that it does not have."""
        script = ("import os, threading\n"
                  "threading.Thread(target=lambda: [bytes(5000) for _ in iter(int, 1)], daemon=True).start()\n"
                  "for _ in range(100):\n"
                  "    child = os.fork()\n"
                  "    if not child: x = [bytes(600) for _ in range(50)]; os._exit(0)\n"
                  "    os.waitpid(child, 0)\n"
                  "os._exit(0)\n")
        subprocess.run([sys.executable, "-W", "ignore", "-c", script], check=True, timeout=30, env={
            **os.environ, "LD_PRELOAD": self.library, "HEAPVIEW_INTERVAL": "1", "PYTHONMALLOC": "malloc"})


class Text(unittest.TestCase):
    def test_call_stacks_start_at_the_one_that_wanted_memory(self):
        self.assertEqual(callers.interesting(["operator new(unsigned long)", "std::allocator<int>::allocate(unsigned long)", "parse at a.cpp:3",
                                              "std::sort", "main", "__libc_start_call_main at x.c:58", "_start"]), ["parse at a.cpp:3", "std::sort", "main"])
        self.assertEqual(callers.interesting(["__rust_alloc", "alloc::raw_vec::finish_grow", "app::load"]), ["app::load"])
        self.assertEqual(callers.interesting(["operator new(unsigned long)"]), ["operator new(unsigned long)"])

    def test_a_program_is_not_lost_among_library_functions(self):
        self.assertEqual(callers.condense(["<u8 as alloc::vec::spec::S>::from_elem", "alloc::vec::from_elem", "r::fill at r.rs:3", "r::run",
                                           "std::rt::lang_start", "main"]),
                         ["alloc::vec::from_elem (and 1 inside it)", "r::fill at r.rs:3", "r::run", "std::rt::lang_start", "main"])

    @unittest.skipUnless(sys.platform == "linux" and shutil.which("strip"), "needs ELF files and strip")
    def test_stripped_libraries_do_not_give_wrong_names(self):
        with tempfile.TemporaryDirectory() as directory:
            library = Path(directory) / "library.so"
            (Path(directory) / "a.c").write_text("int exported(int x) { return x * 3; }\n"
                                                 "static __attribute__((noinline, used)) int hidden(int x) { return x / 7; }\n")
            subprocess.run(["cc", "-O1", "-shared", "-fPIC", Path(directory) / "a.c", "-o", library], check=True)
            places = {line.split()[2]: int(line.split()[0], 16) for line in subprocess.run(
                ["nm", library], capture_output=True, text=True, check=True).stdout.splitlines() if line.endswith(("exported", "hidden"))}
            offset = next(offset for offset in range(0, 1 << 16) if callers.file_address(str(library), offset) == places["exported"])
            mapping = [(0x10000, 0x20000, offset, str(library))]
            inside = {name: 0x10000 + place - places["exported"] + 2 for name, place in places.items()}
            self.assertEqual(callers.name_addresses(set(inside.values()), mapping),
                             {address: [f"{name} (library.so)"] for name, address in inside.items()})
            subprocess.run(["strip", "-s", library], check=True)
            named = callers.name_addresses(set(inside.values()), mapping)
            self.assertEqual(named[inside["exported"]], ["exported (library.so)"])
            self.assertRegex(named[inside["hidden"]][0], r"^library\.so\+0x")

    def test_addresses_without_names_say_where_they_are(self):
        self.assertEqual(callers.name_addresses({0x5010}, [(0x5000, 0x6000, 0x2000, "/nonexistent/lib.so")]), {0x5010: ["lib.so+0x200f"]})
        self.assertEqual(callers.name_addresses({0x5010}, []), {0x5010: ["0x5010"]})


if __name__ == "__main__":
    unittest.main()
