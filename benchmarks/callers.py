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
import shutil
import struct
import subprocess
from types import SimpleNamespace

from common import MIB, build_c, megabytes, table

HERE = Path(__file__).resolve().parent
LIBRARY = HERE.parent / "target/heapview/librimalloc-callers.so"
INTERVAL = 1 << 16
MAX_CALLERS = 8
MAX_FRAMES = 12
# As in `callers.c`: the start of its table, the fields after that, and what its numbers for calls mean.
MAGIC = b"rimalloc-call-03"
FIELDS = ("shard", "interval", "callers", "slow", "interrupted", "clock_cost", "caller_size", "block_size", "shard_size", "slow_size",
          "kinds", "times", "steps", "shard_slots", "slow_slots", "caller_count", "block_slots", "block_count", "blocks", "dropped",
          "slow_count", "interrupted_count", "shards")
KINDS = ("allocate", "reallocate", "free")
SYSTEM_CALLS = ("mmap", "munmap", "madvise", "mprotect")
# Functions between the one that wanted memory and the allocator.
PLUMBING = re.compile(r"^(operator new|__rust_|__rdl_|__rg_|alloc::|<alloc::|<?std::(alloc|sys::alloc|__new_allocator|__allocate|"
                      r"allocator|allocator_traits|_Vector_base|__cxx11::basic_string.*::_M_(create|construct))|"
                      r"__gnu_cxx::(__)?new_allocator|llvm::(allocate_buffer|safe_malloc)|core::(alloc|ptr|ops)::)")

# The languages' own libraries, in C++ and Rust.
STANDARD = re.compile(r"^<?(?:[^<>]* as )?(?:std|core|alloc|hashbrown|__gnu_cxx)::")
# The C library's functions that call `main` or a thread's function.
STARTING = re.compile(r"^(__libc_start_|start_thread\b)")
# The same if it is stripped: it does not name those that call `main` or a thread's function, only what comes before them.
STRIPPED = re.compile(r"^(lib(c|pthread)[-.][^+ ]*\+0x|clone \(libc)")


def build() -> Path:
    """Build `callers.c`."""
    return build_c(HERE / "callers.c", LIBRARY, "-std=gnu11", "-fPIC", "-fexceptions", "-shared", "-fvisibility=hidden",
                   "-Wl,-z,initfirst", "-ldl", "-lm", "-lgcc_s", "-pthread")


class Recorder:
    """The recorder's tables in one program."""

    def __init__(self, memory, address: int):
        self.memory, self.address = memory, address

    @classmethod
    def find(cls, memory) -> Recorder | None:
        for path, start, end in memory.regions():
            if "rimalloc-callers" in path:
                with contextlib.suppress(OSError):
                    position = memory.read(start, end - start).find(MAGIC)
                    if position >= 0:
                        return cls(memory, start + position)
        return None

    def fields(self) -> SimpleNamespace:
        """What the recorder's table says now."""
        data = self.memory.read(self.address + len(MAGIC), 8 * len(FIELDS))
        return SimpleNamespace(**dict(zip(FIELDS, struct.unpack(f"<{len(FIELDS)}Q", data))))

    def read(self) -> dict[str, dict | None]:
        """What was recorded so far, for `resolve` to decode. `callers`: who has the blocks that are not freed, or None before the
        recorder started. `slow`: how long the calls took, and the slowest ones, or None if calls are not timed."""
        now, mappings, callers, slow = self.fields(), self.memory.mappings(), None, None
        if now.callers:
            callers = {"mappings": mappings, "interval": now.interval, "dropped": now.dropped, "size": now.caller_size,
                       "data": self.memory.read(now.callers, now.caller_count * now.caller_size)}
        if now.shard:
            slow = {"mappings": mappings, "table": now,
                    "shards": self.memory.read(now.shard, min(now.shards, now.shard_slots) * now.shard_size),
                    "calls": [self.memory.read(start, count * now.slow_size) for start, count in (
                        (now.slow, now.slow_count), (now.interrupted, now.interrupted_count))]}
        return {"callers": callers, "slow": slow}

    def of_block(self, start: int, size: int) -> tuple[int, ...] | None:
        """The call stack that allocated the block at `start`, if it was recorded."""
        now = self.fields()
        if not now.blocks:
            return None
        # A block that was allocated with an alignment can start later than the allocator's block.
        for address, _, caller in struct.iter_unpack("<3Q", self.memory.read(now.blocks, now.block_slots * now.block_size)):
            if start <= address < start + size:
                return caller_at(self.memory.read(now.callers + caller * now.caller_size, now.caller_size), 0)[3]
        return None


