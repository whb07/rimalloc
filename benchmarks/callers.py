"""Who allocates, and which calls are slow: reads and explains what `callers.c` recorded in a program that
`heapview.py` views."""
from __future__ import annotations

import bisect
import contextlib
import itertools
import math
import os
from pathlib import Path
import re
import shlex
import shutil
import struct
import subprocess

HERE = Path(__file__).resolve().parent
LIBRARY = HERE.parent / "target/heapview/librimalloc-callers.so"
MAGIC = b"rimalloc-call-02"
INTERVAL = 1 << 16
MIB = 1 << 20
MAX_CALLERS = 8
MAX_FRAMES = 12
# As in `callers.c`.
KINDS = ("allocate", "reallocate", "free")
SYSTEM_CALLS = ("mmap", "munmap", "madvise", "mprotect")
STEPS, SHARDS, SLOWEST = 16, 64, 128
# Functions between the one that wanted memory and the allocator.
PLUMBING = re.compile(r"^(operator new|__rust_|__rdl_|__rg_|alloc::|<alloc::|<?std::(alloc|sys::alloc|__new_allocator|__allocate|"
                      r"allocator|allocator_traits|_Vector_base|__cxx11::basic_string.*::_M_(create|construct))|"
                      r"__gnu_cxx::(__)?new_allocator|llvm::(allocate_buffer|safe_malloc)|core::(alloc|ptr|ops)::)")

# The languages' own libraries, in C++ and Rust.
STANDARD = re.compile(r"^<?(?:[^<>]* as )?(?:std|core|alloc|hashbrown|__gnu_cxx)::")
# The C library's functions that call `main` or a thread's function.
STARTING = re.compile(r"^(__libc_start_|start_thread\b)")


def build() -> Path:
    """Build `callers.c`."""
    LIBRARY.parent.mkdir(parents=True, exist_ok=True)
    partial = LIBRARY.with_suffix(f".{os.getpid()}")
    subprocess.run([*shlex.split(os.environ.get("CC", "cc")), "-std=gnu11", "-O2", "-fPIC", "-fexceptions", "-shared",
                    "-fvisibility=hidden", "-Wl,-z,initfirst", str(HERE / "callers.c"), "-o", str(partial),
                    "-ldl", "-lm", "-lgcc_s", "-pthread"], check=True)
    partial.replace(LIBRARY)  # programs may be using the old one
    return LIBRARY


class Recorder:
    """The recorder's tables in one program."""

    def __init__(self, memory, address: int):
        self.memory, self.address = memory, address
        self.frames: dict[int, tuple[int, ...]] = {}
        self.header()

    @classmethod
    def find(cls, memory) -> Recorder | None:
        for path, start, end in memory.regions():
            if "rimalloc-callers" in path:
                with contextlib.suppress(OSError):
                    position = memory.read(start, end - start).find(MAGIC)
                    if position >= 0:
                        return cls(memory, start + position)
        return None

    def header(self) -> tuple[int, ...]:
        """Interval; size, number and address of callers; size, slots, number and address of blocks; blocks not recorded."""
        return struct.unpack("<9Q", self.memory.read(self.address + len(MAGIC), 72))

    def live(self) -> dict | None:
        """The callers of the recorded blocks that are not freed, or None before the recorder started."""
        interval, size, count, address, *_, dropped = self.header()
        if not address:
            return None
        data, callers = self.memory.read(address, size * count), []
        for index in range(count):
            block_size, live, requested, _, _, _, depth = struct.unpack_from("<7Q", data, index * size)
            if live:
                if index not in self.frames:
                    self.frames[index] = struct.unpack_from(f"<{depth}Q", data, index * size + 56)
                # A block of this size is recorded with this probability, so it stands for more than one.
                chance = -math.expm1(-requested / live / interval) if interval > 1 else 1
                callers.append({"block_size": block_size, "recorded": live, "blocks": live / (chance or 1), "frames": self.frames[index]})
        return {"interval": interval, "dropped": dropped, "callers": callers, "mappings": self.memory.mappings()}

    def slow(self) -> dict | None:
        """How long the calls took so far, and the slowest ones, unread; None if calls are not timed."""
        kinds, times, shard_size, shards, shard, size, *counts, first, second, clock_cost = struct.unpack(
            "<11Q", self.memory.read(self.address + len(MAGIC) + 72, 88))
        if not shard:
            return None
        return {"kinds": kinds, "times": times, "shard_size": shard_size, "size": size, "clock_cost": clock_cost, "mappings": self.memory.mappings(),
                "shards": self.memory.read(shard, min(shards, SHARDS) * shard_size),
                "calls": [self.memory.read(at, count * size) for at, count in zip((first, second), counts)]}

    def of_block(self, start: int, size: int) -> tuple[int, ...] | None:
        """The call stack that allocated the block at `start`, if it was recorded."""
        _, caller_size, _, callers, block_size, slots, _, blocks, _ = self.header()
        if not blocks:
            return None
        # A block that was allocated with an alignment can start later than the allocator's block.
        for address, _, caller in struct.iter_unpack("<3Q", self.memory.read(blocks, slots * block_size)):
            if start <= address < start + size:
                data = self.memory.read(callers + caller * caller_size, caller_size)
                return struct.unpack_from(f"<{struct.unpack_from('<Q', data, 48)[0]}Q", data, 56)
        return None


