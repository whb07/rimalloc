//! Verifies `Platform::CAN_DECOMMIT = true` with `os_decommit` and `os_commit`
//! reclaim hooks on the `hooks` backend. Build with `--cfg rimalloc_pal="hooks"`.

#![cfg(rimalloc_pal = "hooks")]

use core::alloc::Layout;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use rimalloc::hooks::{self, OsAllocation};
use rimalloc::{Config, Rimalloc};

#[path = "support/hooks_embedder.rs"]
mod embedder;

static DECOMMIT_CALLS: AtomicUsize = AtomicUsize::new(0);
static DECOMMIT_BYTES: AtomicUsize = AtomicUsize::new(0);
static COMMIT_CALLS: AtomicUsize = AtomicUsize::new(0);
static COMMIT_BYTES: AtomicUsize = AtomicUsize::new(0);
static MIN_ARENA_ALLOC_BYTES: AtomicUsize = AtomicUsize::new(usize::MAX);

const PAGE_SIZE: usize = 4096;

fn decommitted_pages() -> &'static Mutex<HashSet<usize>> {
    static SET: OnceLock<Mutex<HashSet<usize>>> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(HashSet::new()))
}

struct VmKernel;

// SAFETY: `embedder` gives each thread its own zeroed context and tears it down
// on exit; `os_alloc` / `os_free` / `os_decommit` / `os_commit` maintain valid
// page-aligned POSIX mappings.
unsafe impl hooks::Platform for VmKernel {
    fn thread_context() -> NonNull<hooks::ThreadContext> {
        embedder::thread_context()
    }

    const MIN_ARENA_SIZE: usize = 2 << 20;
    const CAN_DECOMMIT: bool = true;

    unsafe fn os_alloc(size: usize, align: usize) -> Option<OsAllocation> {
        if size >= Self::MIN_ARENA_SIZE {
            MIN_ARENA_ALLOC_BYTES.fetch_min(size, Ordering::Relaxed);
        }
        embedder::os_alloc(size, align)
    }

    unsafe fn os_free(ptr: NonNull<u8>, size: usize) {
        let base = ptr.as_ptr() as usize;
        let mut set = decommitted_pages().lock().unwrap();
        for addr in (base..base + size).step_by(PAGE_SIZE) {
            set.remove(&addr);
        }
        drop(set);
        embedder::os_free(ptr, size)
    }

    unsafe fn os_decommit(ptr: NonNull<u8>, size: usize) -> bool {
        DECOMMIT_CALLS.fetch_add(1, Ordering::Relaxed);
        DECOMMIT_BYTES.fetch_add(size, Ordering::Relaxed);
        let base = ptr.as_ptr() as usize;
        let mut set = decommitted_pages().lock().unwrap();
        for addr in (base..base + size).step_by(PAGE_SIZE) {
            assert!(
                set.insert(addr),
                "os_decommit called on already-decommitted page 0x{addr:x}"
            );
        }
        drop(set);
        // Simulate unmapping physical backing with PROT_NONE so any accidental
        // access before `os_commit` immediately faults!
        let rc = unsafe { libc::mprotect(ptr.as_ptr().cast(), size, libc::PROT_NONE) };
        assert_eq!(rc, 0, "mprotect(PROT_NONE) failed");
        true
    }

