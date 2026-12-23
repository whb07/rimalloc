"""Check who the recorder says allocated what against a program that knows."""
import contextlib
import io
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

import callers
import heapview
import test_heapview as known

PROGRAM = r"""
#include <malloc.h>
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
FUNCTION static void paged(void) { keep(valloc(8192)); keep(pvalloc(8192)); }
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
  paged();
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
# Allocates from more different call stacks than the recorder keeps.
MANY = r"""
#include <stdio.h>
#include <stdlib.h>

#define FUNCTION __attribute__((noinline))
static void* kept[70000];
static int count;
FUNCTION static void left(int depth);
FUNCTION static void right(int depth);

FUNCTION static void go(int depth) {
  if (count == 70000) return;
  if (!depth) { kept[count++] = malloc(100); return; }
  left(depth - 1);
  right(depth - 1);
}

static void left(int depth) { go(depth); }
static void right(int depth) { go(depth); }

int main(void) {
  go(17);
  puts("ready");
  fflush(stdout);
  getchar();
  return 0;
}
"""
# Makes exactly these calls, one of them slow because of the library below, and answers for its child.
CALLS = r"""
#include <stdio.h>
#include <stdlib.h>
#include <sys/wait.h>
#include <unistd.h>

__attribute__((noinline)) static void* huge(void) { return malloc((size_t)3 << 30); }

int main(int argc, char** argv) {
  static char output[4096], input[64];
  setvbuf(stdout, output, _IOFBF, sizeof output);
  setvbuf(stdin, input, _IOFBF, sizeof input);
  int count = atoi(argv[1]);
  void* block = malloc(10);
  for (int i = 0; i < count; i++) block = realloc(block, 10 + i % 5000);
  for (int i = 0; i < 2 * count; i++) free(malloc(i % 3000));
  huge();
  if (argc > 2 && fork()) return wait(NULL), 0;
  if (argc > 2) for (int i = 0; i < 77; i++) malloc(5);
  printf("%d\n", getpid());
  fflush(stdout);
  getchar();
  return 0;
}
"""
# In front of the C library: large mappings take 30 ms.
SLOW_MMAP = r"""
#define _GNU_SOURCE
#include <dlfcn.h>
#include <sys/mman.h>
#include <unistd.h>