def file_address(path: str, offset: int) -> int | None:
    """The address that the byte at `offset` of an ELF file has in the file's own numbering."""
    with open(path, "rb") as file:
        header = file.read(64)
        if header[:6] != b"\x7fELF\x02\x01":
            return None
        table, (size, count) = struct.unpack_from("<Q", header, 32)[0], struct.unpack_from("<HH", header, 54)
        file.seek(table)
        for kind, _, position, address, _, stored, _, _ in struct.iter_unpack("<IIQQQQQQ", file.read(size * count)):
            if kind == 1 and position <= offset < position + stored:
                return address + offset - position
    return None


def in_functions(path: str, places: list[int]) -> set[int]:
    """Those of `places` that are inside a function that the file names. A stripped library names only
    what it exports, and `addr2line` gives everything else the name of whatever comes before it."""
    found, places = set(), sorted(places)
    with open(path, "rb") as file:
        header = file.read(64)
        table, (size, count) = struct.unpack_from("<Q", header, 40)[0], struct.unpack_from("<HH", header, 58)
        file.seek(table)
        for _, kind, _, _, position, length, _, _, _, _ in struct.iter_unpack("<IIQQQQIIQQ", file.read(size * count)):
            if kind in (2, 11):  # the symbols, and the exported ones
                file.seek(position)
                for _, info, _, section, start, size in struct.iter_unpack("<IBBHQQ", file.read(length)):
                    if section and size and info & 15 in (2, 10):  # a function that is defined here
                        first = bisect.bisect_left(places, start)
                        found.update(places[first:bisect.bisect_left(places, start + size, first)])
    return found


