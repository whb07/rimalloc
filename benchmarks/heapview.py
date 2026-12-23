#!/usr/bin/env python3
"""Show what rimalloc is doing inside a running program, from outside it.

    heapview.py -- git log --stat          run a program and sample it until it exits
    heapview.py --pid 1234                 one look at a running program
    heapview.py --pid 1234 --seconds 10    sample a running program
    heapview.py --callers -- jq . file     also record which functions allocated the memory
    heapview.py --slow -- jq . file        also time every call, and explain the slowest
    heapview.py --decisions -- jq . file   also count why the allocator did what it did
    heapview.py --core FILE                look at a core dump
    heapview.py --pid 1234 --explain 0x7f5e10a4c040
                                           what an address in the program is; also with --core
    heapview.py --core FILE --check        look for damaged free lists; also with --pid

Works on ordinary release builds: the library carries a table of its structure layouts
(`core/src/allocator/inspect.rs`) and this reads the structures through /proc/PID/mem. The program
is not slowed down, except that its mmap calls may have to wait for a sample, about 10 ms for every
GB that is not in huge pages. It is only stopped with --freeze and --explain, and by --check to
look again at pages that seem damaged.

The details are shown for the sample with most memory in use. Memory that is freed often stays
resident for a while, so the most resident memory can be at another time, and is shown apart.
What happens between two samples is only seen in the counts, and in what --slow keeps.

Child processes are sampled too, except those that end within a few milliseconds. If there are
any, a list shows them, and the details are those of the program with most memory in use, or of
the one among those with --program's text in their command.

Three amounts are shown for the memory in allocator pages:
  handed out   the pages' whole block area
  touched      the blocks the page has made available so far; it has not written the rest
  in use       the blocks the program holds, and those another thread freed that the owning
               thread has not taken back yet

Reading a program that this did not start needs the same rights as a debugger: usually sudo.
"""
from __future__ import annotations

import _thread
import argparse
from collections import Counter, defaultdict
import contextlib
import ctypes
import functools
import itertools
import json
from operator import itemgetter
import os
from pathlib import Path
import queue
import re
import signal
import struct
import subprocess
import sys
import time
import traceback

import callers
from common import MIB, megabytes, table
import decisions
import retention

ROOT = Path(__file__).resolve().parent.parent
MAGIC = b"rimalloc-view-03"
MAX_SAMPLES = 2000
MAX_ROWS = 12
MAX_PROGRAMS = 20
AMOUNTS = ("handed_out", "touched", "in_use")
# Counters worth showing as they grow; `--json` has every counter.
EVENTS = {"new pages": "pages", "abandoned": "pages_abandoned",
          "reclaimed": "pages_reclaim_on_alloc", "commits": "commit_calls", "purges": "purge_calls"}
# The lists a free block can be on.
FREE_LISTS = {"free": "free", "local_free": "free",
              "xthread_free": "freed by another thread; the page's owner has not taken it back yet"}
STOPPED = {"T", "t", "Z", "X"}  # by a signal or a debugger, or exited
SEIZE, INTERRUPT = 0x4206, 0x4207  # requests to `ptrace`
WORD = (1 << 64) - 1

NOT_FOUND = ("no rimalloc with a layout table was found: the program may use another allocator or "
             "an older rimalloc, or have finished too soon")


class ViewError(Exception):
    """The allocator's state cannot be read; the message says why."""


class LiveMemory:
    """The memory of a running process. If it was closed, `read` opens it again."""

    def __init__(self, pid: int):
        self.pid = pid
        self.file: int | None = None
        self.open()

    def open(self) -> None:
        try:
            self.file = os.open(f"/proc/{self.pid}/mem", os.O_RDONLY)
        except PermissionError:
            raise ViewError(f"not allowed to read process {self.pid}: run this with sudo, "
                            "or let it start the program") from None

    def read(self, address: int, size: int) -> bytes:
        if self.file is None:
            self.open()
        data = os.pread(self.file, size, address) if address < 1 << 63 else b""
        if len(data) != size:
            raise OSError(f"short read at {address:#x}")
        return data

    def mapped_files(self):
        """The mappings of files: start, end, offset in the file, path, permissions."""
        for line in Path(f"/proc/{self.pid}/maps").read_text().splitlines():
            fields = line.split(maxsplit=5)
            if len(fields) == 6 and fields[5].startswith("/"):
                start, end = (int(part, 16) for part in fields[0].split("-"))
                yield start, end, int(fields[2], 16), fields[5], fields[1]

    def mappings(self) -> list[tuple[int, int, int, str]]:
        return [mapping[:4] for mapping in self.mapped_files()]

    def regions(self) -> list[tuple[str, int, int]]:
        """Private mappings of programs and libraries, where the table can be: path, start and end.
        Other files are left alone, because reading them would load them into the process's memory."""
        mappings = list(self.mapped_files())
        programs = {path for *_, path, permissions in mappings if "x" in permissions}
        return [(path, start, end) for start, end, _, path, permissions in mappings
                if path in programs and permissions[0] == "r" and permissions[2:] == "-p"]

    @staticmethod
    def clock() -> float | None:
        """The time that the allocator's own times are to be compared with."""
        return time.monotonic()

    def thread_name(self, thread: int) -> str | None:
        try:
            return Path(f"/proc/{self.pid}/task/{thread}/comm").read_text().strip()
        except OSError:
            return None

    def close(self) -> None:
        if self.file is not None:
            os.close(self.file)
            self.file = None


class CoreMemory:
    """The memory saved in a core dump. Pages of a file that the process had not changed are
    usually left out of the dump, so those are read from the file itself."""

    def __init__(self, path: Path):
        self.file = open(path, "rb")
        header = self.file.read(64)
        if header[:6] != b"\x7fELF\x02\x01" or struct.unpack_from("<H", header, 16)[0] != 4:
            raise ViewError(f"{path} is " + ("compressed: `coredumpctl dump -o FILE` writes a core dump that can be read"
                                             if path.suffix in (".zst", ".lz4", ".xz") else "not a 64-bit core dump"))
        self.segments, self.mapped, self.threads = [], [], set()
        self.program = ""
        for kind, position, address, stored in callers.program_headers(self.file, header):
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

    def saved_start(self, path: str) -> bytes:
        """The start of a mapped file, if it is in the dump: that of a program or library is, with its build ID."""
        start = next((begin for begin, _, offset, name in self.mapped if name == path and offset == 0), None)
        return self.stored(start, 4096) if start is not None else b""

    def check_unchanged(self, path: str) -> None:
        saved = self.saved_start(path)
        try:
            with open(path, "rb") as file:
                same = file.read(len(saved)) == saved
        except FileNotFoundError:
            raise ViewError(f"the core dump needs {path}, which is gone") from None
        if not same:
            raise ViewError(f"{path} has changed since the core dump was made")

    def unverifiable(self, address: int) -> str | None:
        """The file that was mapped at this address, if the dump does not have its start. Some kernels leave that out, and
        then a change of the file goes unnoticed."""
        path = next((path for start, end, _, path in self.mapped if start <= address < end), None)
        return path if path and not self.saved_start(path) else None

    def mappings(self) -> list[tuple[int, int, int, str]]:
        return self.mapped

    def regions(self) -> list[tuple[str, int, int]]:
        """Mapped files, where the table can be: first those in the dump, then the parts of
        programs and libraries that are not, because the process never changed them."""
        saved, others = [], []
        for start, end, _, path in self.mapped:
            if len(self.stored(start, end - start)) == end - start:
                saved.append((path, start, end))
            elif self.is_program(path):
                others.append((path, start, end))
        return saved + others

    def is_program(self, path: str) -> bool:
        """Whether this is a program or library, also if it is gone since."""
        start = self.saved_start(path)
        if not start and os.path.isfile(path):
            with contextlib.suppress(OSError), open(path, "rb") as file:
                start = file.read(4)
        return start.startswith(b"\x7fELF")

    @staticmethod
    def clock() -> float | None:
        return None  # when the dump was made is not known on this clock

    def thread_name(self, thread: int) -> str | None:
        return self.program if thread in self.threads else None

    def close(self) -> None:
        self.file.close()


