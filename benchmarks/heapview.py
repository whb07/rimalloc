#!/usr/bin/env python3
"""Show what rimalloc is doing inside a running program, from outside it.

    heapview.py -- git log --stat          run a program and sample it until it exits
    heapview.py --pid 1234                 one look at a running program
    heapview.py --pid 1234 --seconds 10    sample a running program
    heapview.py --core FILE                look at a core dump
    heapview.py --pid 1234 --explain 0x7f5e10a4c040
                                           what an address in the program is; also with --core

Works on ordinary release builds: the library carries a table of its structure layouts
(`src/allocator/inspect.rs`) and this reads the structures through /proc/PID/mem. The program
is not slowed down, except for the moments it is stopped with --freeze.

Three amounts are shown for the memory in allocator pages:
  handed out   the pages' whole block area
  touched      the blocks the page has made available so far; the rest was never written
  in use       the blocks the program holds, and those another thread freed that the owning
               thread has not taken back yet

Reading a program that this did not start needs the same rights as a debugger: usually sudo.
"""
from __future__ import annotations

import argparse
import contextlib
from collections import defaultdict
import json
import os
from pathlib import Path
import signal
import struct
import subprocess
import sys
import time

import retention

MAGIC = b"rimalloc-view-01"
MIB = 1 << 20
MAX_SAMPLES = 2000
AMOUNTS = ("handed_out", "touched", "in_use")
# Counters worth showing as they grow; `--json` has every counter.
EVENTS = {"new pages": "pages", "abandoned": "pages_abandoned",
          "reclaimed": "pages_reclaim_on_alloc", "commits": "commit_calls", "purges": "purge_calls"}


NOT_FOUND = ("no rimalloc with a layout table was found: the program may use another allocator or "
             "an older rimalloc, or have finished too soon")


class ViewError(Exception):
    """The allocator's state cannot be read; the message says why."""


class LiveMemory:
    """The memory of a running process."""

    def __init__(self, pid: int):
        self.pid = pid
        try:
            self.file = os.open(f"/proc/{pid}/mem", os.O_RDONLY)
        except PermissionError:
            raise ViewError(f"not allowed to read process {pid}: run this with sudo, "
                            "or let it start the program") from None

    def read(self, address: int, size: int) -> bytes:
        data = os.pread(self.file, size, address) if address < 1 << 63 else b""
        if len(data) != size:
            raise OSError(f"short read at {address:#x}")
        return data

    def regions(self) -> list[tuple[int, int]]:
        """Private file-backed mappings, where the table can be, the likeliest first."""
        found = []
        for line in Path(f"/proc/{self.pid}/maps").read_text().splitlines():
            fields = line.split(maxsplit=5)
            if len(fields) == 6 and fields[5].startswith("/") and fields[1][0] == "r" and fields[1][2:] == "-p":
                start, end = (int(part, 16) for part in fields[0].split("-"))
                found.append(("rimalloc" not in fields[5], start, end))
        return [(start, end) for _, start, end in sorted(found)]

    def thread_name(self, thread: int) -> str | None:
        try:
            return Path(f"/proc/{self.pid}/task/{thread}/comm").read_text().strip()
        except OSError:
            return None

    def close(self) -> None:
        os.close(self.file)