def name_addresses(addresses: set[int], mappings: list[tuple[int, int, int, str]]) -> dict[int, list[str]]:
    """The functions at return addresses, innermost first where the compiler inlined some, with source lines if known."""
    names, wanted = {}, {}
    for address in addresses:
        names[address] = [f"{address:#x}"]
        for start, end, offset, path in mappings:
            if start <= address - 1 < end and path.startswith("/"):
                place = offset + address - 1 - start  # inside the call, not after it
                names[address] = [f"{Path(path).name}+{place:#x}"]
                with contextlib.suppress(OSError):
                    if (inside := file_address(path, place)) is not None:
                        wanted.setdefault(path, {})[inside] = address
    for path, places in wanted.items() if shutil.which("addr2line") else ():
        output = subprocess.run(["addr2line", "-aCfi", "-e", path], input="\n".join(map(hex, places)),
                                stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, errors="replace").stdout
        try:
            known = in_functions(path, list(places))
        except (OSError, struct.error):
            known = set()
        for part in re.split(r"^(?=0x[0-9a-f]+$)", output, flags=re.MULTILINE):
            place, *lines = part.splitlines() or [""]
            found = []
            for function, source in zip(lines[::2], lines[1::2]):
                source = re.sub(r" \(discriminator \d+\)$", "", source)
                has_line = not source.startswith("??") and not source.endswith(":?")
                if function != "??" and (has_line or int(place, 16) in known):
                    found.append(function + (f" at {shorten(source)}" if has_line else ""))
            if found:
                if len(found) == 1 and " at " not in found[0]:
                    found[0] += f" ({Path(path).name})"
                names[places[int(place, 16)]] = found
    return names


def shorten(source: str) -> str:
    """A source line without the start of a long path."""
    parts = os.path.normpath(source).split("/")
    return "/".join(parts[-3:]) if len(parts) > 4 else source


def interesting(frames: list[str]) -> list[str]:
    """A call stack from the function that wanted memory out to `main`, or to the thread's function."""
    first = next((index for index, name in enumerate(frames) if not PLUMBING.match(name)), 0)
    last = next((index for index, name in enumerate(frames) if index > first and STARTING.match(name)), len(frames))
    return frames[first:last]


def condense(frames) -> list[str]:
    """Shorter: of functions of a standard library that call each other, only the one the program called."""
    lines = []
    for standard, group in itertools.groupby(frames, key=lambda name: bool(STANDARD.match(name))):
        names = list(group)
        lines += [names[-1] + (f" (and {len(names) - 1} inside it)" if len(names) > 1 else "")] if standard else names
    return lines


def resolve(samples: list[dict]) -> None:
    """Replace the addresses in samples' call stacks by names, and read the times of calls."""
    for sample in samples:
        if sample.get("slow") and "shards" in sample["slow"]:
            sample["slow"] = read_slow(sample["slow"])
        recorded = sample.get("callers")
        if recorded and "mappings" in recorded:
            names = name_addresses({address for caller in recorded["callers"] for address in caller["frames"]}, recorded.pop("mappings"))
            for caller in recorded["callers"]:
                caller["frames"] = [name for address in caller["frames"] for name in names[address]]


def read_slow(slow: dict) -> dict:
    """What `Recorder.slow` returned, in words and numbers. Times are in nanoseconds."""
    kinds, times = slow["kinds"], slow["times"]
    counts, totals = [[0] * times for _ in range(kinds)], [0] * kinds
    for start in range(0, len(slow["shards"]), slow["shard_size"]):
        numbers = struct.unpack_from(f"<{kinds * times + kinds}Q", slow["shards"], start)
        for kind in range(kinds):
            counts[kind] = list(map(sum, zip(counts[kind], numbers[kind * times:(kind + 1) * times])))
            totals[kind] += numbers[kinds * times + kind]
    kept = []
    for data in slow["calls"]:
        calls = []
        for start in range(0, len(data), slow["size"]):
            duration, began, kind, requested, thread, faults, waits, system_calls = struct.unpack_from("<8Q", data, start)
            system = struct.unpack_from(f"<{len(SYSTEM_CALLS)}Q", data, start + 64)
            depth, = struct.unpack_from("<Q", data, start + 96)
            if duration and kind < kinds and depth <= (slow["size"] - 104) // 8:  # not just being written
                calls.append({"ns": duration, "began": began, "kind": KINDS[kind], "requested": requested, "thread": thread,
                              "faults": faults, "waits": waits, "system_calls": system_calls,
                              "system": {name: time for name, time in zip(SYSTEM_CALLS, system) if time},
                              "frames": struct.unpack_from(f"<{depth}Q", data, start + 104)})
        kept.append(sorted(calls, key=lambda call: -call["ns"]))
    names = name_addresses({address for calls in kept for call in calls for address in call["frames"]}, slow["mappings"])
    for call in itertools.chain(*kept):
        call["frames"] = [name for address in call["frames"] for name in names[address]]
    return {"calls": {KINDS[kind]: {"count": sum(counts[kind]), "ns": totals[kind],
                                    **{f"p{share}": percentile(counts[kind], share) for share in (50, 99, 99.9, 99.99, 100)}}
                      for kind in range(kinds) if any(counts[kind])}, "clock_cost": slow["clock_cost"], "slowest": kept[0], "interrupted": kept[1]}


