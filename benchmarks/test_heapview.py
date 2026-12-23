"""Check the viewer against a program whose allocations are known exactly."""
import contextlib
import io
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from types import SimpleNamespace
import unittest
from unittest import mock

import decisions
import heapview
import retention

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
  printf("address %p not handed out since its page was set up\n", (void*)(blocks[0] + 11 * usable));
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
  static char output[4096], input[64];
  setvbuf(stdout, output, _IOFBF, sizeof output);
  setvbuf(stdin, input, _IOFBF, sizeof input);  /* or it takes a block, of a size reported below in some builds */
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


# Frees blocks of one page and then, as a faulty program would, damages the page's free list.
DAMAGE = r"""
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

int main(int argc, char** argv) {
  (void)argc;
  char* blocks[12];
  for (int i = 0; i < 12; i++) blocks[i] = malloc(5000);
  for (int i = 1; i < 6; i++) free(blocks[i]);
  if (!strcmp(argv[1], "text")) memcpy(blocks[3], "overwritten text", 16);
  if (!strcmp(argv[1], "bit")) blocks[3][0] ^= 0x40;
  if (!strcmp(argv[1], "twice")) free(blocks[3]);
  printf("%p %p\n", (void*)blocks[3], (void*)blocks[8]);
  fflush(stdout);
  getchar();
  return 0;
}
"""

# Holds so many megabytes for so many milliseconds.
HOLD = r"""
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

int main(int argc, char** argv) {
  (void)argc;
  for (int i = 0; i < atoi(argv[1]) * 1000; i++) memset(malloc(1000), 1, 1000);
  usleep(atoi(argv[2]) * 1000);
  return 0;
}
"""

# Has 40 MB in use, then frees that and has 80 MB resident that are not the allocator's.
PEAK = r"""
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

static char* blocks[40000];

int main(void) {
  for (int i = 0; i < 40000; i++) blocks[i] = memset(malloc(1000), 1, 1000);
  usleep(200000);
  for (int i = 0; i < 40000; i++) if (i % 1000) free(blocks[i]);
  memset(mmap(0, 80000000, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0), 1, 80000000);
  usleep(200000);
  return 0;
}
"""

# One thread allocates 20000 blocks, another frees them, and the first one allocates as many again.
# Then a thread frees all that it allocated, whole pages of it.
REMOTE = r"""
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>

static void* blocks[20000];
static void allocate(void) { for (int i = 0; i < 20000; i++) blocks[i] = malloc(200); }
static void* release(void* unused) { for (int i = 0; i < 20000; i++) free(blocks[i]); return unused; }
static void* visit(void* unused) {
  void* own[2000];
  for (int i = 0; i < 2000; i++) own[i] = malloc(3000);
  for (int i = 0; i < 2000; i++) free(own[i]);
  return unused;
}

int main(void) {
  pthread_t thread;
  allocate();
  pthread_create(&thread, NULL, release, NULL);
  pthread_join(thread, NULL);
  allocate();
  pthread_create(&thread, NULL, visit, NULL);
  pthread_join(thread, NULL);
  puts("ready");
  fflush(stdout);
  getchar();
  return 0;
}
"""

# Keeps starting and ending threads that allocate and free, also each other's blocks.
BUSY = r"""
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>

static _Atomic(char*) shared[256];

static void* work(void* seed) {
  unsigned state = (unsigned)(size_t)seed;
  for (int i = 0; i < 20000; i++) free(atomic_exchange(&shared[rand_r(&state) % 256], malloc(8 + rand_r(&state) % 3000)));
  return NULL;
}

static void* restart(void* seed) {
  for (;;) {
    pthread_t thread;
    pthread_create(&thread, NULL, work, seed);
    pthread_join(thread, NULL);
  }
}

int main(void) {
  pthread_t thread;
  for (size_t i = 1; i <= 8; i++) pthread_create(&thread, NULL, restart, (void*)i);
  puts("ready");
  fflush(stdout);
  getchar();
  _Exit(0);
}
"""