class CoreMemory:
    """The memory saved in a core dump. Pages of a file that the process had not changed are
    usually left out of the dump, so those are read from the file itself."""

    def __init__(self, path: Path):
        self.file = open(path, "rb")
        header = self.file.read(64)
        if header[:6] != b"\x7fELF\x02\x01" or struct.unpack_from("<H", header, 16)[0] != 4:
            raise ViewError(f"{path} is not a 64-bit core dump")
        self.segments, self.mapped, self.threads = [], [], set()
        self.program = ""
        offset, (size, count) = struct.unpack_from("<Q", header, 32)[0], struct.unpack_from("<HH", header, 54)
        for index in range(count):
            self.file.seek(offset + index * size)
            kind, _, position, address, _, stored, _, _ = struct.unpack("<IIQQQQQQ", self.file.read(56))
            if kind == 1:
                self.segments.append((address, stored, position))
            elif kind == 4:
                self.file.seek(position)
                self.read_notes(self.file.read(stored))

    def read_notes(self, notes: bytes) -> None:
        position = 0
        while position + 12 <= len(notes):
            name_size, size, kind = struct.unpack_from("<III", notes, position)
            start = position + 12 + (name_size + 3 & ~3)
            note = notes[start:start + size]
            position = start + (size + 3 & ~3)
            if kind == 1:  # NT_PRSTATUS, one for each thread
                self.threads.add(struct.unpack_from("<i", note, 32)[0])
            elif kind == 3:  # NT_PRPSINFO
                self.program = note[40:56].split(b"\0")[0].decode(errors="replace")
            elif kind == 0x46494C45:  # NT_FILE
                count, page = struct.unpack_from("<QQ", note)
                paths = note[16 + 24 * count:].split(b"\0")
                for index in range(count):
                    begin, end, offset = struct.unpack_from("<QQQ", note, 16 + 24 * index)
                    self.mapped.append((begin, end, offset * page, os.fsdecode(paths[index])))

    def stored(self, address: int, size: int) -> bytes:
        """What the dump holds from `address` on, up to `size` bytes of one segment."""
        for start, length, position in self.segments:
            if start <= address < start + length:
                self.file.seek(position + address - start)
                return self.file.read(min(size, start + length - address))
        return b""

    def read(self, address: int, size: int) -> bytes:
        parts = []
        while size:
            part = self.stored(address, size) or self.read_mapped(address, size)
            if not part:
                raise OSError(f"{address:#x} is not in the core dump")
            parts.append(part)
            address, size = address + len(part), size - len(part)
        return b"".join(parts)

    def read_mapped(self, address: int, size: int) -> bytes:
        for start, end, offset, path in self.mapped:
            if start <= address < end:
                self.check_unchanged(path)
                with open(path, "rb") as file:
                    file.seek(offset + address - start)
                    return file.read(min(size, end - address))
        return b""

    def check_unchanged(self, path: str) -> None:
        """The start of a library, with its build ID, is in the dump."""
        start = next((begin for begin, _, offset, name in self.mapped if name == path and offset == 0), None)
        saved = self.stored(start, 4096) if start is not None else b""
        try:
            with open(path, "rb") as file:
                same = file.read(len(saved)) == saved
        except FileNotFoundError:
            raise ViewError(f"the core dump needs {path}, which is gone") from None
        if not same:
            raise ViewError(f"{path} has changed since the core dump was made")

    def regions(self) -> list[tuple[int, int]]:
        found = [("rimalloc" not in path, start, end) for start, end, _, path in self.mapped
                 if len(self.stored(start, end - start)) == end - start]
        return [(start, end) for _, start, end in sorted(found)]

    def thread_name(self, thread: int) -> str | None:
        return self.program if thread in self.threads else None

    def close(self) -> None:
        self.file.close()


class Layout:
    """Where the allocator's structures and their fields are, from its own table."""

    def __init__(self, memory, address: int):
        structs, count, self.subproc, self.thp_armed = struct.unpack("<4Q", memory.read(address + len(MAGIC), 32))
        self.offsets: dict[str, dict[str, int]] = {}
        self.sizes: dict[str, int] = {}
        for index in range(count):
            names, length, offsets, size = struct.unpack("<4Q", memory.read(structs + 32 * index, 32))
            name, *fields = memory.read(names, length).decode("ascii").split()
            self.offsets[name] = dict(zip(fields, struct.unpack(f"<{len(fields)}Q", memory.read(offsets, 8 * len(fields)))))
            self.sizes[name] = size
        self.constants = self.offsets["constants"]

    @classmethod
    def find(cls, memory) -> Layout | None:
        """The layout of the rimalloc in `memory`, or None if there is none (yet)."""
        for start, end in memory.regions():
            try:
                data = memory.read(start, end - start)
            except OSError:
                continue
            position = data.find(MAGIC)
            while position >= 0:
                try:
                    return cls(memory, start + position)
                except (OSError, OverflowError, ValueError, KeyError, struct.error):
                    # Another copy of the text, or a library that is still being loaded.
                    position = data.find(MAGIC, position + 1)
        return None