def percentile(counts: list[int], share: float) -> int:
    """The time that `share` percent of the counted calls did not exceed, to 1/16."""
    wanted, seen = sum(counts) * share / 100, 0
    for index, count in enumerate(counts):
        seen += count
        if count and seen >= wanted:
            return (STEPS + index % STEPS + 1 << index // STEPS) - 1
    return 0


def duration(ns: float) -> str:
    for size, unit in ((1e9, "s"), (1e6, "ms"), (1e3, "µs")):
        if ns >= size:
            return f"{ns / size:.{0 if ns >= 100 * size else 1}f} {unit}"
    return f"{ns:.0f} ns"


def causes(call: dict) -> str:
    """What the kernel did during a slow call."""
    parts = [f"{duration(time)} in {name}" for name, time in sorted(call["system"].items(), key=lambda item: -item[1])]
    if call["faults"]:
        parts.append(f"{call['faults']} page fault{'s' if call['faults'] > 1 else ''}")
    if call["waits"]:
        parts.append("waited for a lock or the kernel" + (f" {call['waits']} times" if call["waits"] > 1 else ""))
    return ", ".join(parts) or "nothing from the kernel: the allocator's own work"


def print_slow(sample: dict, started_here: bool) -> None:
    """How long calls took and where the slowest ones came from. `started_here`: the times of samples count from the program's start."""
    slow = sample["slow"]
    if not slow["calls"]:
        return
    longest = {kind: max((call["ns"] for call in slow["slowest"] + slow["interrupted"] if call["kind"] == kind), default=None)
               for kind in slow["calls"]}  # only of calls that took a microsecond or more
    rows = [["call", "calls", "total", "median", "99%", "99.9%", "99.99%", "slowest"]]
    for kind, row in slow["calls"].items():
        rows.append([kind, f"{row['count']:,}", *(duration(row[key]) for key in ("ns", "p50", "p99", "p99.9", "p99.99")),
                     duration(longest[kind] or row["p100"])])
    widths = [max(len(row[i]) for row in rows) for i in range(len(rows[0]))]
    print(f"\nTime in the allocator, by call (each time includes {slow['clock_cost']} ns for reading the clock)")
    for row in rows:
        print("  " + "  ".join(cell.ljust(width) if i == 0 else cell.rjust(width) for i, (cell, width) in enumerate(zip(row, widths))))

    groups: dict[tuple, list[dict]] = {}
    for call in slow["slowest"]:
        groups.setdefault((call["kind"], *interesting(call["frames"])), []).append(call)
    ordered = sorted(groups.items(), key=lambda item: -sum(call["ns"] for call in item[1]))
    if ordered:
        kept = len(slow["slowest"])
        print(f"\nThe slowest call{f's: {kept}' if kept > 1 else ''}{', by caller' if len(ordered) > 1 else ''}")
    for (kind, *frames), calls in ordered[:MAX_CALLERS]:
        worst = calls[0]
        size = f" {worst['requested']} bytes" if worst["requested"] else ""
        at = ""
        if "clock" in sample:  # not in a core dump
            before = sample["clock"] - worst["began"] / 1e9
            at = f", at {(sample['seconds'] - before) * 1e3:.0f} ms" if started_here else f", {before:.1f} s before the last look"
        many = f"{len(calls)} calls, {duration(sum(call['ns'] for call in calls))} together; the slowest: " if len(calls) > 1 else ""
        print(f"\n  {many}{kind}{size}, {duration(worst['ns'])}{at}\n    {causes(worst)}")
        print_frames(condense(frames), "    ")
    if len(ordered) > MAX_CALLERS:
        print(f"\n  and {len(ordered) - MAX_CALLERS} more callers")
    if slow["interrupted"]:
        count = len(slow["interrupted"])
        print(f"\n  Left out: {count if count < SLOWEST else f'{count} or more'} slow call{'s' if count > 1 else ''} during which the scheduler ran something "
              f"else, for up to {duration(slow['interrupted'][0]['ns'])}. That is not the allocator's time.")


def by_stack(sample: dict | None) -> dict[tuple[str, ...], dict]:
    """The callers of a resolved sample, with all block sizes of a call stack together."""
    stacks: dict[tuple[str, ...], dict] = {}
    for caller in sample["callers"]["callers"] if sample and sample.get("callers") else ():
        stack = stacks.setdefault(tuple(interesting(caller["frames"])), {"bytes": 0, "blocks": 0, "variance": 0, "sizes": {}})
        amount = caller["blocks"] * caller["block_size"]
        stack["bytes"] += amount
        stack["blocks"] += caller["blocks"]
        # Of the estimate: a block that stands for `weight` blocks was recorded with chance 1 / weight.
        weight = caller["blocks"] / caller["recorded"]
        stack["variance"] += caller["recorded"] * (weight * weight - weight) * caller["block_size"] ** 2
        stack["sizes"][caller["block_size"]] = stack["sizes"].get(caller["block_size"], 0) + amount
    return stacks


def print_callers(title: str, sample: dict, before: dict | None = None) -> None:
    """The call stacks that hold most memory in `sample`, or whose memory grew most since `before`."""
    interval, stacks, earlier = sample["callers"]["interval"], by_stack(sample), by_stack(before)
    rows = sorted(((stack["bytes"] - (earlier[frames]["bytes"] if frames in earlier else 0), frames, stack)
                   for frames, stack in stacks.items()), key=lambda row: -row[0])
    rows = [row for row in rows if row[0] > (MIB / 10 if before else 0)]
    if not rows:
        return
    print(f"\n{title}" + (f" (estimated: 1 byte in {interval} is recorded)" if interval > 1 else ""))
    for amount, frames, stack in rows[:MAX_CALLERS]:
        sizes = sorted(stack["sizes"], key=stack["sizes"].get, reverse=True)
        error = f" ±{100 * math.sqrt(stack['variance']) / amount:.0f}%" if interval > 1 else ""
        count = round(stack["blocks"])
        print(f"\n  {'+' if before else ''}{amount / MIB:.1f} MB{error}, {count} block{'s' if count != 1 else ''} of "
              + ", ".join(map(str, sizes[:3])) + " bytes" + (f" and {len(sizes) - 3} other sizes" if len(sizes) > 3 else ""))
        print_frames(condense(frames), "    ")
    if len(rows) > MAX_CALLERS:
        print(f"\n  and {len(rows) - MAX_CALLERS} more call stacks with {sum(row[0] for row in rows[MAX_CALLERS:]) / MIB:.1f} MB")
    if sample["callers"]["dropped"]:
        print(f"\n  {sample['callers']['dropped']} blocks were too many to record; use a larger --callers interval")


def print_frames(frames, indent: str) -> None:
    for name in frames[:MAX_FRAMES]:
        print(indent + (name if len(name) <= 150 else name[:147] + "..."))
    if len(frames) > MAX_FRAMES:
        print(f"{indent}... {len(frames) - MAX_FRAMES} more")
    if not frames:
        print(f"{indent}(call stacks beyond the recorder's limit)")
