# rimalloc

`#![no_std]` Rust allocator with a zero-dependency core for kernels and other
embedders (`rimalloc-core`) and an optional sealed C / libc-interposition library
(`rimalloc-capi`).

## Usage

```rust
use rimalloc::Rimalloc;

#[global_allocator]
static GLOBAL: Rimalloc = Rimalloc;
```

See rustdoc (`cargo doc --open --features std`) and `examples/` for `Heap`,
`Stats` and `Config`. On a freestanding target, depend on `rimalloc-core` and
compose a `Pal` from its `parts`, as `tests/bare_metal_kernel` does.

## C API & Interposition (`rimalloc-capi`)

```sh
# Sealed 14-symbol C API (include/rimalloc.h)
cargo build -p rimalloc-capi --release --features c-abi

# Drop-in libc + C++ interposition (LD_PRELOAD / DYLD_INSERT_LIBRARIES)
cargo build -p rimalloc-capi --release --features interpose
```

## NUMA

On a machine with more than one memory node, each node gets its own arenas and a
thread allocates from those of the node it runs on, so the kernel's first-touch
placement keeps its memory local. Nothing needs configuring: `numactl` and
`cpuset` limits are honored, and on a single node this is off.
These environment variables (0 or 1 unless noted) change it:

| Variable | Default | Effect |
| --- | --- | --- |
| `RIMALLOC_ARENA_IS_NUMA_LOCAL` | 1 | 0 shares all arenas between the nodes: less memory held per node, more remote accesses. |
| `RIMALLOC_USE_NUMA_NODES` | all | Use at most this many nodes (a count); 1 turns NUMA support off. |
| `RIMALLOC_ARENA_NUMA_BIND` | 0 | 1 also sets a preferred-node policy on each arena (Linux). Pages then land on the arena's node even if another node touches them first, and automatic NUMA balancing no longer moves them. |

Memory freed on one node is not reused by another node's threads right away. When
one node grows, idle memory beyond 128 MiB on the others is returned to the OS;
the rest follows `RIMALLOC_PURGE_DELAY` (milliseconds, default 1000).

## Looking inside a program (Linux)

`benchmarks/heapview.py` shows how much memory a running program was handed, has touched
and has in use, by page kind, block size, thread and arena, over time and at its peak,
which block sizes grew, and which options are not at their defaults. It reads ordinary
release builds from outside, so the program runs at full speed. Only its `mmap` calls may have to
wait for a look, about 10 ms for every GB that is not in huge pages. Child processes are included.

```sh
benchmarks/heapview.py -- git log --stat                 # preloads a build of this tree
benchmarks/heapview.py --library none -- ./my-program    # rimalloc is linked in
benchmarks/heapview.py --callers -- ./my-program         # which functions allocated the memory?
benchmarks/heapview.py --slow -- ./my-program            # how long do calls take, and why are some slow?
benchmarks/heapview.py --decisions -- ./my-program       # why does the allocator do what it does?
sudo benchmarks/heapview.py --pid 1234 --seconds 10
benchmarks/heapview.py --core FILE --explain 0x7f5e10a4c040   # which block is this, is it free?
benchmarks/heapview.py --core FILE --check               # writes to freed blocks, double frees
```

The exit status of `--check` is 1 if it finds damage, and 2 if it cannot look.

`--callers` preloads a small library that records the call stacks of a sample of the
allocations, one for every 64 KiB; most programs then take 5 to 25% more CPU time. If many
threads do little but allocate, it can be six times as much, and 50 times with blocks over 64 KiB,
because most of those are recorded: `--callers 1000000` records less. `--callers 1` records every
block, which can take 30 times as long, and `--explain` then names the caller of any block. The
library sees calls of `malloc` and C++ `new`, so leave out `#[global_allocator]` in a Rust program
for this. To look at a service while it runs, or at its core dump, start it with
`LD_PRELOAD=target/heapview/librimalloc-callers.so:librimalloc.so` (built by the first `--callers`)
and use `--pid` or `--core`.

`--slow` uses the same library to time every call: the median and the slowest 1%, 0.1% and
0.01%, and for the slowest calls who made them and whether the time went into system calls, page
faults or waiting. Calls that the scheduler interrupted are listed apart. Most programs take 1.1
to 3 times the CPU time. For a service, set `HEAPVIEW_SLOW=1` as well.

`--decisions` runs a build with the feature `bench-diagnostics`, which counts how long the
allocator looks for pages, why it does not reuse abandoned ones and how often threads get in each
other's way, with the options that change it. Compare speed with ordinary builds only.

### Tracing events

To see what happens and when, also in a service that is running already or has rimalloc linked in:

```sh
sudo bpftrace benchmarks/trace.bt /path/to/librimalloc.so            # or to the program
sudo bpftrace -p 1234 benchmarks/trace.bt /path/to/librimalloc.so    # only this process
```

This prints new arenas, errors and the switch to huge pages as they happen, and at the end how
many pages were created, abandoned and taken over, and how long returning memory took. Ordinary
builds for x86-64 and 64-bit ARM have the probes it uses (`core/src/pal/probe.rs`): a `nop` each, on
rare events only. `perf`, SystemTap and gdb (`break -probe-stap rimalloc:error`, no root needed)
can use them as well.

## Comparing two builds (Linux)

```sh
benchmarks/bench.py programs --baseline HEAD~1                       # against an older commit
benchmarks/bench.py programs --env RIMALLOC_ALLOW_THP=0 --only jq    # try a setting
```

This runs real programs (Python, jq, git, Perl, Ruby, SQLite, clang) and a web server at 1, 8
and 16 threads, and reports cycles, cache and TLB misses, peak memory and page faults. The
baseline runs twice, and a difference is marked only if chance would show one as clear less than
once in 1000 numbers; more `--rounds` find smaller ones. An option that the library does not know
is an error. `bench.py screen` compares the synthetic workloads instead.

Cycles say whether a build is faster, and the misses help to say why: whether it places blocks
better or worse for the processor's caches. They are the program's own, without the kernel's, and
what exactly counts as one depends on the processor (see `benchmarks/measure.c`), so compare them
on the same machine only. Other programs running at the same time add many misses. `-` means that
the processor's counters were not available, as in most virtual machines.

## Verification

```sh
scripts/check-local.sh
```