def compile_c(directory: Path, name: str, source: str, *options: str) -> Path:
    (directory / f"{name}.c").write_text(source)
    subprocess.run(["cc", "-O1", "-fno-builtin", "-w", "-pthread", *options, directory / f"{name}.c", "-o", directory / name, "-ldl"], check=True)
    return directory / name


@contextlib.contextmanager
def started(*command, library: Path, **environment):
    """A program with `library` preloaded, and the first line it printed."""
    with subprocess.Popen(command, env={**os.environ, **environment, "LD_PRELOAD": str(library)}, stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, text=True) as process:
        try:
            yield process, process.stdout.readline()
        finally:
            process.kill()


def dump_core(program: Path, core: Path, parts: int = 0x33, **environment) -> str:
    """Write a core dump of a program that stops itself when it has an argument, and return what it printed. `parts` is as in
    /proc/PID/coredump_filter: most kernels start with 0x33, and some with 0x23, without the starts of libraries."""
    settings = [part for name, value in environment.items() for part in ("-ex", f"set environment {name} {value}")]
    output = subprocess.run(["sh", "-c", f'echo {parts} > /proc/self/coredump_filter && exec "$@"', "sh", "gdb", "-nx", "-batch", "-ex", "set startup-with-shell off", *settings, "-ex", "run stop",
                             "-ex", f"gcore {core}", "-ex", "kill", str(program)],
                            stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=60).stdout
    assert core.is_file(), output
    return output


