# rimalloc-core

Zero-dependency `#![no_std]` allocator core of
[`rimalloc`](https://github.com/whb07/rimalloc). It contains the whole
allocator and no platform code: every platform interaction is statically
dispatched through a `Pal` type that the embedder supplies.

It is for embedders that bring their own platform: C libraries, kernels,
firmware and other freestanding images. A hosted Rust program should depend on
the `rimalloc` crate instead, which binds this core to the host platform.

## Composing a platform

A `Pal` names five providers: `Tls`, `Memory`, `Lock` (a `RawLock`), `Threads`
and `Services`. Implement the traits yourself, or use the ready-made pieces in
`rimalloc_core::parts` (`ContextTls`, `SingleThreaded`, `ManualExit`,
`SpinLock`, `WaitLock`, `FixedRegion`). `rimalloc_core::conformance`
(`check_tls`, `check_lock`, `check_memory`, `check_services`, `check_pal`,
`check_error_preserved`, `check_getenv_case_insensitive`) checks an
implementation against the single-threaded parts of the contract. `Pal` and its
part traits are `unsafe` to implement; their documentation states the contract.

## Usage

Abridged from `tests/pal_fixed_region.rs`, where memory is donated up front and
there is no OS page allocator. `PosixPal` is that test's `Pal`
(`tests/support/pal_embedder.rs`), `region` a mapping of `REGION` bytes:

```rust,ignore
use core::alloc::Layout;
use rimalloc_core::Allocator;
use rimalloc_core::parts::FixedRegion;

const ADDRESS_BASE: usize = 0x1000_0000_0000;
const REGION: usize = 64 << 20;

type BoardPal = embedder::PosixPal<FixedRegion<ADDRESS_BASE, 30, { 2 << 20 }>>;

static ALLOC: Allocator<BoardPal> = Allocator::new();

// SAFETY: the region is fresh, zeroed, inside the span, and exclusively owned.
assert!(unsafe { ALLOC.add_region(region, REGION, true) });
ALLOC.init();

let layout = Layout::from_size_align(4096, 8).unwrap();
let slice = ALLOC.allocate(layout).expect("allocate");
// SAFETY: the block is freed once, with the layout it was allocated with.
unsafe { ALLOC.deallocate(slice.cast(), layout) };
```

`tests/pal_libc_embedder.rs` shows the C-library shape (`alloc_raw`,
`free_raw`, fork hooks).

## Requirements

A 64-bit little-endian target with 64-bit atomics, and Rust 1.92 or later.
The `__raw` module is an unstable bridge for the `rimalloc` crate, not public
API. License: MIT (see `LICENSE`).