class Reader:
    """Reads the allocator's structures. The program may change them at the same time, so
    records that make no sense are counted in `skipped` rather than trusted."""

    def __init__(self, memory, layout: Layout):
        self.memory, self.layout = memory, layout
        fields = layout.offsets["Page"]
        order = sorted(fields, key=fields.get)
        # The page fields in one unpacking: pointers and sizes are 8 bytes, block counts 2.
        parts, position = ["<"], 0
        for name in order:
            code, width = ("H", 2) if name in ("used", "capacity", "reserved") else ("Q", 8)
            parts.append(f"{fields[name] - position}x{code}")
            position = fields[name] + width
        self.page_struct = struct.Struct("".join(parts) + f"{layout.sizes['Page'] - position}x")
        self.page_fields = order
        self.skipped = 0

    def word(self, address: int) -> int:
        return struct.unpack("<Q", self.memory.read(address, 8))[0]

    def record(self, name: str, address: int):
        """The structure `name` at `address`, as a function from field to value."""
        data, offsets = self.memory.read(address, self.layout.sizes[name]), self.layout.offsets[name]
        return data, lambda field, index=0: struct.unpack_from("<Q", data, offsets[field] + 8 * index)[0]

    def bits(self, address: int, kind: str = "Bitmap") -> int:
        """All bits of a bitmap as one integer."""
        if not address:
            return 0
        size = self.layout.sizes[kind]
        chunks = self.word(address + self.layout.offsets[kind]["chunk_count"])
        if chunks > 512:
            raise OSError("not a bitmap")
        return int.from_bytes(self.memory.read(address + size, 64 * chunks), "little")

    def page(self, address: int, data: bytes, offset: int = 0) -> dict | None:
        page = dict(zip(self.page_fields, self.page_struct.unpack_from(data, offset)))
        page["address"] = address
        valid = page["block_size"] and page["used"] <= page["capacity"] <= page["reserved"] and page["start"]
        if not valid:
            self.skipped += 1
        return page if valid else None

    def list(self, head: int, name: str, link: str):
        """Follow a linked list of structures."""
        seen = set()
        while head:
            if head in seen or len(seen) > 100_000:
                raise OSError("a list changed while it was read")
            seen.add(head)
            data, field = self.record(name, head)
            yield head, data, field
            head = field(link)

    def add_counters(self, totals: dict, name: str, data: bytes) -> None:
        """Add the statistics held by a subprocess, heap or thread heap to `totals`."""
        offsets, stat = self.layout.offsets[name], self.layout.offsets["StatCount"]
        for field, has_current in self.layout.offsets["StatKinds"].items():
            total, = struct.unpack_from("<q", data, offsets[field] + (stat["total"] if has_current else 0))
            totals[field] += total
            if has_current:
                totals[field + ".current"] += struct.unpack_from("<q", data, offsets[field] + stat["current"])[0]

    def snapshot(self) -> dict:
        """The allocator's state now: arenas, heaps' pages, thread heaps and counters."""
        layout, self.skipped = self.layout, 0
        slice_size, page_size = layout.constants["slice_size"], layout.sizes["Page"]
        counters: dict[str, int] = defaultdict(int)
        data, subproc = self.record("Subproc", layout.subproc)
        self.add_counters(counters, "AtomicStats", data[layout.offsets["Subproc"]["stats"]:])
        arenas = []
        for index in range(subproc("arena_count")):
            address = subproc("arenas", index)
            if address:
                arenas.append((index, address, self.record("Arena", address)[1]))
        pages: dict[int, dict] = {}
        threads: dict[int, dict] = {}
        queues, abandoned = [], []
        for _, data, heap in self.list(subproc("heaps"), "HeapMeta", "next"):
            self.add_counters(counters, "AtomicStats", data[layout.offsets["HeapMeta"]["stats"]:])
            abandoned.append(heap("os_abandoned_pages"))
            for index, address, arena in arenas:
                table = heap("arena_pages", index)
                bits = self.bits(self.word(table + layout.offsets["ArenaPages"]["pages"])) if table else 0
                if not bits:
                    continue
                low = (bits & -bits).bit_length() - 1
                first = arena("pages_meta") + low * page_size
                raw = self.memory.read(first, (bits.bit_length() - low) * page_size)
                bits >>= low
                while bits:
                    offset = (bits & -bits).bit_length() - 1
                    bits &= bits - 1
                    page = self.page(first + offset * page_size, raw, offset * page_size)
                    if page:
                        pages[page["address"]] = page
            for theap, data, field in self.list(heap("theaps"), "ThreadHeap", "hnext"):
                self.add_counters(counters, "ThreadStats", data[layout.offsets["ThreadHeap"]["stats"]:])
                _, tld = self.record("Tld", field("tld"))
                threads[theap] = {"id": tld("thread_id"), "sequence": tld("thread_seq"), "heap": heap("heap_seq")}
                for bin_index in range(layout.constants["bin_count"]):
                    queue = layout.offsets["ThreadHeap"]["pages"] + bin_index * layout.sizes["PageQueue"]
                    first, = struct.unpack_from("<Q", data, queue + layout.offsets["PageQueue"]["first"])
                    if first:
                        queues.append(first)
        # Pages outside the arenas, such as very large blocks, are only on these lists. Skip
        # the walk when the arenas already account for every page.
        if len(pages) < counters["pages.current"]:
            for head in queues + abandoned:
                seen = 0
                while head and seen <= counters["pages.current"]:
                    seen += 1
                    page = pages.get(head) or self.page(head, self.memory.read(head, page_size))
                    if not page:
                        break
                    pages[head] = page
                    head = page["next"]
        described = []
        for index, address, arena in arenas:
            free = self.bits(arena("slices_free"), "BinnedBitmap")
            dirty = self.bits(arena("slices_dirty"))
            described.append({
                "index": index, "address": address, "size": arena("slice_count") * slice_size,
                "taken": (arena("slice_count") - free.bit_count()) * slice_size,
                "idle_used_before": (free & dirty).bit_count() * slice_size,
                "never_used": (free & ~dirty).bit_count() * slice_size,
                "waiting_for_purge": (free & self.bits(arena("slices_purge"))).bit_count() * slice_size})
        return {"pages": pages, "threads": threads, "arenas": described, "counters": dict(counters),
                "huge_pages_on": self.memory.read(layout.thp_armed, 1) != b"\0", "skipped": self.skipped}