def caller_at(data: bytes, start: int) -> tuple[int, int, int, tuple[int, ...]]:
    """A `struct caller`: its block size, recorded blocks, the bytes asked for in these, and its call stack."""
    block_size, live, requested, _, depth = struct.unpack_from("<5Q", data, start)
    return block_size, live, requested, struct.unpack_from(f"<{depth}Q", data, start + 40)


def program_headers(file, header: bytes) -> list[tuple[int, int, int, int]]:
    """The program headers of the 64-bit ELF file with this header: type, position in the file, address, and size in the file."""
    start, (size, count) = struct.unpack_from("<Q", header, 32)[0], struct.unpack_from("<HH", header, 54)
    file.seek(start)
    return [(kind, position, address, stored) for kind, _, position, address, _, stored, _, _
            in struct.iter_unpack("<IIQQQQQQ", file.read(size * count))]


def file_address(path: str, offset: int) -> int | None:
    """The address that the byte at `offset` of an ELF file has in the file's own numbering."""
    with open(path, "rb") as file:
        header = file.read(64)
        if header[:6] != b"\x7fELF\x02\x01":
            return None
        for kind, position, address, stored in program_headers(file, header):
            if kind == 1 and position <= offset < position + stored:
                return address + offset - position
    return None


def symbol_tables(file, header: bytes, *, with_names: bool = True):
    """The symbol tables of the 64-bit ELF file with this header: all symbols, and the exported ones. Each comes as the text that has
    the names (or empty bytes when `with_names` is False), and an iterator over the symbols: position of the name, type, visibility,
    section or 0, address, and size."""
    start, (size, count) = struct.unpack_from("<Q", header, 40)[0], struct.unpack_from("<HH", header, 58)
    file.seek(start)
    sections = list(struct.iter_unpack("<IIQQQQIIQQ", file.read(size * count)))
    for _, kind, _, _, position, length, link, _, _, _ in sections:
        if kind in (2, 11):
            if with_names:
                name_pos, name_len = sections[link][4:6]
                file.seek(name_pos)
                names = file.read(name_len)
            else:
                names = b""
            file.seek(position)
            yield names, struct.iter_unpack("<IBBHQQ", file.read(length))


def read_constants(path: str, names: tuple[str, ...]) -> tuple[int, dict[str, bytes]]:
    """The machine that an ELF file is for, as a number, and those of these constants that the file has."""
    with open(path, "rb") as file:
        header = file.read(64)
        if header[:6] != b"\x7fELF\x02\x01":
            return 0, {}
        needles = [(name, name.encode() + b"\0") for name in names]
        places = {name: (address, size) for text, symbols in symbol_tables(file, header) for at, _, _, section, address, size in symbols
                  if section for name, needle in needles if text.startswith(needle, at)}
        found = {}
        if places:
            for kind, position, start, stored in program_headers(file, header):
                for name, (address, size) in places.items():
                    if kind == 1 and start <= address < start + stored:
                        file.seek(position + address - start)
                        found[name] = file.read(size)
    return struct.unpack_from("<H", header, 18)[0], found


def in_functions(path: str, places: list[int]) -> set[int]:
    """Those of `places` that are inside a function that the file names. A stripped library names only
    what it exports, and `addr2line` gives everything else the name of whatever comes before it."""
    found, places = set(), sorted(places)
    with open(path, "rb") as file:
        for _, symbols in symbol_tables(file, file.read(64), with_names=False):
            for _, info, _, section, begin, size in symbols:
                if section and size and info & 15 in (2, 10):  # a function that is defined here
                    first = bisect.bisect_left(places, begin)
                    found.update(places[first:bisect.bisect_left(places, begin + size, first)])
    return found


def name_addresses(groups: list[tuple[set[int], list[tuple[int, int, int, str]]]]) -> list[dict[int, list[str]]]:
    """The functions at the return addresses of each group, which comes with the files that were mapped then: innermost first
    where the compiler inlined some, with source lines if known. All in one call, because `addr2line` takes long to start."""
    located, wanted = [], {}
    for addresses, mappings in groups:
        located.append({address: next(((path, offset + address - 1 - start) for start, end, offset, path in mappings  # inside the call
                                       if start <= address - 1 < end and path.startswith("/")), None) for address in addresses})
        for path, place in filter(None, located[-1].values()):
            wanted.setdefault(path, set()).add(place)
    names = {(path, place): found for path, places in wanted.items() for place, found in name_places(path, places).items()}
    return [{address: names[where] if where else [f"{address:#x}"] for address, where in places.items()} for places in located]