class Layout:
    """Where the allocator's structures and their fields are, from its own table."""

    def __init__(self, memory, address: int):
        self.address = address
        structs, count, self.subproc, self.thp_armed, options, values, option_count, self.diagnostics, names = struct.unpack(
            "<9Q", memory.read(address + len(MAGIC), 72))
        if max(count, option_count) > 1000:
            raise ValueError("not the table")
        self.offsets: dict[str, dict[str, int]] = {}
        self.sizes: dict[str, int] = {}
        for record in [structs + 32 * index for index in range(count)] + [names] * bool(names):
            names, length, offsets, size = struct.unpack("<4Q", memory.read(record, 32))
            name, *fields = memory.read(names, length).decode("ascii").split()
            self.offsets[name] = dict(zip(fields, struct.unpack(f"<{len(fields)}Q", memory.read(offsets, 8 * len(fields)))))
            self.sizes[name] = size
        self.constants = self.offsets["constants"]
        # Where each option's value is, and its default.
        self.options: dict[str, tuple[int, int]] = {}
        for index in range(option_count):
            name, length, default = struct.unpack("<QQq", memory.read(options + 24 * index, 24))
            self.options[memory.read(name, length).decode("ascii")] = (values + 8 * index, default)

    @classmethod
    def find(cls, memory) -> Layout | None:
        """The layout of the rimalloc in `memory`, or None if there is none (yet)."""
        files: dict[str, list[tuple[int, int]]] = defaultdict(list)
        missing = None
        for path, start, end in memory.regions():
            files[path].append((end - start, start))
        for path in sorted(files, key=lambda path: "rimalloc" not in path):
            found = False
            for size, start in sorted(files[path]):  # the table is in a small part of a large program
                try:
                    data = memory.read(start, size)
                except OSError:
                    continue
                except ViewError as error:
                    missing = missing or error
                    continue
                position = data.find(MAGIC)
                while position >= 0:
                    found = True
                    try:
                        return cls(memory, start + position)
                    except (OSError, OverflowError, ValueError, KeyError, struct.error):
                        # Another copy of the text, or a library that is still being loaded.
                        position = data.find(MAGIC, position + 1)
            if found:
                return None  # searching the other files would only take the time to look here again
        if missing:
            raise ViewError(f"no rimalloc was found, but {missing}")
        return None