def summarize(state: dict, layout: Layout) -> dict:
    """Total a snapshot's pages by kind, block size and owning thread."""
    limits = [(layout.constants[f"{kind}_max"], kind) for kind in ("small", "medium", "large")]
    groups: dict[str, dict] = {"kinds": {}, "sizes": {}, "owners": {}}
    total = dict.fromkeys(("pages", *AMOUNTS), 0)
    for page in state["pages"].values():
        size = page["block_size"]
        amounts = {"pages": 1, "handed_out": page["reserved"] * size, "touched": page["capacity"] * size,
                   "in_use": page["used"] * size}
        kind = next((kind for limit, kind in limits if size <= limit), "one block")
        # The two lowest bits are flags, and an abandoned page has no thread above them.
        owned = page["xthread_id"] >> 3 and page["theap"] in state["threads"]
        for group, key in (("kinds", kind), ("sizes", size), ("owners", page["theap"] if owned else 0)):
            row = groups[group].setdefault(key, dict.fromkeys(total, 0))
            for name, value in amounts.items():
                row[name] += value
        for name, value in amounts.items():
            total[name] += value
    return {"total": total, **groups}


def thread_names(memory, state: dict) -> dict[int, str]:
    """A label for every thread heap. The thread's number is in its descriptor, whose layout is
    only known for glibc on x86-64, so it must be the number of a thread of the process."""
    names = {}
    for address, thread in state["threads"].items():
        try:
            tid, = struct.unpack("<i", memory.read(thread["id"] + 720, 4))
            name = memory.thread_name(tid)
        except OSError:
            name = None
        names[address] = ((f"{name} ({tid})" if name else f"thread {thread['sequence']}")
                          + (f", heap {thread['heap']}" if thread["heap"] else ""))
    return names