void* mmap(void* at, size_t size, int access, int flags, int file, off_t offset) {
  void* (*next)(void*, size_t, int, int, int, off_t) = dlsym(RTLD_NEXT, "mmap");
  if (size >= (size_t)3 << 30) usleep(30000);
  return next(at, size, access, flags, file, offset);
}
"""
HELD = {"small": (30000, 100), "large": (1, 300000), "aligned": (50, 3000), "paged": (2, 8192), "grown": (1, 50000)}


@unittest.skipUnless(sys.platform == "linux", "uses LD_PRELOAD and /proc")
class Recorded(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        directory = tempfile.TemporaryDirectory()
        cls.addClassCleanup(directory.cleanup)
        cls.directory = Path(directory.name)
        cls.program = known.compile_c(cls.directory, "program", PROGRAM)
        cls.calls = known.compile_c(cls.directory, "calls", CALLS)
        cls.many = known.compile_c(cls.directory, "many", MANY)
        cls.library = f"{callers.build()}:{heapview.build_library()}"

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

    def test_memory_beyond_the_recorders_limit_is_not_lost(self):
        with known.started(self.many, library=self.library, HEAPVIEW_INTERVAL="1") as (process, _):
            sample = heapview.Viewer(process.pid, True).sample()
        callers.resolve([sample])
        stacks, written = callers.by_stack(sample), io.StringIO()
        rest = stacks[()]
        self.assertTrue(70000 - (1 << 16) <= rest["blocks"] < 5000, rest)
        self.assertAlmostEqual(rest["bytes"], rest["blocks"] * 112, delta=20000)  # and the C library's
        self.assertAlmostEqual(sum(stack["bytes"] for stack in stacks.values()), sample["total"]["in_use"], delta=20000)
        with contextlib.redirect_stdout(written):
            callers.print_callers("By caller", sample)
        self.assertRegex(written.getvalue(), r"\n  7\.\d MB together; the pages have 7\.\d MB in use\n\n  0\.5 MB, \d+ blocks of 11\d bytes on average\n"
                                             r"    \(call stacks beyond the recorder's limit\)")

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
        output = known.dump_core(self.program, core, LD_PRELOAD=self.library, HEAPVIEW_INTERVAL=1, HEAPVIEW_SLOW=1)
        address = next(line for line in output.splitlines() if line.startswith("0x") and " " not in line)
        with contextlib.closing(heapview.CoreMemory(core)) as memory:
            explained = heapview.explain(heapview.open_reader(memory), int(address, 16))
        self.assertIn("  allocated by", explained)
        self.assertTrue(explained[explained.index("  allocated by") + 1].startswith("    large"), explained)
        text = self.view("--core", str(core))
        self.assertIn("Time in the allocator, by call", text)
        self.assertRegex(text, r"By caller, in use\n  3\.[78] MB together; the pages have 3\.[78] MB in use\n\n  3\.2 MB, 30000 blocks of 112 bytes\n    small")

    def view(self, *arguments) -> str:
        """What the viewer prints."""
        written = io.StringIO()
        with contextlib.redirect_stdout(written):
            self.assertEqual(heapview.main(list(arguments)), 0)
        return written.getvalue()

    def test_a_running_service_shows_its_slow_calls(self):
        with known.started(self.calls, "1000", library=self.library, HEAPVIEW_SLOW="1") as (process, _):
            text = self.view("--pid", str(process.pid))
        self.assertRegex(text, r"\n  reallocate  +1,000 ")
        self.assertRegex(text, r" s before the last look\n")

    @unittest.skipUnless(shutil.which("c++"), "needs a C++ compiler")
    def test_cplusplus_operators_are_recorded(self):
        source = self.directory / "operators.cpp"
        source.write_text("#include <cstdio>\n#include <new>\n#include <string>\n#include <vector>\n"
                          "struct alignas(64) Wide { char data[128]; };\n"
                          "__attribute__((noinline)) void* vectors() { return new std::vector<std::string>(500, std::string(700, 'x')); }\n"
                          "__attribute__((noinline)) void* wide() { return new Wide[30]; }\n"
                          "__attribute__((noinline)) void gone() { delete new Wide; delete[] new int[900]; delete new (std::nothrow) std::string(99, 'y'); }\n"
                          "void* volatile kept[2]; int* volatile last;\n"
                          "int main() { kept[0] = vectors(); kept[1] = wide(); gone();\n"
                          "  try { kept[0] = operator new(size_t(1) << 62); } catch (std::bad_alloc&) { std::puts(\"caught\"); }\n"
                          "  for (int i = 0; i < 5000; i++) { last = new int; delete last; }  // still timed after a call that threw\n"
                          "  std::fflush(stdout); std::getchar(); }\n")
        program = self.directory / "operators"
        subprocess.run(["c++", "-O1", source, "-o", program], check=True)
        with known.started(program, library=self.library, HEAPVIEW_INTERVAL="1", HEAPVIEW_SLOW="1") as (process, line):
            self.assertEqual(line, "caught\n")
            sample = heapview.Viewer(process.pid, True).sample()
        callers.resolve([sample])
        held = {}
        for frames, stack in callers.by_stack(sample).items():
            function = next((name.split("(")[0] for name in frames if name.startswith(("vectors", "wide", "gone"))), None)
            held[function] = held.get(function, 0) + stack["blocks"]
        self.assertEqual({name: held.get(name) for name in ("vectors", "wide", "gone")}, {"vectors": 502, "wide": 1, "gone": None})
        self.assertGreater(sample["slow"]["calls"]["allocate"]["count"], 5500)
        self.assertGreater(sample["slow"]["calls"]["free"]["count"], 5000)

    def times(self, *arguments) -> dict:
        """The times of the calls that CALLS made, or its child."""
        slow_mmap = known.compile_c(self.directory, "mmap.so", SLOW_MMAP, "-shared", "-fPIC")
        with known.started(self.calls, *arguments, library=f"{self.library}:{slow_mmap}", HEAPVIEW_INTERVAL="0",
                           HEAPVIEW_SLOW="1") as (_, line):
            sample = heapview.Viewer(int(line), True).sample()
        callers.resolve([sample])
        self.assertEqual(sample["callers"]["callers"], [])  # an interval of 0 records none
        written = io.StringIO()
        with contextlib.redirect_stdout(written):
            callers.print_slow(sample, True)
        return {**sample["slow"], "text": written.getvalue()}

    def test_calls_are_counted_and_the_slowest_explained(self):
        slow = self.times("50000")
        counts = {kind: row["count"] for kind, row in slow["calls"].items()}
        # The C library makes a few calls of its own.
        self.assertEqual(counts["reallocate"], 50000)
        self.assertTrue(100002 <= counts["allocate"] < 100050, counts)
        self.assertTrue(100000 <= counts["free"] < 100050, counts)
        for row in slow["calls"].values():
            self.assertTrue(0 < row["p50"] <= row["p99"] <= row["p99.9"] <= row["p99.99"] <= row["p100"], row)
            self.assertLess(row["p50"], 5000)
            self.assertGreater(row["ns"], row["count"])
        self.assertTrue(0 < slow["clock_cost"] < 5000)
        longest = max(call["ns"] for call in slow["slowest"] + slow["interrupted"] if call["kind"] == "allocate")
        self.assertTrue(longest <= slow["calls"]["allocate"]["p100"] < longest * 17 / 16 + 1, (longest, slow["calls"]))  # counted to 1/16
        # The wait in the kernel is voluntary, so the scheduler is not to blame.
        worst = slow["slowest"][0]
        self.assertEqual((worst["kind"], worst["requested"]), ("allocate", 3 << 30))
        self.assertTrue(30e6 <= worst["system"]["mmap"] <= worst["ns"] < 60e6, worst)
        self.assertGreaterEqual(worst["waits"], 1)
        self.assertEqual([frame.split(" ")[0] for frame in callers.interesting(worst["frames"])], ["huge", "main"])
        self.assertRegex(slow["text"], r"allocate 3221225472 bytes, [3-5]\d\.\d ms, at -?\d+ ms\n    [3-5]\d\.\d ms in mmap, .*waited .*\n    huge")

    def test_a_child_counts_its_own_calls(self):
        slow = self.times("3000", "fork")
        self.assertTrue(77 <= slow["calls"]["allocate"]["count"] < 100, slow["calls"])
        self.assertNotIn("reallocate", slow["calls"])
        self.assertFalse([call for call in slow["slowest"] if call["requested"] == 3 << 30])

    def test_interruptions_are_not_blamed_on_the_allocator(self):
        allowed = os.sched_getaffinity(0)
        os.sched_setaffinity(0, {max(allowed)})  # both programs inherit this
        try:
            with subprocess.Popen([sys.executable, "-c", "while True: pass"]) as other:
                try:
                    slow = self.times("3000000")
                finally:
                    other.kill()
        finally:
            os.sched_setaffinity(0, allowed)
        # The other program gets the processor for some milliseconds each time, often during a call.
        self.assertGreater(slow["interrupted"][0]["ns"], 1e6)
        ours = [call for call in slow["slowest"] if call["requested"] != 3 << 30]
        self.assertLess(ours[0]["ns"], slow["interrupted"][0]["ns"])
        self.assertIn("the scheduler ran something else", slow["text"])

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
            **os.environ, "LD_PRELOAD": self.library, "HEAPVIEW_INTERVAL": "1", "HEAPVIEW_SLOW": "1", "PYTHONMALLOC": "malloc"})


class Text(unittest.TestCase):
    def test_call_stacks_start_at_the_one_that_wanted_memory(self):
        self.assertEqual(callers.interesting(["operator new(unsigned long)", "std::allocator<int>::allocate(unsigned long)", "parse at a.cpp:3",
                                              "std::sort", "main", "__libc_start_call_main at x.c:58", "_start"]), ["parse at a.cpp:3", "std::sort", "main"])
        self.assertEqual(callers.interesting(["__rust_alloc", "alloc::raw_vec::finish_grow", "app::load"]), ["app::load"])
        self.assertEqual(callers.interesting(["operator new(unsigned long)"]), ["operator new(unsigned long)"])

    def test_call_stacks_end_at_the_program_with_a_stripped_c_library(self):
        for start in (["libc.so.6+0x2221b", "__libc_start_main (libc.so.6)", "_start (p)"], ["libc.so.6+0x85ef7", "libc.so.6+0xede0b"],
                      ["libpthread-2.31.so+0x7ea6", "clone (libc-2.31.so)"]):
            self.assertEqual(callers.interesting(["libc.so.6+0x7ff", "work (p)", *start]), ["libc.so.6+0x7ff", "work (p)"])
        self.assertEqual(callers.interesting(["libc.so.6+0x7ff", "libc.so.6+0x85ef7"]), ["libc.so.6+0x7ff", "libc.so.6+0x85ef7"])

    def test_a_program_is_not_lost_among_library_functions(self):
        self.assertEqual(callers.condense(["<u8 as alloc::vec::spec::S>::from_elem", "alloc::vec::from_elem", "r::fill at r.rs:3", "r::run",
                                           "std::rt::lang_start", "main"]),
                         ["alloc::vec::from_elem (and 1 inside it)", "r::fill at r.rs:3", "r::run", "std::rt::lang_start", "main"])

    @unittest.skipUnless(sys.platform == "linux" and shutil.which("strip"), "needs ELF files and strip")
    def test_stripped_libraries_do_not_give_wrong_names(self):
        with tempfile.TemporaryDirectory() as directory:
            library = known.compile_c(Path(directory), "library.so", "int exported(int x) { return x * 3; }\n"
                                      "static __attribute__((noinline, used)) int hidden(int x) { return x / 7; }\n", "-shared", "-fPIC")
            places = {line.split()[2]: int(line.split()[0], 16) for line in subprocess.run(
                ["nm", library], capture_output=True, text=True, check=True).stdout.splitlines() if line.endswith(("exported", "hidden"))}
            offset = next(offset for offset in range(0, 1 << 16) if callers.file_address(str(library), offset) == places["exported"])
            mapping = [(0x10000, 0x20000, offset, str(library))]
            inside = {name: 0x10000 + place - places["exported"] + 2 for name, place in places.items()}
            self.assertEqual(callers.name_addresses([(set(inside.values()), mapping)]),
                             [{address: [f"{name} (library.so)"] for name, address in inside.items()}])
            subprocess.run(["strip", "-s", library], check=True)
            named, = callers.name_addresses([(set(inside.values()), mapping)])
            self.assertEqual(named[inside["exported"]], ["exported (library.so)"])
            self.assertRegex(named[inside["hidden"]][0], r"^library\.so\+0x")

    def test_percentiles(self):
        counts = [0] * 640
        counts[0], counts[16 + 4], counts[32] = 90, 9, 1  # up to 16 ns, 40 and 41 ns, 64 to 67 ns
        self.assertEqual([callers.percentile(counts, share, 16) for share in (50, 90, 91, 99, 99.9, 100)], [16, 16, 41, 41, 67, 67])

    def test_addresses_without_names_say_where_they_are(self):
        # Programs can have different files at the same address.
        groups = [({0x5010}, mappings) for mappings in ([(0x5000, 0x6000, 0x2000, "/nonexistent/lib.so")], [(0x5000, 0x6000, 0, "/nonexistent/b.so")], [])]
        self.assertEqual(callers.name_addresses(groups), [{0x5010: ["lib.so+0x200f"]}, {0x5010: ["b.so+0xf"]}, {0x5010: ["0x5010"]}])


if __name__ == "__main__":
    unittest.main()