@unittest.skipUnless(sys.platform == "linux", "the viewer reads /proc")
class KnownProgram(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        # A shell that runs this in the background has made it ignore Ctrl-C, and so would the programs started here.
        signal.signal(signal.SIGINT, signal.default_int_handler)
        cls.directory = tempfile.TemporaryDirectory()
        cls.addClassCleanup(cls.directory.cleanup)
        root = Path(cls.directory.name)
        cls.program, cls.damage, cls.busy, cls.hold, cls.peak, cls.remote = (compile_c(root, name, source) for name, source in (
            ("program", PROGRAM), ("damage", DAMAGE), ("busy", BUSY), ("hold", HOLD), ("peak", PEAK), ("remote", REMOTE)))
        library = Path(os.environ.get("HEAPVIEW_LIBRARY") or heapview.build_library())
        stripped = root / "librenamed.so"
        subprocess.run(["strip", "-s", library, "-o", stripped], check=True)
        cls.libraries = {"built": library, "stripped and renamed": stripped}

    @contextlib.contextmanager
    def running(self, library: Path):
        """The program, holding its blocks, and what it printed about them."""
        with started(self.program, library=library) as (process, line):
            lines = []
            while line != "ready\n":
                self.assertTrue(line, "the program stopped early")
                lines.append(line)
                line = process.stdout.readline()
            yield process.pid, lines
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
        for amount in ("pages", *heapview.AMOUNTS):
            self.assertEqual(sum(row[amount] for row in sample["fill"].values()), sample["total"][amount])
        self.assertEqual(sample["fill"]["full"]["in_use"], sample["fill"]["full"]["handed_out"])
        self.assertEqual(sample["fill"].get("empty", {"in_use": 0})["in_use"], 0)
        # Found by walking the arenas and lists; counted by the allocator.
        self.assertEqual(sample["total"]["pages"], sample["counters"]["pages.current"])

    def check_addresses(self, reader: heapview.Reader, lines: list[str]) -> None:
        reported = [line.split(maxsplit=2)[1:] for line in lines if line.startswith("address")]
        self.assertEqual(len(reported), 5)
        for address, state in reported:
            if reader.encoded and state.startswith("not handed out"):
                continue  # such builds set up a page's blocks all at once, in random order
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

    def test_samples_survive_a_program_that_dies_during_one(self):
        with started(self.program, library=self.libraries["built"]) as (process, line):
            self.assertTrue(line)
            calls = []

            def alive():
                calls.append(process.pid)
                if len(calls) == 2:
                    process.kill()
                    while heapview.thread_states(process.pid) != {"Z"}:
                        time.sleep(.001)
                return len(calls) < 20
            program, = heapview.watch(process.pid, alive, False, .001, 5)
            self.assertEqual(len(program.samples), 1)

    def test_files_that_a_program_maps_are_left_alone(self):
        """Reading them would load them into its memory."""
        file = Path(self.directory.name) / "data"
        with open(file, "wb") as data:
            data.truncate(64 << 20)
        script = ("import mmap, sys\n"
                  "file = open(sys.argv[1]); data = mmap.mmap(file.fileno(), 0, flags=mmap.MAP_PRIVATE, prot=mmap.PROT_READ)\n"
                  "print('ready', flush=True); input()\n")
        with started(sys.executable, "-c", script, file, library="") as (process, _):
            before = retention.sample(process.pid, "")["rss_bytes"]
            self.assertIsNone(heapview.Viewer(process.pid, False).sample())
            self.assertLess(retention.sample(process.pid, "")["rss_bytes"] - before, 32 << 20)

    def test_nothing_stays_open_between_samples(self):
        """Else a build that starts thousands of programs would end the viewer."""
        with started(self.damage, "none", library=self.libraries["built"]) as (process, _):
            viewer = heapview.Viewer(process.pid, False)
            for _ in range(2):
                self.assertIsNotNone(viewer.sample())
                self.assertNotIn(f"/proc/{process.pid}/mem", [str(path.resolve()) for path in Path("/proc/self/fd").iterdir()])

    def test_addresses_are_explained(self):
        for name, library in (("built", self.libraries["built"]), ("encoded free lists", heapview.build_library("secure"))):
            with self.subTest(library=name), self.running(library) as (pid, lines):
                with contextlib.closing(heapview.LiveMemory(pid)) as memory:
                    reader = heapview.open_reader(memory)
                    self.assertEqual(reader.encoded, name != "built")
                    self.check_addresses(reader, lines)
                    self.assertEqual(heapview.check(reader)[1], {})

    def test_damaged_free_lists_are_found_and_explained(self):
        for kind, expected in (("none", None), ("text", "something wrote to it after it was freed"),
                               ("bit", "something wrote to it after it was freed"), ("twice", "it was freed twice")):
            with self.subTest(kind=kind), started(self.damage, kind, library=self.libraries["built"]) as (process, line):
                damaged, held = line.split()
                with contextlib.closing(heapview.LiveMemory(process.pid)) as memory:
                    reader = heapview.open_reader(memory)
                    count, found = heapview.check(reader, lambda: heapview.frozen(process.pid))
                    self.assertGreater(count, 0)
                    answer = heapview.explain(reader, int(held, 16))
                    if expected is None:
                        self.assertEqual(found, {})
                        self.assertEqual(self.check_status(process.pid), 0)
                        self.assertEqual(self.check_status(os.getpid()), 2)  # without rimalloc, so not known to be sound
                        self.assertEqual(answer[0], f"{held}: in use")
                        continue
                    (where, what), = (damage for page in found.values() for damage in page)
                    self.assertEqual(where, int(damaged, 16))
                    self.assertIn(expected, what)
                    # A block that is not on the readable part of the lists may be on the rest.
                    self.assertIn("unknown, because the page's free lists are damaged", answer[0])
                    self.assertTrue(any(line.startswith(f"  damage {damaged}: ") for line in answer), answer)
                    self.assertEqual(self.check_status(process.pid), 1)
                self.assertFalse(heapview.thread_states(process.pid) & {"T", "t"})

    @staticmethod
    def check_status(pid: int) -> int:
        """The exit status of `--check`."""
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            return heapview.main(["--pid", str(pid), "--check"])

    def test_a_busy_program_has_no_damage_and_goes_on(self):
        with started(self.busy, library=self.libraries["built"]) as (process, _):
            with contextlib.closing(heapview.LiveMemory(process.pid)) as memory:
                reader = heapview.open_reader(memory)
                for _ in range(20):
                    self.assertEqual(heapview.check(reader, lambda: heapview.frozen(process.pid))[1], {})
            # Its threads end all the time, also while they are being stopped.
            for _ in range(200):
                with contextlib.suppress(OSError), heapview.frozen(process.pid):
                    self.assertLessEqual(heapview.thread_states(process.pid), heapview.STOPPED | {"D"})
                self.assertFalse(heapview.thread_states(process.pid) & {"T", "t"})
            # A shell that is told of a stop takes the terminal away from the program.
            self.assertIsNone(os.waitid(os.P_PID, process.pid, os.WSTOPPED | os.WCONTINUED | os.WNOHANG))

    def test_signals_reach_a_program_that_was_stopped(self):
        for before in (True, False):
            with self.subTest(before=before), started(self.busy, library=self.libraries["built"]) as (process, _):
                if before:
                    os.kill(process.pid, signal.SIGTERM)
                with heapview.frozen(process.pid):
                    if not before:
                        os.kill(process.pid, signal.SIGTERM)
                self.assertEqual(process.wait(timeout=10), -signal.SIGTERM)

    def test_an_interrupted_viewer_lets_the_program_go_on(self):
        # The viewer must have started the program to be allowed to read it.
        viewer = ("import os, runpy, subprocess, sys\n"
                  "program = subprocess.Popen(sys.argv[2:], stdin=subprocess.PIPE, stdout=subprocess.PIPE)\n"
                  "program.stdout.readline(); print(program.pid, flush=True)\n"
                  "sys.argv = [sys.argv[1], '--pid', str(program.pid), '--freeze', '--seconds', '20', '--interval-ms', '1']\n"
                  "os.environ.pop('LD_PRELOAD'); sys.path.insert(0, os.path.dirname(sys.argv[0]))\n"
                  "runpy.run_path(sys.argv[0], run_name='__main__')\n")
        for ending in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP, signal.SIGKILL):
            for delay in (0, .0005, .002):
                with self.subTest(signal=ending.name, delay=delay), subprocess.Popen(
                        ["env", f"LD_PRELOAD={self.libraries['built']}", sys.executable, "-c", viewer, heapview.__file__, self.program],
                        stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True) as process:
                    pid = int(process.stdout.readline())
                    try:
                        deadline = time.monotonic() + 10
                        while heapview.thread_states(pid) != {"t"}:
                            self.assertLess(time.monotonic(), deadline)
                        time.sleep(delay)
                        process.send_signal(ending)
                        process.wait(timeout=10)
                        time.sleep(.01)
                        # Its input ended with the viewer, so it may have exited by now.
                        with contextlib.suppress(FileNotFoundError):
                            self.assertFalse(heapview.thread_states(pid) & {"T", "t"})
                    finally:
                        with contextlib.suppress(ProcessLookupError):
                            os.kill(pid, signal.SIGKILL)

    def view(self, *arguments, interrupt_after: float | None = None) -> tuple[str, list[dict]]:
        """Run the viewer itself; returns what it prints and its samples."""
        written = Path(self.directory.name) / "samples.json"
        with subprocess.Popen([sys.executable, heapview.__file__, "--library", self.libraries["built"], "--json", written, *arguments],
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, start_new_session=True) as process:
            if interrupt_after is not None:
                time.sleep(interrupt_after)
                os.killpg(process.pid, signal.SIGINT)  # as Ctrl-C does
            output, errors = process.communicate(timeout=30)
        self.assertEqual(process.returncode, 0 if interrupt_after is None else 130, errors)
        return output, json.loads(written.read_text())

    def test_child_processes_are_sampled(self):
        # A job in the background, one whose parent is gone, and a program that replaces the shell.
        script = f"{self.hold} 30 400 & ({self.hold} 20 400 &); exec {self.hold} 10 600"
        output, samples = self.view("--", "sh", "-c", script)
        peaks: dict[str, float] = {}
        for sample in samples:
            command = sample["program"].replace(str(self.hold), "hold")
            peaks[command] = max(peaks.get(command, 0), sample["total"]["in_use"] / 1e6)
        for megabytes in (30, 20, 10):
            peak, = (peak for command, peak in peaks.items() if command.startswith(f"hold {megabytes} "))
            self.assertTrue(megabytes <= peak < megabytes * 1.1, peaks)
        self.assertIn(f"=== {self.hold} 30 400 ===", output)  # the largest
        # What the shell was before each program started is not a program of its own.
        self.assertLessEqual(len(peaks), 4, peaks)

        output, _ = self.view("--program", " 20 ", "--", "sh", "-c", script)
        self.assertIn(f"=== {self.hold} 20 400 ===", output)

    def test_a_program_that_starts_its_own_file_again_is_a_new_one(self):
        """Else it could keep the name of its parent, whose copy it was for a moment."""
        script = "import os, sys; print('ready', flush=True); input(); os.execv(sys.executable, sys.orig_argv)"
        with started(sys.executable, "-c", script, library="") as (process, _):
            first = heapview.Program.identity(process.pid)
            self.assertEqual(heapview.Program.identity(process.pid), first)
            process.stdin.write("\n")
            process.stdin.flush()
            process.stdout.readline()
            again = heapview.Program.identity(process.pid)
            self.assertEqual((again[:2], again[3:]), (first[:2], first[3:]))
            self.assertNotEqual(again, first)

    def test_a_copy_is_known_until_it_starts_its_own_program(self):
        """Also if it changed its title, or its parent has ended."""
        script = ("import os, sys\n"
                  "if not os.fork(): input(); os.execv(sys.executable, [sys.executable, '-c', 'import sys; print(1, flush=True); sys.stdin.read()'])\n"
                  "print(0, flush=True); os.wait()\n")
        with started(sys.executable, "-c", script, library="") as (process, _):
            parent, child = heapview.family(process.pid)
            self.assertEqual([heapview.Program.identity(pid)[-1] for pid in (parent, child)], [False, True])
            process.stdin.write("\n")
            process.stdin.flush()
            process.stdout.readline()
            self.assertFalse(heapview.Program.identity(child)[-1])

    def test_ctrl_c_shows_what_was_seen(self):
        output, samples = self.view("--", self.hold, "15", "20000", interrupt_after=1.5)
        self.assertGreater(len(samples), 3)
        self.assertIn("At the peak", output)

    def test_a_program_that_runs_on_is_shown_when_the_time_is_over(self):
        script = ("import signal, sys, time\n"
                  "def end(*_): time.sleep(.3); print('ended properly'); sys.exit(3)\n"
                  "signal.signal(signal.SIGINT, end); time.sleep(20)")
        with subprocess.Popen([sys.executable, heapview.__file__, "--library", self.libraries["built"], "--seconds", "1", "--",
                               sys.executable, "-c", script], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                              start_new_session=True) as process:
            lines = []
            while not lines or lines[-1] and not lines[-1].startswith("Huge pages were"):  # the end of the report
                lines.append(process.stdout.readline())
            self.assertIn("\n--- At the peak", "".join(lines))
            self.assertIsNone(process.poll())
            os.killpg(process.pid, signal.SIGINT)  # as Ctrl-C does
            output, errors = process.communicate(timeout=10)
        self.assertEqual((process.returncode, output), (3, "ended properly\n"), errors)
        self.assertIn("the program still runs", errors)

    def test_a_peak_between_samples_is_not_kept_quiet(self):
        output, samples = self.view("--interval-ms", "1500", "--", sys.executable, "-c",
                                    "import time; time.sleep(1); b'x' * 100_000_000")
        self.assertLess(max(map(heapview.resident, samples)), 60e6)
        self.assertRegex(output, r"The real peak was missed: the kernel counted up to 1\d\d\.\d MB resident")

    def test_the_peak_is_when_most_memory_is_in_use(self):
        output, samples = self.view("--", self.peak)
        self.assertNotIn("The real peak was missed", output)
        peak, largest = max(samples, key=heapview.in_use), max(samples, key=heapview.resident)
        self.assertGreaterEqual(heapview.in_use(peak), 40e6)
        self.assertLess(heapview.in_use(largest), 5e6)
        self.assertGreater(heapview.resident(largest), heapview.resident(peak) + 10e6)
        self.assertIn(f"with most memory in use, {peak['seconds'] * 1e3:.0f} ms ---", output)
        self.assertIn(f"Most resident memory: {heapview.megabytes(heapview.resident(largest))} MB at", output)
        details = output[output.index("--- At the peak"):]
        self.assertRegex(details, rf"\n  total +\d+ .* {heapview.megabytes(heapview.in_use(peak))}\n")

    def test_arenas_show_what_happens_to_freed_memory(self):
        """Each purge setting has its own schedule for the memory of the thread that left."""
        for delay, expected in (("-1", "-"), ("60000", r"in [1-6]\d{4} ms")):
            with self.subTest(delay=delay), started(self.remote, library=self.libraries["built"], RIMALLOC_PURGE_DELAY=delay,
                                                    RIMALLOC_ARENA_EAGER_COMMIT="0") as (process, _):
                arena, = heapview.Viewer(process.pid, True).sample()["arenas"]
                self.assertRegex(arena["purge"], f"^{expected}$")
                self.assertIsNone(arena["numa_node"])
                self.assertEqual(arena["taken"] + arena["never_used"] + arena["idle_used_before"], arena["size"])
                # Without eager commit, memory that was never used is not committed.
                self.assertLess(arena["idle_committed"], arena["size"] / 2)
        self.assertEqual([heapview.Reader.numa_node(word) for word in (0x0500, 0x0001, 0x0501, 0xff0301)], [None, 0, 5, 3])

    def test_purge_times(self):
        reader = heapview.Reader.__new__(heapview.Reader)
        reader.memory = SimpleNamespace(clock=lambda: 2.0)
        never, at_once = (1 << 63) - 1, (1 << 64) - 1
        self.assertEqual([reader.purge_time(at) for at in (0, 2500, 1999, at_once, never)], ["-", "in 500 ms", "due", "due", "later"])
        reader.memory = SimpleNamespace(clock=lambda: None)  # a core dump
        self.assertEqual([reader.purge_time(at) for at in (0, 2500, at_once, never)], ["-", "later", "due", "later"])

    def test_decisions_are_counted_and_explained(self):
        library = heapview.build_library("bench-diagnostics")
        with started(self.remote, library=library) as (process, _):
            viewer = heapview.Viewer(process.pid, True)
            sample = viewer.sample()
        counters = sample["decisions"]
        named = {name for *_, options in decisions.PARTS for name in options.split(", ") if name}
        self.assertTrue(named and named <= set(viewer.reader.layout.options), named)
        # A new counter must get an explanation, or a reason not to have one.
        self.assertEqual(decisions.shown() | decisions.NOT_SHOWN, set(counters))
        self.assertFalse(decisions.shown() & decisions.NOT_SHOWN)
        # Every block that the other thread freed, and one for each page that a thread took over by freeing it.
        self.assertTrue(0 < counters["remote_list_blocks_scanned"] <= 20000 + counters["abandoned_reclaim_success"])
        # Each attempt ends in one way.
        for whole, start in (("abandoned_reclaim_attempts", "abandoned_reclaim_"), ("reabandon_attempts", "reabandon_")):
            self.assertEqual(sum(count for name, count in counters.items() if name.startswith(start) and name != whole), counters[whole])
        self.assertEqual(sum(count for name, count in counters.items() if name.startswith("remote_list_len_")), counters["remote_lists_detached"])
        self.assertEqual(counters["page_queue_searches"], counters["page_queue_success"] + counters["page_queue_fresh_allocations"])
        self.assertEqual(sum(count for name, count in counters.items() if name.startswith("page_queue_selected_")), counters["page_queue_success"])
        text = "\n".join(decisions.lines(counters))
        # The first thread gives up its full pages, and the one that frees their blocks takes them over. Every build counts that.
        self.assertGreater(counters["abandoned_reclaim_success"], 10)
        self.assertEqual(counters["abandoned_reclaim_success"], sample["counters"]["pages_reclaim_on_free"])
        self.assertRegex(text, rf"{counters['remote_list_blocks_scanned']:,}  blocks taken back, [\d.]+ in each list")
        self.assertNotIn("Damaged", text)
        self.assertEqual(self.look(self.libraries["built"], False)[1]["decisions"], None)

    def test_changed_options_are_shown(self):
        with started(self.damage, "none", library=self.libraries["built"], RIMALLOC_PURGE_DELAY="-1") as (process, _):
            sample = heapview.Viewer(process.pid, False).sample()
        self.assertEqual(sample["options"], {"purge_delay": {"value": -1, "default": 1000}})

    @unittest.skipUnless(shutil.which("gdb"), "needs gdb to write a core dump")
    def test_a_core_dump_shows_the_same(self):
        core = Path(self.directory.name) / "core"
        library = self.libraries["stripped and renamed"]
        lines = [line for line in dump_core(self.program, core, LD_PRELOAD=library).splitlines()
                 if line.startswith(("main ", "heap ", "stay ", "leave ", "address "))]
        with contextlib.closing(heapview.CoreMemory(core)) as memory:
            reader = heapview.open_reader(memory)
            self.check_blocks(held_blocks(lines), heapview.describe(heapview.observe(reader), reader.layout))
            self.check_addresses(reader, lines)
            # Another build in the library's place must not be read as if it were this one.
            original = library.read_bytes()
            self.addCleanup(library.write_bytes, original)
            library.write_bytes(original[:64] + b"other build" + original[75:])
            with self.assertRaisesRegex(heapview.ViewError, "has changed"):
                memory.check_unchanged(str(library))

    @unittest.skipUnless(shutil.which("gdb"), "needs gdb to write a core dump")
    def test_a_core_dump_that_cannot_show_a_change_says_so(self):
        for parts, expected in ((0x33, ""), (0x23, "note: this core dump cannot show whether .*/librenamed.so has changed")):
            with self.subTest(parts=parts):
                core, said = Path(self.directory.name) / f"core-{parts}", io.StringIO()
                dump_core(self.program, core, parts, LD_PRELOAD=self.libraries["stripped and renamed"])
                with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(said):
                    self.assertEqual(heapview.main(["--core", str(core)]), 0)
                self.assertRegex(said.getvalue(), f"^{expected}.*\n$" if expected else "^$")