def explain(reader: Reader, address: int) -> list[str]:
    """What `address` is: its block, whether that is free, its page and its owner."""
    state, constants = reader.snapshot(), reader.layout.constants
    page = next((page for page in state["pages"].values()
                 if page["start"] <= address < page["start"] + page["reserved"] * page["block_size"]), None)
    if page is None:
        for arena in state["arenas"]:
            if arena["address"] <= address < arena["address"] + arena["size"]:
                return [f"{address:#x}: in arena {arena['index']}, but not in a page: free memory, or the arena's own records"]
        return [f"{address:#x}: not memory that rimalloc manages now"]
    size = page["block_size"]
    index, offset = divmod(address - page["start"], size)
    block = address - offset
    if index >= page["capacity"]:
        status = "never handed out"
    elif page["used"] == 0:
        status = "free"
    elif constants["encoded_free_lists"]:
        status = "unknown, because this build encodes its free lists"
    else:
        status = "in use"
        # Another thread's frees wait on `xthread_free`, whose lowest bit is a flag.
        for field, meaning in (("free", "free"), ("local_free", "free"),
                               ("xthread_free", "freed by another thread; the page's owner has not taken it back yet")):
            following, steps = page[field] & ~1, 0
            while following and steps <= page["reserved"]:
                if following == block:
                    status = meaning
                following, steps = reader.word(following), steps + 1
            if steps > page["reserved"]:
                status = "unknown: the page's free list is damaged"
                break
    owner = thread_names(reader.memory, state).get(page["theap"]) if page["xthread_id"] >> 3 else None
    lines = [f"{address:#x}: {status}",
             f"  block  {block:#x}, {size} bytes, number {index} in its page"
             + (f"; the address is {offset} bytes into it" if offset else ""),
             f"  page   {page['reserved']} blocks: {page['used']} in use, {page['capacity']} touched",
             f"  owner  {owner or 'none, the page is abandoned'}"]
    if index < page["capacity"]:
        data = reader.memory.read(block, min(size, 64))
        lines += [f"  +{at:<4}  {data[at:at + 16].hex(' ', 8)}" for at in range(0, len(data), 16)]
    return lines


def describe(reader: Reader) -> dict:
    """A snapshot with its totals, without the lists of pages and threads."""
    state = reader.snapshot()
    return {"names": thread_names(reader.memory, state), **{key: state[key] for key in (
        "arenas", "counters", "huge_pages_on", "skipped")}, **summarize(state, reader.layout)}


def open_reader(memory) -> Reader | None:
    layout = Layout.find(memory)
    return Reader(memory, layout) if layout else None


class Freeze:
    """Stops a process for as long as it is being read, unless it was stopped already."""

    def __init__(self, pid: int | None, wanted: bool):
        self.pid, self.wanted = pid, wanted

    def states(self) -> set[str]:
        return {(task / "stat").read_text().rsplit(")", 1)[1].split()[0] for task in Path(f"/proc/{self.pid}/task").iterdir()}

    def __enter__(self):
        self.wanted = self.wanted and self.states() != {"T"}
        if self.wanted:
            os.kill(self.pid, signal.SIGSTOP)
            deadline = time.monotonic() + 1
            while self.states() - {"T", "Z", "X"} and time.monotonic() < deadline:
                time.sleep(.0002)

    def __exit__(self, *_):
        if self.wanted:
            os.kill(self.pid, signal.SIGCONT)


class Viewer:
    """Samples one process."""

    def __init__(self, pid: int, freeze: bool):
        self.pid, self.freeze = pid, freeze
        self.memory = LiveMemory(pid)
        self.reader: Reader | None = None
        self.start = time.monotonic()

    def sample(self) -> dict | None:
        """The state now, or None while there is nothing (consistent) to read."""
        try:
            with Freeze(self.pid, self.freeze):
                began = time.monotonic()
                self.reader = self.reader or open_reader(self.memory)
                if self.reader is None:
                    return None
                state = describe(self.reader)
                if not state["counters"]["heaps.current"]:
                    return None  # not initialized yet
                kernel = retention.sample(self.pid, "heapview")
            return {"pid": self.pid, "seconds": began - self.start, "read_seconds": time.monotonic() - began,
                    "kernel": kernel, **state}
        except (OSError, struct.error, ValueError):
            # It changed underneath the reader, replaced its program, or exited.
            self.reader = None
            self.memory.close()
            self.memory = LiveMemory(self.pid)
            return None