def name_places(path: str, places: set[int]) -> dict[int, list[str]]:
    """The functions at these positions in a file."""
    names, inside = {place: [f"{Path(path).name}+{place:#x}"] for place in places}, {}
    with contextlib.suppress(OSError):
        inside = {address: place for place in places if (address := file_address(path, place)) is not None}
    if not inside or not shutil.which("addr2line"):
        return names
    output = subprocess.run(["addr2line", "-aCfi", "-e", path], input="\n".join(map(hex, inside)),
                            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, errors="replace").stdout
    try:
        known = in_functions(path, list(inside))
    except (OSError, struct.error):
        known = set()
    for part in re.split(r"^(?=0x[0-9a-f]+$)", output, flags=re.MULTILINE):
        address, *lines = part.splitlines() or [""]
        found = []
        for function, source in zip(lines[::2], lines[1::2]):
            source = re.sub(r" \(discriminator \d+\)$", "", source)
            has_line = not source.startswith("??") and not source.endswith(":?")
            if function != "??" and (has_line or int(address, 16) in known):
                found.append(function + (f" at {shorten(source)}" if has_line else ""))
        if found:
            if len(found) == 1 and " at " not in found[0]:
                found[0] += f" ({Path(path).name})"
            names[inside[int(address, 16)]] = found
    return names


def shorten(source: str) -> str:
    """A source line without the start of a long path."""
    parts = os.path.normpath(source).split("/")
    return "/".join(parts[-3:]) if len(parts) > 4 else source


def interesting(frames: list[str]) -> list[str]:
    """A call stack from the function that wanted memory out to `main`, or to the thread's function."""
    first = next((index for index, name in enumerate(frames) if not PLUMBING.match(name)), 0)
    last = next((index for index, name in enumerate(frames) if index > first and STARTING.match(name)), len(frames))
    program = next((end for end in range(last, first, -1) if not STRIPPED.match(frames[end - 1])), last)
    return frames[first:program]


def condense(frames) -> list[str]:
    """Shorter: of functions of a standard library that call each other, only the one the program called."""
    lines = []
    for standard, group in itertools.groupby(frames, key=lambda name: bool(STANDARD.match(name))):
        names = list(group)
        lines += [names[-1] + (f" (and {len(names) - 1} inside it)" if len(names) > 1 else "")] if standard else names
    return lines


def resolve(samples: list[dict]) -> None:
    """Decode what `Recorder.read` returned in these samples, with names for the addresses in the call stacks."""
    decoded, groups = [], []
    for sample in samples:
        for key, decode in (("callers", decode_callers), ("slow", decode_slow)):
            if sample.get(key) and "mappings" in sample[key]:
                mappings = sample[key]["mappings"]
                sample[key], stacks = decode(sample[key])
                decoded.append(stacks)
                groups.append(({address for stack in stacks for address in stack["frames"]}, mappings))
    for stacks, names in zip(decoded, name_addresses(groups)):
        for stack in stacks:
            stack["frames"] = [name for address in stack["frames"] for name in names[address]]


def decode_callers(raw: dict) -> tuple[dict, list[dict]]:
    """The callers of the recorded blocks that are not freed; also returns everything with a call stack."""
    interval, callers = raw["interval"], []
    for start in range(0, len(raw["data"]), raw["size"]):
        block_size, live, requested, frames = caller_at(raw["data"], start)
        if live:
            # A block of this size is recorded with this probability, so it stands for more than one.
            chance = -math.expm1(-requested / live / interval) if interval > 1 else 1
            callers.append({"block_size": block_size or requested / live,  # caller 0 has blocks of any size
                            "recorded": live, "blocks": live / (chance or 1), "frames": frames})
    return {"interval": interval, "dropped": raw["dropped"], "callers": callers}, callers