class Reader:
    """Reads the allocator's structures. The program may change them at the same time, so
    records that make no sense are counted in `skipped` rather than trusted."""

    def __init__(self, memory, layout: Layout, recorder: callers.Recorder | None = None):
        self.memory, self.layout, self.recorder = memory, layout, recorder
        self.encoded = bool(layout.constants["encoded_free_lists"])
        fields = {name: at for name, at in layout.offsets["Page"].items() if name != "keys" or self.encoded}
        order = sorted(fields, key=fields.get)
        # The page fields in one unpacking: pointers and sizes are 8 bytes, block counts 2.
        widths = {"used": ("H", 2), "capacity": ("H", 2), "reserved": ("H", 2), "retire_expire": ("B", 1), "keys": ("16s", 16)}
        parts, position = ["<"], 0
        for name in order:
            code, width = widths.get(name, ("Q", 8))
            parts.append(f"{fields[name] - position}x{code}")
            position = fields[name] + width
        self.page_struct = struct.Struct("".join(parts) + f"{layout.sizes['Page'] - position}x")
        self.page_fields = order
        self.skipped = 0

    @functools.cached_property
    def thread_number(self) -> int:
        """Where a thread's number is, counted from its thread pointer."""
        libraries = {path for *_, path in self.memory.mappings() if re.match(r"lib(c|pthread)[-.]", Path(path).name)}
        # Without a glibc that can be read, for example in a statically linked program: where it has been on x86-64 for many years.
        return next((at for at in map(thread_number_at, sorted(libraries)) if at is not None), 720)

    def word(self, address: int) -> int:
        return struct.unpack("<Q", self.memory.read(address, 8))[0]

    def record(self, name: str, address: int):
        """The bytes of the structure `name` at `address`, and a function from field to value."""
        data, offsets = self.memory.read(address, self.layout.sizes[name]), self.layout.offsets[name]
        return data, lambda field, index=0: struct.unpack_from("<Q", data, offsets[field] + 8 * index)[0]

    def bits(self, address: int, kind: str = "Bitmap") -> int:
        """All bits of a bitmap as one integer."""
        if not address:
            return 0
        constants = self.layout.constants
        chunks = self.word(address + self.layout.offsets[kind]["chunk_count"])
        if chunks > constants["bitmap_max_chunks"]:
            raise OSError("not a bitmap")
        return int.from_bytes(self.memory.read(address + self.layout.sizes[kind],
                                               constants["bitmap_chunk_size"] * chunks), "little")

    def page(self, address: int, data: bytes, offset: int = 0) -> dict | None:
        """The page record at `address`, read into `data`, with the thread heap that owns it, or 0 if it is abandoned."""
        page = dict(zip(self.page_fields, self.page_struct.unpack_from(data, offset)), address=address)
        page["owner"] = page["theap"] if page["xthread_id"] > self.layout.constants["abandoned_max"] else 0
        valid = page["block_size"] and page["used"] <= page["capacity"] <= page["reserved"] and page["start"]
        if not valid:
            self.skipped += 1
        return page if valid else None

    def next_free(self, page: dict, word: int) -> int:
        """The block that a free block's first word points to, or 0 after the last one."""
        if not self.encoded:
            return word
        add, flip = struct.unpack("<2Q", page["keys"])
        word, turn = word - add & WORD, add % 64
        block = (word >> turn | word << 64 - turn) & WORD ^ flip
        return 0 if block == page["address"] else block

    def free_blocks(self, page: dict) -> tuple[dict[int, str], list[tuple[int, str]]]:
        """The page's free blocks and what is known of each, and the damage to its free lists:
        blocks, or 0 for the page as a whole, with what is wrong."""
        start, size, area = page["start"], page["block_size"], page["capacity"] * page["block_size"]
        found: dict[int, str] = {}
        damage, lengths = [], []
        heads = [page[name] & ~self.layout.constants["xthread_free_flags"] for name in FREE_LISTS]
        try:
            # Read small blocks together: one read for each would be slow.
            data = self.memory.read(start, area) if any(heads) and size <= 1024 else None
            for block, status in zip(heads, FREE_LISTS.values()):
                before, previous = len(found), 0
                while block:
                    if not start <= block < start + area or (block - start) % size:
                        damage.append((previous, "this block is free, but its first 8 bytes no longer lead to the next free "
                                       "block: something wrote to it after it was freed, or past the end of the block before it")
                                      if previous else (0, f"a free list starts at {block:#x}, which is not one of the page's blocks"))
                        return found, damage
                    if block in found:
                        damage.append((block, "this block is on the free lists twice: it was freed twice, or written to "
                                              "after it was freed"))
                        return found, damage
                    found[block] = status
                    word = struct.unpack_from("<Q", data, block - start)[0] if data else self.word(block)
                    previous, block = block, self.next_free(page, word)
                lengths.append(len(found) - before)
        except OSError as error:
            return found, [(0, f"its blocks cannot be read: {error}")]
        # Blocks that other threads freed count as used until the owner takes them back.
        free, remote = lengths[0] + lengths[1], lengths[2]
        if page["used"] + free != page["capacity"] or remote > page["used"]:
            damage.append((0, f"its counts disagree: {page['capacity']} blocks, {page['used']} in use, {free} free, {remote} "
                              "freed by other threads; one thread stopped inside malloc or free can cause this"))
        return found, damage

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

    def add_counters(self, totals: dict, holder: str, data: bytes) -> None:
        """Add the statistics in a `holder` (a subprocess, heap or thread heap) to `totals`."""
        layout = self.layout.offsets
        start, stat = layout[holder]["stats"], layout["StatCount"]
        offsets = layout["ThreadStats" if holder == "ThreadHeap" else "AtomicStats"]
        for field, has_current in layout["StatKinds"].items():
            at = start + offsets[field]
            totals[field] += struct.unpack_from("<q", data, at + (stat["total"] if has_current else 0))[0]
            if has_current:
                totals[field + ".current"] += struct.unpack_from("<q", data, at + stat["current"])[0]

    def snapshot(self) -> dict:
        """The allocator's state now: arenas, heaps' pages, thread heaps and counters."""
        layout, self.skipped = self.layout, 0
        slice_size, page_size = layout.constants["slice_size"], layout.sizes["Page"]
        counters: dict[str, int] = defaultdict(int)
        data, subproc = self.record("Subproc", layout.subproc)
        self.add_counters(counters, "Subproc", data)
        arenas = []
        for index in range(subproc("arena_count")):
            address = subproc("arenas", index)
            if address:
                arenas.append((index, address, self.record("Arena", address)[1]))
        pages: dict[int, dict] = {}
        threads: dict[int, dict] = {}
        abandoned, thread_heaps = [], []
        for _, data, heap in self.list(subproc("heaps"), "HeapMeta", "next"):
            self.add_counters(counters, "HeapMeta", data)
            abandoned.append(heap("os_abandoned_pages"))
            for index, address, arena in arenas:
                table = heap("arena_pages", index)
                bits = self.bits(self.word(table + layout.offsets["ArenaPages"]["pages"])) if table else 0
                if not bits:
                    continue
                low = (bits & -bits).bit_length() - 1
                first = arena("pages_meta") + low * page_size
                raw = self.memory.read(first, (bits.bit_length() - low) * page_size)
                for number, bit in enumerate(bin(bits >> low)[:1:-1]):
                    if bit == "1" and (page := self.page(
                            first + number * page_size, raw, number * page_size)):
                        pages[first + number * page_size] = page
            for theap, data, field in self.list(heap("theaps"), "ThreadHeap", "hnext"):
                self.add_counters(counters, "ThreadHeap", data)
                _, tld = self.record("Tld", field("tld"))
                threads[theap] = {"id": tld("thread_id"), "sequence": tld("thread_seq"), "heap": heap("heap_seq")}
                thread_heaps.append(data)
        # Pages outside the arenas, such as very large blocks, are only on these lists. Skip
        # the walk when the arenas already account for every page.
        if len(pages) < counters["pages.current"]:
            queues = layout.offsets["ThreadHeap"]["pages"] + layout.offsets["PageQueue"]["first"]
            heads = [struct.unpack_from("<Q", data, queues + index * layout.sizes["PageQueue"])[0]
                     for data in thread_heaps for index in range(layout.constants["bin_count"])]
            # A page is on one list only, so meeting it again means the lists changed meanwhile.
            seen = set()
            for head in heads + abandoned:
                while head and head not in seen:
                    seen.add(head)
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
                "idle_committed": (free & self.bits(arena("slices_committed"))).bit_count() * slice_size,
                "idle_used_before": (free & dirty).bit_count() * slice_size,
                "never_used": (free & ~dirty).bit_count() * slice_size,
                "waiting_for_purge": (free & self.bits(arena("slices_purge"))).bit_count() * slice_size,
                "purge": self.purge_time(arena("purge_expire")), "numa_node": self.numa_node(arena("numa_node"))})
        return {"pages": pages, "threads": threads, "arenas": described, "counters": dict(counters),
                "huge_pages_on": self.memory.read(layout.thp_armed, 1) != b"\0", "skipped": self.skipped,
                "options": self.changed_options(), "decisions": self.decisions()}

    def purge_time(self, deadline: int) -> str:
        """When an arena's freed memory goes back to the system: a time in ms, 0 if there is nothing to do."""
        if deadline == 0:
            return "-"
        now = self.memory.clock()
        if deadline == (1 << 63) - 1 or now is None and deadline < 1 << 63:
            return "later"
        # A negative time means at once.
        return "due" if deadline >= 1 << 63 or deadline <= now * 1e3 else f"in {deadline - now * 1e3:.0f} ms"

    @staticmethod
    def numa_node(word: int) -> int | None:
        """The node of a `NumaNode`: a tag and the node, a byte each."""
        return word >> 8 & 0xff if word & 0xff else None

    def decisions(self) -> dict[str, int] | None:
        """The counters of a `bench-diagnostics` build, or None in others."""
        if not self.layout.diagnostics:
            return None
        data = self.memory.read(self.layout.diagnostics, self.layout.sizes["Diagnostics"])
        return {name: struct.unpack_from("<Q", data, at)[0] for name, at in self.layout.offsets["Diagnostics"].items()}

    def changed_options(self) -> dict[str, dict[str, int]]:
        """The options that are not at their defaults."""
        values = {name: (struct.unpack("<q", self.memory.read(address, 8))[0], default)
                  for name, (address, default) in self.layout.options.items()}
        return {name: {"value": value, "default": default} for name, (value, default) in values.items() if value != default}