class Steps(unittest.TestCase):
    def test_a_library_that_is_still_being_loaded_ends_the_search(self):
        """Its table cannot be read yet. Searching the other files would take the time in which a short program ends."""
        read = []

        def content(address: int, size: int) -> bytes:
            read.append(address)
            return heapview.MAGIC.ljust(size, b"\xff")  # no address in the table makes sense
        regions = [("/program", 0x1000, 0x2000), ("/librimalloc.so", 0x8000, 0x9000), ("/librimalloc.so", 0x9000, 0x9800)]
        self.assertIsNone(heapview.Layout.find(SimpleNamespace(regions=lambda: regions, read=content)))
        self.assertIn(0x8000, read)
        self.assertNotIn(0x1000, read)

    def test_a_page_is_damaged_only_if_it_looks_so_every_time(self):
        """On a busy machine a thread can wait for a processor in the middle of malloc for a while."""
        for looks, expected in ((6, {}), (7, {1: [(0, "wrong")]})):
            answers = iter([[(0, "wrong")]] * looks + [[]])
            reader = SimpleNamespace(snapshot=lambda: {"pages": {1: {}}}, free_blocks=lambda page: ({}, next(answers)))
            self.assertEqual(heapview.check(reader, contextlib.nullcontext), (1, expected))

    def test_libraries_that_the_user_preloads_stay(self):
        library = str(Path(__file__).resolve())
        args = SimpleNamespace(callers=None, slow=False, decisions=False, library=library)
        for before, expected in (("", library), ("/a.so /b.so", f"{library}:/a.so /b.so")):
            with mock.patch.dict(os.environ, LD_PRELOAD=before):
                self.assertEqual(heapview.preload(args)["LD_PRELOAD"], expected)