def decode_slow(raw: dict) -> tuple[dict, list[dict]]:
    """How long calls took, and the slowest ones, in nanoseconds; also returns everything with a call stack."""
    now = raw["table"]
    kinds, times = now.kinds, now.times
    counts, totals = [[0] * times for _ in range(kinds)], [0] * kinds
    for start in range(0, len(raw["shards"]), now.shard_size):
        numbers = struct.unpack_from(f"<{kinds * times + kinds}Q", raw["shards"], start)
        for kind in range(kinds):
            counts[kind] = list(map(sum, zip(counts[kind], numbers[kind * times:(kind + 1) * times])))
            totals[kind] += numbers[kinds * times + kind]
    kept = []
    for data in raw["calls"]:
        calls = []
        for start in range(0, len(data), now.slow_size):
            duration, began, kind, requested, thread, faults, waits, system_calls = struct.unpack_from("<8Q", data, start)
            system = struct.unpack_from(f"<{len(SYSTEM_CALLS)}Q", data, start + 64)
            depth, = struct.unpack_from("<Q", data, start + 96)
            if duration and kind < kinds and depth <= (now.slow_size - 104) // 8:  # not just being written
                calls.append({"ns": duration, "began": began, "kind": KINDS[kind], "requested": requested, "thread": thread,
                              "faults": faults, "waits": waits, "system_calls": system_calls,
                              "system": {name: time for name, time in zip(SYSTEM_CALLS, system) if time},
                              "frames": struct.unpack_from(f"<{depth}Q", data, start + 104)})
        kept.append(sorted(calls, key=lambda call: -call["ns"]))
    calls = {KINDS[kind]: {"count": sum(counts[kind]), "ns": totals[kind],
                           **{f"p{share}": percentile(counts[kind], share, now.steps) for share in (50, 99, 99.9, 99.99, 100)}}
             for kind in range(kinds) if any(counts[kind])}
    return {"calls": calls, "clock_cost": now.clock_cost, "slowest": kept[0], "interrupted": kept[1], "most_kept": now.slow_slots}, sum(kept, [])


def percentile(counts: list[int], share: float, steps: int) -> int:
    """The time that `share` percent of the counted calls did not exceed, to one of the `steps` in each power of two."""
    wanted, seen = sum(counts) * share / 100, 0
    for index, count in enumerate(counts):
        seen += count
        if count and seen >= wanted:
            return (steps + index % steps + 1 << index // steps) - 1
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
    table(f"Time in the allocator, by call (each time includes {slow['clock_cost']} ns for reading the clock)",
          ["call", "calls", "total", "median", "99%", "99.9%", "99.99%", "slowest"],
          [[kind, f"{row['count']:,}", *(duration(row[key]) for key in ("ns", "p50", "p99", "p99.9", "p99.99")),
            duration(longest[kind] or row["p100"])] for kind, row in slow["calls"].items()])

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
        print_frames(condense(frames))
    if len(ordered) > MAX_CALLERS:
        print(f"\n  and {len(ordered) - MAX_CALLERS} more callers")
    if slow["interrupted"]:
        count = len(slow["interrupted"])
        print(f"\n  Left out: {count}{' or more' if count == slow['most_kept'] else ''} slow call{'s' if count > 1 else ''} during which the "
              f"scheduler ran something else, for up to {duration(slow['interrupted'][0]['ns'])}. That is not the allocator's time.")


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
    if not before:
        print(f"  {megabytes(sum(row[0] for row in rows))} MB together; the pages have {megabytes(sample['total']['in_use'])} MB in use")
    for amount, frames, stack in rows[:MAX_CALLERS]:
        sizes = sorted(stack["sizes"], key=stack["sizes"].get, reverse=True)
        error = f" ±{100 * math.sqrt(stack['variance']) / amount:.0f}%" if interval > 1 else ""
        count = round(stack["blocks"])
        print(f"\n  {'+' if before else ''}{megabytes(amount)} MB{error}, {count} block{'s' if count != 1 else ''} of "
              + ", ".join(f"{size:.0f}" for size in sizes[:3]) + " bytes" + (f" and {len(sizes) - 3} other sizes" if len(sizes) > 3 else "")
              + ("" if frames else " on average"))
        print_frames(condense(frames))
    if len(rows) > MAX_CALLERS:
        print(f"\n  and {len(rows) - MAX_CALLERS} more call stacks with {megabytes(sum(row[0] for row in rows[MAX_CALLERS:]))} MB")
    if sample["callers"]["dropped"]:
        print(f"\n  {sample['callers']['dropped']} blocks were too many to record; use a larger --callers interval")


def print_frames(frames) -> None:
    for name in frames[:MAX_FRAMES]:
        print("    " + (name if len(name) <= 150 else name[:147] + "..."))
    if len(frames) > MAX_FRAMES:
        print(f"    ... {len(frames) - MAX_FRAMES} more")
    if not frames:
        print("    (call stacks beyond the recorder's limit)")