    unsafe fn os_commit(ptr: NonNull<u8>, size: usize) -> Option<bool> {
        COMMIT_CALLS.fetch_add(1, Ordering::Relaxed);
        COMMIT_BYTES.fetch_add(size, Ordering::Relaxed);
        let base = ptr.as_ptr() as usize;
        let mut set = decommitted_pages().lock().unwrap();
        for addr in (base..base + size).step_by(PAGE_SIZE) {
            assert!(
                set.remove(&addr),
                "os_commit called on already-committed page 0x{addr:x} (violates Platform::os_commit contract)"
            );
        }
        drop(set);
        let rc = unsafe {
            libc::mprotect(
                ptr.as_ptr().cast(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
            )
        };
        assert_eq!(rc, 0, "mprotect(PROT_READ|PROT_WRITE) failed");
        // Fill with non-zero bytes and report `is_zero = false` so we prove
        // the allocator zeroes on `allocate_zeroed` instead of trusting stale RAM!
        unsafe { ptr.as_ptr().write_bytes(0xCC, size) };
        Some(false)
    }

    fn relax() {
        std::thread::yield_now();
    }

    fn diagnostic(msg: &[u8]) {
        embedder::diagnostic(msg);
    }

    fn abort() -> ! {
        embedder::abort()
    }
}

rimalloc::set_platform!(VmKernel);

#[test]
fn os_decommit_reclaims_idle_slices_and_os_commit_restores_them() {
    // Allocate enough blocks to populate several 64 KiB arena slices, then free
    // them. Without `clock_ms()`, steady-state frees must NOT thrash `os_decommit`
    // until explicit `collect(true)`.
    let layout = Layout::from_size_align(64 * 1024, 8).unwrap();
    let mut ptrs = Vec::new();
    for _ in 0..16 {
        let slice = Rimalloc.allocate(layout).expect("allocate");
        let p = slice.as_ptr().cast::<u8>();
        unsafe { p.write_bytes(0x55, 64 * 1024) };
        ptrs.push(slice.cast::<u8>());
    }
    // Verify the initial arena reserve honored `MIN_ARENA_SIZE` (2 MiB, not 4 MiB).
    assert_eq!(
        MIN_ARENA_ALLOC_BYTES.load(Ordering::Relaxed),
        2 << 20,
        "expected initial arena reserve to be 2 MiB (MIN_ARENA_SIZE)"
    );

    for p in ptrs.drain(..) {
        unsafe { Rimalloc.deallocate(p, layout) };
    }
    assert_eq!(
        DECOMMIT_CALLS.load(Ordering::Relaxed),
        0,
        "without clock_ms(), frees must not synchronously thrash os_decommit before collect(true)"
    );

    Rimalloc.collect(true);

    assert!(
        DECOMMIT_CALLS.load(Ordering::Relaxed) > 0,
        "forced collection should invoke Platform::os_decommit"
    );
    assert!(
        DECOMMIT_BYTES.load(Ordering::Relaxed) >= 64 * 1024,
        "expected at least one 64 KiB slice decommitted"
    );

    // Over-aligned OS allocation (alignment > 64 KiB) hits the `!has_partial_free`
    // over-reserve fallback and must NEVER call `os_commit` on fresh `os_alloc` memory.
    let over_aligned = Layout::from_size_align(64, 256 * 1024).unwrap();
    let aligned_block = Rimalloc
        .allocate_zeroed(over_aligned)
        .expect("over-aligned allocate_zeroed");
    assert_eq!(
        aligned_block.as_ptr().cast::<u8>() as usize % (256 * 1024),
        0
    );
    unsafe { Rimalloc.deallocate(aligned_block.cast(), over_aligned) };

    // Re-allocating zeroed blocks from the same arena (including multi-slice
    // ranges that can span committed and decommitted slices) must recommit only
    // truly decommitted slices via `os_commit` and zero all non-zero bytes!
    for _ in 0..16 {
        let slice = Rimalloc.allocate_zeroed(layout).expect("allocate_zeroed");
        let p = slice.as_ptr().cast::<u8>();
        let bytes = unsafe { core::slice::from_raw_parts(p, 64 * 1024) };
        assert!(
            bytes.iter().all(|&b| b == 0),
            "recommitted memory must be zeroed when os_commit reports is_zero = false"
        );
        ptrs.push(slice.cast::<u8>());
    }
    assert!(
        COMMIT_CALLS.load(Ordering::Relaxed) > 0,
        "allocating from decommitted arena slices must invoke Platform::os_commit"
    );
    assert!(COMMIT_BYTES.load(Ordering::Relaxed) >= 64 * 1024);

    // Exercise mixed committed/decommitted multi-slice allocations directly:
    // free half, collect(true), then allocate larger 128 KiB zeroed blocks.
    for p in ptrs.drain(0..8) {
        unsafe { Rimalloc.deallocate(p, layout) };
    }
    Rimalloc.collect(true);
    let large_layout = Layout::from_size_align(128 * 1024, 16).unwrap();
    for _ in 0..4 {
        let slice = Rimalloc
            .allocate_zeroed(large_layout)
            .expect("mixed-slice allocate_zeroed");
        let bytes = unsafe { core::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), 128 * 1024) };
        assert!(
            bytes.iter().all(|&b| b == 0),
            "mixed committed/decommitted slice allocation must return all zeroes"
        );
        unsafe { Rimalloc.deallocate(slice.cast(), large_layout) };
    }

    for p in ptrs {
        unsafe { Rimalloc.deallocate(p, layout) };
    }

    // Clockless Delayed -> Immediate -> Delayed toggle must not wedge
    // `subproc.purge_expire` at a finite `At(...)` deadline when `clock_ms()` is `None`.
    // Use a singleton arena allocation (> 512 KiB `LARGE_MAX_OBJ_SIZE`) so freeing it
    // immediately queues slices in `slices_purge` in both debug and release builds.
    let prev_delay = Config::purge_delay_ms();
    Rimalloc.collect(true);
    Config::set_purge_delay_ms(100);
    let singleton = Layout::from_size_align(768 * 1024, 16).unwrap();
    let block = Rimalloc.allocate(singleton).expect("allocate singleton");
    unsafe {
        block.as_ptr().cast::<u8>().write_bytes(0x33, 768 * 1024);
        Rimalloc.deallocate(block.cast(), singleton);
    }
    let before = DECOMMIT_CALLS.load(Ordering::Relaxed);
    Config::set_purge_delay_ms(0);
    Config::set_purge_delay_ms(100);
    Rimalloc.collect(false);
    assert!(
        DECOMMIT_CALLS.load(Ordering::Relaxed) > before,
        "clockless Delayed->Immediate->Delayed must drain DUE_NOW arenas on collect(false)"
    );
    Config::set_purge_delay_ms(prev_delay);
}