def watch(viewer: Viewer, alive, interval: float, seconds: float | None) -> list[dict]:
    """Sample while `alive()`, more slowly when reading takes long or the run does."""
    samples: list[dict] = []
    deadline = time.monotonic() + seconds if seconds else None
    while alive() and (deadline is None or time.monotonic() < deadline):
        began = time.monotonic()
        try:
            sample = viewer.sample()
        except (FileNotFoundError, ProcessLookupError):
            break
        if sample:
            samples.append(sample)
        if len(samples) > MAX_SAMPLES:
            peak = max(samples, key=lambda s: s["kernel"]["rss_bytes"])
            samples = [s for i, s in enumerate(samples) if i % 2 == 0 or s is peak]
            interval *= 2
        time.sleep(max(interval, 9 * (time.monotonic() - began)) if sample else interval / 4)
    return samples


def megabytes(value: float) -> str:
    return f"{value / MIB:.1f}"


def table(title: str, columns: list[str], rows: list[list], note: str = "") -> None:
    if not rows:
        return
    rows = [[str(cell) for cell in row] for row in rows]
    widths = [max(len(row[i]) for row in [columns, *rows]) for i in range(len(columns))]
    print(f"\n{title}")
    for row in [columns, *rows]:
        print("  " + "  ".join(cell.ljust(width) if i == 0 else cell.rjust(width)
                               for i, (cell, width) in enumerate(zip(row, widths))))
    if note:
        print(f"  {note}")


def print_state(sample: dict, limit: int = 12) -> None:
    """The memory at one moment, in detail."""
    columns = ["pages", "handed out", "touched", "in use"]

    def rows(group: dict, label) -> tuple[list[list], str]:
        ordered = sorted(group.items(), key=lambda item: -item[1]["handed_out"])
        hidden = ordered[limit:]
        note = f"and {len(hidden)} more, {megabytes(sum(row['handed_out'] for _, row in hidden))} MB handed out" if hidden else ""
        return [[label(key), row["pages"], *(megabytes(row[a]) for a in AMOUNTS)] for key, row in ordered[:limit]], note

    kinds, _ = rows(sample["kinds"], str)
    total = sample["total"]
    table("By page kind (MB)", ["kind", *columns],
          [*kinds, ["total", total["pages"], *(megabytes(total[a]) for a in AMOUNTS)]])
    table("By block size (MB)", ["bytes", *columns], *rows(sample["sizes"], str))
    table("By owner (MB)", ["owner", *columns], *rows(sample["owners"], lambda key: sample["names"].get(key, "abandoned")))
    if 0 in sample["owners"]:
        print("  abandoned: pages of threads that exited, and full pages that running threads gave up")
    parts = ("size", "taken", "idle_used_before", "never_used", "waiting_for_purge")
    table("Arenas (MB)", ["arena", *(part.replace("_", " ") for part in parts)],
          [[arena["index"], *(megabytes(arena[part]) for part in parts)] for arena in sample["arenas"][:limit]])
    kernel = sample.get("kernel")
    if kernel:
        print(f"\nKernel: {megabytes(kernel['rss_bytes'])} MB resident, {megabytes(kernel['huge_bytes'])} MB of it in huge pages")
    print(f"\nHuge pages were {'on' if sample['huge_pages_on'] else 'not switched on'}.")
    if sample["skipped"]:
        print(f"{sample['skipped']} page records changed while they were read and are left out; --freeze avoids that")