def summarize(state: dict, layout: Layout) -> dict:
    """Total a snapshot's pages by kind, block size, owning thread and how full they are."""
    limits = [(layout.constants[f"{kind}_max"], kind) for kind in ("small", "medium", "large")]
    names = ("pages", *AMOUNTS)
    kinds, sizes, owners, fill = (defaultdict(lambda: dict.fromkeys(names, 0)) for _ in range(4))
    # There can be thousands of pages, but most are like many others.
    alike = Counter(map(itemgetter("block_size", "used", "capacity", "reserved", "owner"), state["pages"].values()))
    for (size, used, capacity, reserved, owner), pages in alike.items():
        full = ("empty" if not used else "full" if used == reserved
                else "half full or more" if 2 * used >= reserved else "less than half full")
        for row in (sizes[size], owners[owner if owner in state["threads"] else 0], fill[full]):
            row["pages"] += pages
            row["handed_out"] += pages * reserved * size
            row["touched"] += pages * capacity * size
            row["in_use"] += pages * used * size
    for size, row in sizes.items():
        kind = kinds[next((kind for limit, kind in limits if size <= limit), "one block")]
        for name in names:
            kind[name] += row[name]
    total = {name: sum(row[name] for row in kinds.values()) for name in names}
    return {"total": total, "kinds": dict(kinds), "sizes": dict(sizes), "owners": dict(owners), "fill": dict(fill),
            "retired": sum(page["retire_expire"] > 0 for page in state["pages"].values())}


@functools.lru_cache
def thread_number_at(path: str) -> int | None:
    """Where a thread's number is, counted from its thread pointer, if this file is a glibc: that has constants for debuggers
    which say where the number is in a thread's descriptor, and how long that is."""
    names = "_thread_db_pthread_tid", "_thread_db_sizeof_pthread"
    try:
        machine, found = callers.read_constants(path, names)
        (_, _, number), (size,) = struct.unpack("<3I", found[names[0]]), struct.unpack("<I", found[names[1]])
    except (OSError, KeyError, struct.error):
        return None
    return number if machine == 62 else number - size  # the descriptor starts at the thread pointer on x86-64, and ends there on others


def thread_names(reader: Reader, state: dict) -> dict[int, str]:
    """A label for every thread heap. rimalloc knows a thread by its thread pointer, and what is near that depends on the C
    library. What looks like the thread's number is only trusted if the process has a thread with that number."""
    names = {}
    for address, thread in state["threads"].items():
        try:
            tid, = struct.unpack("<i", reader.memory.read(thread["id"] + reader.thread_number, 4))
            name = reader.memory.thread_name(tid)
        except OSError:
            name = None
        names[address] = ((f"{name} ({tid})" if name else f"thread {thread['sequence']}")
                          + (f", heap {thread['heap']}" if thread["heap"] else ""))
    return names


def explain(reader: Reader, address: int, state: dict | None = None) -> list[str]:
    """What `address` is, now or in this snapshot: its block, whether that is free, its page and its owner."""
    state = state or reader.snapshot()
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
    free, damage = reader.free_blocks(page)
    if index >= page["capacity"]:
        status = "not handed out since its page was set up"
    elif page["used"] == 0:
        status = "free"
    elif block in free:
        status = free[block]
    elif any(where for where, _ in damage):
        status = "unknown, because the page's free lists are damaged"
    else:
        status = "in use"
    owner = thread_names(reader, state).get(page["owner"])
    lines = [f"{address:#x}: {status}",
             f"  block  {block:#x}, {size} bytes, number {index} in its page"
             + (f"; the address is {offset} bytes into it" if offset else ""),
             f"  page   {page['reserved']} blocks: {page['used']} in use, {page['capacity']} touched",
             f"  owner  {owner or 'none, the page is abandoned'}",
             *(f"  damage {f'{where:#x}: ' if where else ''}{what}" for where, what in damage)]
    if index < page["capacity"]:
        data = reader.memory.read(block, min(size, 64))
        lines += [f"  +{at:<4}  {data[at:at + 16].hex(' ', 8)}" for at in range(0, len(data), 16)]
    # The recorder forgets a block when it is freed.
    if reader.recorder and block not in free and (stack := reader.recorder.of_block(block, size)):
        names, = callers.name_addresses([(set(stack), reader.memory.mappings())])
        lines += ["  allocated by", *(f"    {name}" for name in callers.condense(callers.interesting([name for at in stack for name in names[at]])))]
    return lines


def check(reader: Reader, pause=None) -> tuple[int, dict[int, list[tuple[int, str]]]]:
    """Check the free lists of all pages; returns how many there are, and the damaged ones.

    A running program changes its lists while they are read, so what looks wrong is looked at again
    in a program stopped by `pause`. A thread that is stopped inside malloc or free leaves a page's
    counts wrong, and on a busy machine it can take a while until it runs again. So only what looks
    wrong every time, after longer and longer waits, is damaged."""
    def damaged(pages: dict, among) -> dict:
        found = {address: reader.free_blocks(pages[address])[1] for address in among if address in pages}
        return {address: damage for address, damage in found.items() if damage}

    for attempt in itertools.count(1):
        try:
            pages = reader.snapshot()["pages"]
            break
        except OSError:
            if pause is None or attempt == 20:
                raise
    count, suspects = len(pages), damaged(pages, pages)
    for wait in (.01, .02, .05, .1, .2, .5) if pause else ():
        if suspects:
            time.sleep(wait)
            with pause():
                suspects = damaged(reader.snapshot()["pages"], suspects)
    return count, suspects


def print_check(reader: Reader, pause=None) -> int:
    count, suspects = check(reader, pause)
    print(f"{count} pages checked, {len(suspects) or 'none'} with damaged free lists")
    if not suspects:
        return 0
    with pause() if pause else contextlib.nullcontext():
        state = reader.snapshot()
        for address, damage in list(suspects.items())[:MAX_ROWS]:
            if page := state["pages"].get(address):
                print("\n" + "\n".join(explain(reader, next((where for where, _ in damage if where), page["start"]), state)))
    if len(suspects) > MAX_ROWS:
        print(f"\nand {len(suspects) - MAX_ROWS} more")
    return 1


def observe(reader: Reader) -> dict:
    """All that a sample needs from the program's memory."""
    state = reader.snapshot()
    return {**state, "names": thread_names(reader, state), **(reader.recorder.read() if reader.recorder else {})}


def describe(state: dict, layout: Layout) -> dict:
    """What was observed, with totals in place of the lists of pages and threads."""
    return {**{key: value for key, value in state.items() if key not in ("pages", "threads")}, **summarize(state, layout)}


def open_reader(memory) -> Reader | None:
    layout = Layout.find(memory)
    return Reader(memory, layout, callers.Recorder.find(memory)) if layout else None