class CoreFiles(unittest.TestCase):
    """The kernel leaves out of a dump what the process never changed: in a statically linked program
    without relocations that includes the table."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.directory = Path(directory.name)
        self.program, dump = self.directory / "program", self.directory / "dump"
        self.program.write_bytes(b"\x7fELF".ljust(4096, b"\0") + b"unchanged".ljust(4096, b"\0"))
        dump.write_bytes(self.program.read_bytes()[:4096])
        self.memory = heapview.CoreMemory.__new__(heapview.CoreMemory)
        self.memory.file = open(dump, "rb")
        self.addCleanup(self.memory.close)
        self.memory.segments = [(0x1000, 4096, 0)]  # only the start of the program is in the dump
        self.memory.mapped = [(0x1000, 0x2000, 0, str(self.program)), (0x2000, 0x3000, 4096, str(self.program))]

    def test_the_table_is_also_looked_for_in_program_files(self):
        data = self.directory / "data"
        data.write_bytes(bytes(8192))
        self.memory.mapped += [(0x5000, 0x6000, 0, str(data)), (0x7000, 0x8000, 0, "/nonexistent")]
        self.assertEqual(self.memory.regions(), [(str(self.program), 0x1000, 0x2000), (str(self.program), 0x2000, 0x3000)])
        self.assertEqual(self.memory.read(0x2000, 9), b"unchanged")

    def test_a_program_that_changed_after_the_crash_is_named(self):
        self.program.write_bytes(b"\x7fELF, a newer version".ljust(8192, b"\0"))
        with self.assertRaisesRegex(heapview.ViewError, "no rimalloc was found, but .*/program has changed since"):
            heapview.Layout.find(self.memory)
        self.program.unlink()
        with self.assertRaisesRegex(heapview.ViewError, "no rimalloc was found, but the core dump needs .*/program, which is gone"):
            heapview.Layout.find(self.memory)


def held_blocks(lines: list[str]) -> list[list[str]]:
    return [line.split() for line in lines if not line.startswith("address")]


class Records(unittest.TestCase):
    def test_impossible_page_records_are_counted_not_trusted(self):
        layout = heapview.Layout.__new__(heapview.Layout)
        layout.offsets = {"Page": {"start": 0, "used": 8, "capacity": 10, "reserved": 12, "block_size": 16,
                                   "xthread_id": 24, "theap": 32}}
        layout.sizes, layout.constants = {"Page": 40}, {"abandoned_max": 7, "encoded_free_lists": 0}
        reader = heapview.Reader(None, layout)
        pack = reader.page_struct.pack
        owned, abandoned = (reader.page(0, pack(4096, 1, 2, 3, 16, owner, 64)) for owner in (8, 7))
        self.assertEqual((owned["used"], owned["owner"], abandoned["owner"]), (1, 64, 0))
        for broken in ((4096, 3, 2, 3, 16), (4096, 1, 4, 3, 16), (4096, 1, 2, 3, 0), (0, 1, 2, 3, 16)):
            self.assertIsNone(reader.page(0, pack(*broken, 8, 64)))
        self.assertEqual(reader.skipped, 4)


if __name__ == "__main__":
    unittest.main()