def print_timeline(samples: list[dict], rows: int = 12) -> None:
    peak = max(samples, key=lambda s: s["kernel"]["rss_bytes"])
    step = max(1, len(samples) / rows)
    chosen = sorted({int(i * step) for i in range(rows) if int(i * step) < len(samples)}
                    | {len(samples) - 1, samples.index(peak)})
    lines, before = [], None
    for index in chosen:
        sample = samples[index]
        now = {name: sample["counters"][field] for name, field in EVENTS.items()}
        now["faults"] = sample["kernel"]["minor_faults"] + sample["kernel"]["major_faults"]
        lines.append([f"{sample['seconds'] * 1e3:.0f} ms" + (" *" if sample is peak else ""),
                      *(megabytes(sample["total"][a]) for a in AMOUNTS), megabytes(sample["kernel"]["rss_bytes"]),
                      megabytes(sample["kernel"]["huge_bytes"]),
                      *(now[name] - (before[name] if before else 0) for name in ("faults", *EVENTS))])
        before = now
    read = sorted(sample["read_seconds"] for sample in samples)[len(samples) // 2]
    table(f"Timeline: {len(samples)} samples, {read * 1e3:.1f} ms to read each",
          ["time", "handed out", "touched", "in use", "resident", "huge", "faults", *EVENTS], lines,
          "* peak. Memory in MB; the counts on the right are since the row above.")
    switched = next((sample for sample in samples if sample["huge_pages_on"]), None)
    if switched is samples[0]:
        print("\nHuge pages were already on at the first sample.")
    elif switched:
        print(f"\nHuge pages switched on by {switched['seconds'] * 1e3:.0f} ms, with "
              f"{megabytes(switched['total']['touched'])} MB touched.")
    print(f"\n--- At the peak, {peak['seconds'] * 1e3:.0f} ms ---")
    print_state(peak)


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--pid", type=int, help="a running process")
    parser.add_argument("--core", type=Path, metavar="FILE", help="a core dump")
    parser.add_argument("--explain", type=lambda text: int(text, 0), metavar="ADDRESS",
                        help="say what this address is; stops a running program for a moment")
    parser.add_argument("--seconds", type=float, help="how long to sample (default: until exit; with --pid, once)")
    parser.add_argument("--interval-ms", type=float, default=20, help="time between samples; longer if reading is slow")
    parser.add_argument("--freeze", action="store_true", help="stop the program during each sample, for exact numbers")
    parser.add_argument("--library", help="rimalloc .so to preload (default: build the working tree); "
                                          "'none' if the program has rimalloc linked in")
    parser.add_argument("--json", type=Path, help="write every sample to this file")
    parser.add_argument("command", nargs="*", help="program to run, after --")
    args = parser.parse_args(argv)
    if sum(map(bool, (args.command, args.pid, args.core))) != 1:
        parser.error("give a program to run, after --, or --pid, or --core")
    if args.explain is not None and args.command:
        parser.error("--explain needs --pid or --core")
    return args


def run(args: argparse.Namespace) -> int:
    code, once = 0, False
    if args.core or args.explain is not None:
        memory = CoreMemory(args.core) if args.core else LiveMemory(args.pid)
        with contextlib.closing(memory), Freeze(args.pid, not args.core):
            reader = open_reader(memory)
            if reader is None:
                raise ViewError(NOT_FOUND)
            if args.explain is not None:
                print("\n".join(explain(reader, args.explain)))
                return 0
            samples, once = [describe(reader)], True
    elif args.pid:
        viewer = Viewer(args.pid, args.freeze)
        once = args.seconds is None
        if once:
            samples = [sample for _ in range(20) if (sample := viewer.sample())][:1]
        else:
            samples = watch(viewer, lambda: True, args.interval_ms / 1e3, args.seconds)
    else:
        environment = dict(os.environ)
        if args.library != "none":
            if args.library is None:
                import bench
                args.library = bench.build(bench.default_jobs(), harness=False)["rust_library"]
            environment["LD_PRELOAD"] = str(Path(args.library).resolve(strict=True))
        process = subprocess.Popen(args.command, env=environment)
        try:
            samples = watch(Viewer(process.pid, args.freeze), lambda: process.poll() is None,
                            args.interval_ms / 1e3, args.seconds)
            code = process.wait()
        except BaseException:
            process.kill()
            process.wait()
            raise
        if code:
            print(f"note: the program exited with status {code}", file=sys.stderr)
    if not samples:
        raise ViewError(NOT_FOUND)
    if args.json:
        args.json.write_text(json.dumps(samples) + "\n")
    print_state(samples[0]) if once else print_timeline(samples)
    return code


def main(argv: list[str] | None = None) -> int:
    try:
        return run(parse_args(sys.argv[1:] if argv is None else argv))
    except (ViewError, OSError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    except KeyboardInterrupt:
        return 130


if __name__ == "__main__":
    raise SystemExit(main())