def thread_state(task: Path) -> str | None:
    """The state of the thread with this directory in /proc, as a letter, or None if it just exited."""
    try:
        return (task / "stat").read_text().rsplit(")", 1)[1].split()[0]
    except (FileNotFoundError, ProcessLookupError):
        return None


def thread_states(pid: int) -> set[str]:
    """The states of a process's threads, as letters."""
    return {state for task in Path(f"/proc/{pid}/task").iterdir() if (state := thread_state(task))}


def hold(pid: int, held: queue.SimpleQueue, go_on: queue.SimpleQueue) -> None:
    """Stop a process, put this thread's number and None or an error in `held`, and wait for `go_on`.

    This stops it as a debugger does. After a SIGSTOP, the shell that started the program would take
    the terminal away from it, as for Ctrl-Z. It runs in a thread of its own and has nothing to undo:
    when that thread ends, for whatever reason, the kernel lets the process go on, with the signals
    that it got meanwhile."""
    seized, problem, deadline = set(), None, time.monotonic() + 1
    try:
        ptrace = ctypes.CDLL(None, use_errno=True).ptrace
        while time.monotonic() < deadline:
            # A thread in an uninterruptible wait (D) will stop before it runs the program's code again.
            stopped = thread_states(pid) <= STOPPED | {"D"}
            # Look for new threads after that, because one that was still running can have started them.
            new = [task for task in Path(f"/proc/{pid}/task").iterdir() if task not in seized]
            if stopped and not new:
                break
            for task in new:
                if ptrace(SEIZE, int(task.name), None, None) and thread_state(task) not in (None, "Z", "X"):
                    raise ViewError(f"cannot stop process {pid}: {why_not_stopped(task, ctypes.get_errno())}")
                ptrace(INTERRUPT, int(task.name), None, None)
                seized.add(task)
            time.sleep(.0001)
    except Exception as error:
        problem = error
    held.put((_thread.get_native_id(), problem))
    go_on.get()


def why_not_stopped(task: Path, error: int) -> str:
    with contextlib.suppress(OSError):
        tracer = re.search(r"^TracerPid:\s*([1-9]\d*)", (task / "status").read_text(), re.MULTILINE)
        if tracer:
            return f"process {tracer[1]} is debugging it"
    return os.strerror(error)


@contextlib.contextmanager
def frozen(pid: int, wanted: bool = True):
    """Stop a process for as long as it is being read, unless it is stopped already. Ctrl-C waits until it goes on."""
    if not wanted or thread_states(pid) <= STOPPED:
        yield
        return
    held, go_on = queue.SimpleQueue(), queue.SimpleQueue()
    before = signal.pthread_sigmask(signal.SIG_BLOCK, ())
    try:
        signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGINT})
        _thread.start_new_thread(hold, (pid, held, go_on))
        holder, problem = held.get()
        try:
            if problem:
                raise problem
            yield
        finally:
            go_on.put(None)
            while os.path.exists(f"/proc/self/task/{holder}"):
                time.sleep(.0001)
    finally:
        signal.pthread_sigmask(signal.SIG_SETMASK, before)


class Viewer:
    """Samples one process."""

    def __init__(self, pid: int, freeze: bool, start: float | None = None):
        self.pid, self.freeze = pid, freeze
        self.memory = LiveMemory(pid)
        self.reader: Reader | None = None
        self.start = time.monotonic() if start is None else start

    def sample(self) -> dict | None:
        """The state now, or None while there is nothing (consistent) to read."""
        try:
            # Closed between samples: there can be more programs than files that a process may have open.
            with contextlib.closing(self.memory), frozen(self.pid, self.freeze):
                began = time.monotonic()
                self.reader = self.reader or open_reader(self.memory)
                if self.reader is None:
                    return None
                state = observe(self.reader)
                if not state["counters"]["heaps.current"]:
                    return None  # not initialized yet
                kernel = retention.sample(self.pid, "heapview")
                ended = time.monotonic()
            return {"pid": self.pid, "clock": began, "seconds": began - self.start, "read_seconds": ended - began,
                    "kernel": kernel, **describe(state, self.reader.layout)}
        except (OSError, struct.error, ValueError):
            # It changed underneath the reader, replaced its program, or exited.
            self.reader = None
            return None


def family(pid: int) -> list[int]:
    """A process and its descendants, parents first."""
    found = [pid]
    for parent in found:
        with contextlib.suppress(OSError):
            for task in Path(f"/proc/{parent}/task").iterdir():
                with contextlib.suppress(OSError):  # this thread just exited
                    found += map(int, (task / "children").read_text().split())
    return found


def command_line(pid: int) -> str:
    try:
        return Path(f"/proc/{pid}/cmdline").read_bytes().rstrip(b"\0").replace(b"\0", b" ").decode(errors="replace")
    except OSError:
        return ""


def in_use(sample: dict) -> int:
    return sample["total"]["in_use"]


def resident(sample: dict) -> int:
    return sample["kernel"]["rss_bytes"]


class Program:
    """One program run by one process: a process that starts another program (`exec`) becomes a new one."""

    def __init__(self, identity: tuple, freeze: bool, interval: float, start: float):
        self.pid, *_, self.copy = identity
        self.freeze, self.interval, self.start = freeze, interval, start
        self.command = command_line(self.pid)
        self.viewer: Viewer | None = None
        self.samples: list[dict] = []
        self.peak: dict = {}  # the samples with most memory in use, and with most resident
        self.largest: dict = {}
        self.due = self.misses = 0

    @staticmethod
    def identity(pid: int) -> tuple | None:
        """What stays the same for as long as the process runs this program; None if it has ended or is still being loaded."""
        try:
            fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
            # Where the arguments are tells apart two programs that run the same file. The environment
            # follows them, and until the kernel has put that there, the program has no command line.
            flags, started, arguments, environment_end = int(fields[6]), fields[19], fields[45], fields[48]
            # Until it starts its own program, a new process is a copy of its parent.
            copy = bool(flags & 0x40)  # PF_FORKNOEXEC
            return (pid, started, arguments, os.readlink(f"/proc/{pid}/exe"), copy) if environment_end != "0" else None
        except OSError:
            return None

    def look(self) -> None:
        """Take a sample if it is time, more slowly when that takes long or the run does."""
        began = time.monotonic()
        if began < self.due:
            return
        self.viewer = self.viewer or Viewer(self.pid, self.freeze, self.start)
        sample = self.viewer.sample()
        if sample:
            self.misses, pause = 0, self.interval
            self.add(sample)
        else:
            # Not started yet, or a program without rimalloc, which is not worth looking at often.
            self.misses, pause = self.misses + 1, min(self.interval / 4 * 1.5**self.misses, 1)
        self.due = time.monotonic() + max(pause, 9 * (time.monotonic() - began))

    def add(self, sample: dict) -> None:
        previous = [self.peak, *self.samples[-1:]]
        self.samples.append(sample)
        self.peak = max(self.peak or sample, sample, key=in_use)
        self.largest = max(self.largest or sample, sample, key=resident)
        # Call stacks and times take much space. The last times include all earlier ones.
        for old in previous:
            old.pop("slow", None)
            if old is not self.samples[0] and old is not self.peak:
                old.pop("callers", None)
        if len(self.samples) > MAX_SAMPLES:
            self.samples = [s for i, s in enumerate(self.samples) if i % 2 == 0 or any(s is kept for kept in (self.peak, self.largest, sample))]
            self.interval *= 2


def watch(root: int, alive, freeze: bool, interval: float, seconds: float | None, own_children: bool = False) -> list[Program]:
    """Sample a process and its descendants while `alive()`, or until interrupted. `own_children`:
    follow all descendants of this process, with those whose own parent has exited."""
    programs: dict[tuple, Program] = {}
    start = time.monotonic()
    try:
        while alive() and (seconds is None or time.monotonic() < start + seconds):
            began = time.monotonic()
            processes = family(os.getpid())[1:] if own_children else family(root)
            pause = max(interval / 4, 9 * (time.monotonic() - began))
            for pid in processes:
                identity = Program.identity(pid)
                if identity is None:
                    continue
                if identity not in programs:
                    program = Program(identity, freeze, interval, start)
                    if Program.identity(pid) != identity:
                        continue  # it was just starting another program, so the command can be that one's
                    programs[identity] = program
                try:
                    programs[identity].look()
                except (FileNotFoundError, ProcessLookupError):
                    pass  # it exited; what is left of it until its parent notices cannot be read
                except ViewError:
                    if pid == root and not programs[identity].samples and Program.identity(pid):
                        raise
            time.sleep(pause)
    except KeyboardInterrupt:
        print("interrupted: this is what was seen until now", file=sys.stderr)
        # Ctrl-C usually ends the program as well, and then its real peak is known.
        deadline = time.monotonic() + .5
        while own_children and alive() and time.monotonic() < deadline:
            time.sleep(.005)
    # Leave out copies of a parent that then started their own program.
    last = {identity[:2]: program for identity, program in programs.items()}
    return [program for identity, program in programs.items() if not program.copy or program is last[identity[:2]]]


def print_state(sample: dict) -> None:
    """The memory at one moment, in detail."""
    columns = ["pages", "handed out", "touched", "in use"]

    def rows(group: dict, label) -> tuple[list[list], str]:
        ordered = sorted(group.items(), key=lambda item: -item[1]["handed_out"])
        hidden = ordered[MAX_ROWS:]
        note = f"and {len(hidden)} more, {megabytes(sum(row['handed_out'] for _, row in hidden))} MB handed out" if hidden else ""
        return [[label(key), row["pages"], *(megabytes(row[a]) for a in AMOUNTS)] for key, row in ordered[:MAX_ROWS]], note

    kinds, _ = rows(sample["kinds"], str)
    total = sample["total"]
    table("By page kind (MB)", ["kind", *columns],
          [*kinds, ["total", total["pages"], *(megabytes(total[a]) for a in AMOUNTS)]])
    table("By block size (MB)", ["bytes", *columns], *rows(sample["sizes"], str))
    by_fill = [(name, sample["fill"][name]) for name in ("full", "half full or more", "less than half full", "empty") if name in sample["fill"]]
    table("By how full the pages are (MB)", ["pages that are", *columns],
          [[name, row["pages"], *(megabytes(row[a]) for a in AMOUNTS)] for name, row in by_fill],
          f"{sample['retired']} empty pages are kept for a while, in case their block size is needed again" if sample["retired"] else "")
    table("By owner (MB)", ["owner", *columns], *rows(sample["owners"], lambda key: sample["names"].get(key, "abandoned")))
    if 0 in sample["owners"]:
        print("  abandoned: pages of threads that exited, and full pages that running threads gave up")
    parts = ("size", "taken", "never_used", "idle_used_before", "idle_committed", "waiting_for_purge")
    table("Arenas (MB)", ["arena", *(part.replace("_", " ") for part in parts), "purge", "NUMA node"],
          [[arena["index"], *(megabytes(arena[part]) for part in parts), arena["purge"],
            "any" if arena["numa_node"] is None else arena["numa_node"]] for arena in sample["arenas"][:MAX_ROWS]])
    if sample.get("callers"):
        callers.print_callers("By caller, in use", sample)
    kernel = sample.get("kernel")
    if kernel:
        print(f"\nKernel: {megabytes(kernel['rss_bytes'])} MB resident, {megabytes(kernel['huge_bytes'])} MB of it in huge pages")
    print(f"\nHuge pages were {'on' if sample['huge_pages_on'] else 'not switched on'}.")
    if sample["options"]:
        print("Options changed: " + ", ".join(f"{name} {option['value']} (default {option['default']})"
                                              for name, option in sample["options"].items()))
    if sample["skipped"]:
        print(f"{sample['skipped']} page records changed while they were read and are left out; --freeze avoids that")


def print_programs(programs: list[Program], shown: Program) -> None:
    """All programs that were sampled, each at its own peak."""
    seen = sorted((program for program in programs if program.samples), key=lambda p: -in_use(p.peak))
    hidden = seen[MAX_PROGRAMS:]
    table("Programs, each when it had most memory in use (MB)",
          ["program", "process", "from", "to", *(a.replace("_", " ") for a in AMOUNTS), "most resident"],
          [[("> " if program is shown else "  ") + (program.command if len(program.command) <= 60 else program.command[:57] + "..."),
            program.pid, *(f"{program.samples[i]['seconds'] * 1e3:.0f} ms" for i in (0, -1)),
            *(megabytes(program.peak["total"][a]) for a in AMOUNTS), megabytes(resident(program.largest))]
           for program in seen[:MAX_PROGRAMS]],
          f"and {len(hidden)} smaller ones" if hidden else "")
    missed = Counter(Path(program.command.split(" ")[0]).name or "?" for program in programs if not program.samples)
    if missed:
        print("  not read, because they ended too soon or do not use rimalloc: "
              + ", ".join(name + (f" ({count} times)" if count > 1 else "") for name, count in missed.most_common(MAX_ROWS)))


def print_growth(first: dict, last: dict) -> None:
    """Which block sizes grew: where to look for a leak."""
    none = dict.fromkeys(("pages", *AMOUNTS), 0)
    rows = []
    for size, row in last["sizes"].items():
        before = first["sizes"].get(size, none)
        grown = row["in_use"] - before["in_use"]
        if grown >= MIB / 10:
            rows.append((grown, [size, megabytes(before["in_use"]), megabytes(row["in_use"]), f"+{megabytes(grown)}",
                                 f"+{grown // size}", f"{row['pages'] - before['pages']:+}"]))
    rows.sort(key=lambda row: -row[0])
    table("Growth from the first sample to the last, by block size (MB in use)",
          ["bytes", "first", "last", "growth", "blocks", "pages"], [row for _, row in rows[:MAX_ROWS]])
    if last.get("callers"):
        callers.print_callers("Growth from the first sample to the last, by caller", last, first)


def print_resident(sample: dict) -> None:
    """Where resident memory is that the program does not have in use."""
    total, idle = sample["total"], sum(arena["idle_used_before"] for arena in sample["arenas"])
    waiting = sum(arena["waiting_for_purge"] for arena in sample["arenas"])
    print(f"\nMost resident memory: {megabytes(resident(sample))} MB at {sample['seconds'] * 1e3:.0f} ms. The program had "
          f"{megabytes(total['in_use'])} MB in use then.\n  {megabytes(total['touched'] - total['in_use'])} MB more were free blocks "
          f"in pages, and up to {megabytes(idle)} MB free memory in the arenas, {megabytes(waiting)} MB of it waiting for a purge.")


def print_timeline(samples: list[dict], missed_peak: int = 0) -> None:
    peak, largest = max(samples, key=in_use), max(samples, key=resident)
    chosen = sorted({i * len(samples) // MAX_ROWS for i in range(MAX_ROWS)}
                    | {len(samples) - 1, samples.index(peak), samples.index(largest)})
    lines, before = [], None
    for index in chosen:
        sample = samples[index]
        now = {name: sample["counters"][field] for name, field in EVENTS.items()}
        now["faults"] = sample["kernel"]["minor_faults"] + sample["kernel"]["major_faults"]
        lines.append([f"{sample['seconds'] * 1e3:.0f} ms" + (" *" if sample is peak else "") + (" +" if sample is largest else ""),
                      *(megabytes(sample["total"][a]) for a in AMOUNTS), megabytes(sample["kernel"]["rss_bytes"]),
                      megabytes(sample["kernel"]["huge_bytes"]),
                      *(now[name] - (before[name] if before else 0) for name in ("faults", *EVENTS))])
        before = now
    read = sorted(sample["read_seconds"] for sample in samples)[len(samples) // 2]
    table(f"Timeline: {len(samples)} samples, {read * 1e3:.1f} ms to read each",
          ["time", "handed out", "touched", "in use", "resident", "huge", "faults", *EVENTS], lines,
          "* most memory in use, + most resident. Memory in MB; the counts on the right are since the row above.")
    switched = next((sample for sample in samples if sample["huge_pages_on"]), None)
    if switched is samples[0]:
        print("\nHuge pages were already on at the first sample.")
    elif switched:
        print(f"\nHuge pages switched on by {switched['seconds'] * 1e3:.0f} ms, with "
              f"{megabytes(switched['total']['touched'])} MB touched.")
    print_growth(samples[0], samples[-1])
    if largest is not peak:
        print_resident(largest)
    if missed_peak:
        print(f"\nThe real peak was missed: the kernel counted up to {megabytes(missed_peak)} MB resident in one process, between two "
              "samples or after the last. A shorter --interval-ms may catch it.")
    print(f"\n--- At the peak, with most memory in use, {peak['seconds'] * 1e3:.0f} ms ---")
    print_state(peak)


def print_behaviour(sample: dict, started_here: bool) -> None:
    """How long calls took and why the allocator did what it did, up to this sample."""
    if sample.get("slow"):
        callers.print_slow(sample, started_here)
    if sample["decisions"]:
        print("\n--- What the allocator decided, from the start to the last sample ---")
        print("\n".join(decisions.lines(sample["decisions"])))


def parse_args(argv: list[str] | None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--pid", type=int, help="a running process")
    parser.add_argument("--core", type=Path, metavar="FILE", help="a core dump")
    parser.add_argument("--explain", type=lambda text: int(text, 0), metavar="ADDRESS",
                        help="say what this address is; stops a running program for a moment")
    parser.add_argument("--check", action="store_true",
                        help="look for damaged free lists, from writes to freed blocks and double frees; exits with 1 if there are "
                             "any, and with 2 if it cannot look. Takes about a second for every million free blocks")
    parser.add_argument("--seconds", type=float,
                        help="how long to sample (default: until exit; with --pid, once). A program that this started then runs on "
                             "until it ends or Ctrl-C")
    parser.add_argument("--interval-ms", type=float, default=20, help="time between samples; longer if reading is slow")
    parser.add_argument("--freeze", action="store_true", help="stop the program during each sample, for exact numbers")
    parser.add_argument("--callers", type=int, nargs="?", const=callers.INTERVAL, metavar="BYTES",
                        help="record the call stack of one allocation for every so many bytes (default %(const)s; 1 records "
                             "every block). Needs a program that calls malloc or C++ new: in a Rust program that links rimalloc "
                             "in, leave out #[global_allocator] for this. Makes the program slower, most of all one whose threads "
                             "do little but allocate blocks larger than this")
    parser.add_argument("--slow", action="store_true",
                        help="time every call, show how long they take, and what the slowest ones waited for and who made them. "
                             "Needs what --callers needs; most programs take 1.1 to 3 times the CPU time. Page faults and waits up to "
                             "10 µs before a call can be counted with it")
    parser.add_argument("--decisions", action="store_true",
                        help="run the program with a build that counts what the allocator decides: how long it looks for pages, "
                             "why it does not reuse abandoned ones, how often threads get in each other's way")
    parser.add_argument("--program", metavar="TEXT", help="show the details of the largest program with this in its command")
    parser.add_argument("--library", help="rimalloc .so to preload (default: build the working tree); "
                                          "'none' if the program has rimalloc linked in")
    parser.add_argument("--json", type=Path, help="write every sample to this file; counters that this build does not collect are 0")
    parser.add_argument("command", nargs="*", help="program to run, after --")
    args = parser.parse_args(argv)
    if sum(map(bool, (args.command, args.pid, args.core))) != 1:
        parser.error("give a program to run, after --, or --pid, or --core")
    if (args.explain is not None or args.check) and args.command:
        parser.error("--explain and --check need --pid or --core")
    if args.callers is not None and not (args.command and args.callers > 0):
        parser.error("--callers needs a positive number, and a program to run, after --")
    if (args.slow or args.decisions) and not args.command:
        parser.error("--slow and --decisions need a program to run, after --")
    if args.decisions and args.library:
        parser.error("--decisions uses its own build of the working tree instead of --library. For a program that has rimalloc "
                     "linked in, build that with the feature bench-diagnostics, and leave out --decisions")
    return args


def build_library(feature: str = "") -> Path:
    """Build the working tree's library, with one more feature if wanted."""
    import bench
    target = ROOT / f"target/heapview-{feature or 'library'}"
    target.mkdir(parents=True, exist_ok=True)
    features = ",".join(filter(None, ("interpose", feature)))
    try:
        output = bench.execute(["cargo", "rustc", "-p", "rimalloc-capi", "--locked", "--release", "--features", features,
                                "--target-dir", str(target), "--message-format=json-render-diagnostics", "--crate-type", "cdylib"],
                               target / "build.log")
        return bench.cargo_artifact(output, "rimalloc", shared=True)
    except bench.BenchError as error:
        raise ViewError(str(error)) from None


def preload(args: argparse.Namespace) -> dict[str, str]:
    """The environment for the program to run."""
    libraries, environment = [], dict(os.environ)
    if args.callers or args.slow:
        libraries.append(str(callers.build()))
        environment["HEAPVIEW_INTERVAL"] = str(args.callers or 0)
        if args.slow:
            environment["HEAPVIEW_SLOW"] = "1"
    if args.library != "none":
        library = args.library or build_library("bench-diagnostics" if args.decisions else "")
        libraries.append(str(Path(library).resolve(strict=True)))
    if libraries:
        # Before those that the user preloads: another allocator among them must not take the place of this one.
        environment["LD_PRELOAD"] = ":".join(filter(None, (*libraries, os.environ.get("LD_PRELOAD"))))
    return environment


def run_command(args: argparse.Namespace) -> int:
    """Run a program and show what was seen of it and its children; returns its exit status."""
    # A child whose own parent exits becomes a child of this process, and can still be read.
    ctypes.CDLL(None).prctl(36, 1, 0, 0, 0)  # PR_SET_CHILD_SUBREAPER
    process, peak = subprocess.Popen(args.command, env=preload(args)), 0
    # A process starts with the peak of the one that started it, so a peak up to this one's says nothing. In KB, as `ru_maxrss`.
    inherited = int(re.search(r"^VmHWM:\s*(\d+)", Path("/proc/self/status").read_text(), re.MULTILINE)[1])

    def runs(options: int = os.WNOHANG) -> bool:
        nonlocal peak
        if process.returncode is None:
            try:
                ended, status, used = os.wait4(process.pid, options)
            except ChildProcessError:  # its status is lost if whoever started this ignores SIGCHLD
                process.returncode = 0
                return False
            if ended:
                process.returncode = os.waitstatus_to_exitcode(status)
                peak = used.ru_maxrss * 1024 if used.ru_maxrss > inherited else 0
        return process.returncode is None

    def end(number: int, _) -> None:
        """End at once, with the program. An exception could get lost, and there is nothing else to do."""
        process.kill()
        os._exit(128 + number)
    for ending in (signal.SIGTERM, signal.SIGHUP):
        if signal.getsignal(ending) == signal.SIG_DFL:
            signal.signal(ending, end)
    shown, began = None, time.monotonic()
    try:
        programs = watch(process.pid, runs, args.freeze, args.interval_ms / 1e3, args.seconds, True)
        if runs():
            # It goes on after --seconds or Ctrl-C, maybe for long. What was seen must not wait for that, or get lost.
            interrupted = args.seconds is None or time.monotonic() < began + args.seconds
            shown = attempt(report, args, programs)
            sys.stdout.flush()
            if runs():
                print("note: the program still runs; this waits until it ends, or for Ctrl-C", file=sys.stderr)
                try:
                    runs(0)
                except KeyboardInterrupt:
                    if interrupted:
                        raise
                    runs(0)  # the first Ctrl-C reaches the program as well, which can need a while to end properly
    except BaseException:
        process.kill()
        process.wait()
        raise
    code = process.returncode
    code = 128 - code if code < 0 else code  # ended by a signal: as shells report it
    if code:
        print(f"note: the program exited with status {code}", file=sys.stderr)
    return (report(args, programs, peak) if shown is None else shown) or code


def run(args: argparse.Namespace) -> int:
    if args.core or args.check or args.explain is not None:
        memory = CoreMemory(args.core) if args.core else LiveMemory(args.pid)
        with contextlib.closing(memory), frozen(args.pid, args.explain is not None and not args.core):
            reader = open_reader(memory)
            if reader is None:
                raise ViewError(NOT_FOUND)
            if args.core and (path := memory.unverifiable(reader.layout.address)):
                print(f"note: this core dump cannot show whether {path} has changed since. If it has, do not trust what follows", file=sys.stderr)
            if args.explain is not None:
                print("\n".join(explain(reader, args.explain)))
                return 0
            if args.check:
                return print_check(reader, None if args.core else lambda: frozen(args.pid))
            samples = [describe(observe(reader), reader.layout)]
        return show(args, samples)
    if args.pid and args.seconds is None:
        viewer = Viewer(args.pid, args.freeze)
        return show(args, list(itertools.islice(filter(None, (viewer.sample() for _ in range(20))), 1)))
    if args.pid:
        LiveMemory(args.pid).close()  # says so if it is not there or not allowed
        return report(args, watch(args.pid, lambda: os.path.exists(f"/proc/{args.pid}/exe"), args.freeze, args.interval_ms / 1e3, args.seconds))
    return run_command(args)


def report(args: argparse.Namespace, programs: list[Program], peak: int = 0) -> int:
    """Show one program in detail and list the others. `peak`: the most memory that the kernel counted in one of them."""
    seen = [program for program in programs if program.samples and (args.program or "") in program.command]
    if not seen:
        raise ViewError(f"no program with {args.program!r} in its command was read" if args.program else NOT_FOUND)
    shown = max(seen, key=lambda program: (bool(args.pid) and not args.program and program.pid == args.pid,
                                           in_use(program.peak)))
    callers.resolve([sample for program in (programs if args.json else [shown]) for sample in program.samples])
    everything = [{"program": program.command, **sample} for program in programs for sample in program.samples] if args.json else None
    if len(programs) > 1:
        print_programs(programs, shown)
        print(f"\n=== {shown.command} ===")
    most = max(resident(program.largest) for program in programs if program.samples)
    return show(args, shown.samples, everything, peak if peak > 1.05 * most else 0)


def show(args: argparse.Namespace, samples: list[dict], everything: list[dict] | None = None, missed_peak: int = 0) -> int:
    if not samples:
        raise ViewError(NOT_FOUND)
    callers.resolve(samples)
    if args.json:
        args.json.write_text(json.dumps(everything or samples) + "\n")
    if args.callers and not any(sample["callers"]["callers"] for sample in samples if sample.get("callers")):
        print("\nNo allocation of this program was recorded: it is too small for this --callers interval, or it does not "
              "call malloc or C++ new")
    if args.slow and not (samples[-1].get("slow") or {}).get("calls"):
        print("\nNo call was timed: this program does not call malloc or C++ new")
    print_state(samples[0]) if args.core or args.pid and args.seconds is None else print_timeline(samples, missed_peak)
    print_behaviour(samples[-1], bool(args.command))
    return 0


def attempt(action, *arguments) -> int:
    """Do this, or say why it is impossible. The exit status for that is not the one for damaged free lists."""
    try:
        return action(*arguments)
    except (ViewError, OSError, subprocess.SubprocessError) as error:
        print(f"error: {error}", file=sys.stderr)
    except Exception:
        traceback.print_exc()
    return 2


def main(argv: list[str] | None = None) -> int:
    try:
        return attempt(run, parse_args(argv))
    except KeyboardInterrupt:
        return 130


if __name__ == "__main__":
    raise SystemExit(main())
