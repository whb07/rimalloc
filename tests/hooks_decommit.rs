//! Verifies `Platform::CAN_DECOMMIT = true` with `os_decommit` and `os_commit`
//! reclaim hooks on the `hooks` backend. Build with `--cfg mi_pal="hooks"`.

#![cfg(mi_pal = "hooks")]

use core::alloc::Layout;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicUsize, Ordering};

use rimalloc::Rimalloc;
use rimalloc::hooks::{self, OsAllocation};

#[path = "support/hooks_embedder.rs"]
mod embedder;

static DECOMMIT_CALLS: AtomicUsize = AtomicUsize::new(0);
static DECOMMIT_BYTES: AtomicUsize = AtomicUsize::new(0);
static COMMIT_CALLS: AtomicUsize = AtomicUsize::new(0);
static COMMIT_BYTES: AtomicUsize = AtomicUsize::new(0);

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
        embedder::os_alloc(size, align)
    }

    unsafe fn os_free(ptr: NonNull<u8>, size: usize) {
        embedder::os_free(ptr, size)
    }

    unsafe fn os_decommit(ptr: NonNull<u8>, size: usize) -> bool {
        DECOMMIT_CALLS.fetch_add(1, Ordering::Relaxed);
        DECOMMIT_BYTES.fetch_add(size, Ordering::Relaxed);
        // Simulate unmapping physical backing with PROT_NONE so any accidental
        // access before `os_commit` immediately faults!
        let rc = unsafe { libc::mprotect(ptr.as_ptr().cast(), size, libc::PROT_NONE) };
        assert_eq!(rc, 0, "mprotect(PROT_NONE) failed");
        true
    }

    unsafe fn os_commit(ptr: NonNull<u8>, size: usize) -> Option<bool> {
        COMMIT_CALLS.fetch_add(1, Ordering::Relaxed);
        COMMIT_BYTES.fetch_add(size, Ordering::Relaxed);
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
    // them and force collection so the purge path invokes `os_decommit`.
    let layout = Layout::from_size_align(64 * 1024, 8).unwrap();
    let mut ptrs = Vec::new();
    for _ in 0..16 {
        let slice = Rimalloc.allocate(layout).expect("allocate");
        let p = slice.as_ptr().cast::<u8>();
        unsafe { p.write_bytes(0x55, 64 * 1024) };
        ptrs.push(slice.cast::<u8>());
    }
    for p in ptrs.drain(..) {
        unsafe { Rimalloc.deallocate(p, layout) };
    }
    Rimalloc.collect(true);

    assert!(
        DECOMMIT_CALLS.load(Ordering::Relaxed) > 0,
        "forced collection should invoke Platform::os_decommit"
    );
    assert!(
        DECOMMIT_BYTES.load(Ordering::Relaxed) >= 64 * 1024,
        "expected at least one 64 KiB slice decommitted"
    );

    // Re-allocating zeroed blocks from the same arena must recommit the
    // PROT_NONE slices via `os_commit` and zero the 0xCC fill pattern!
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

    for p in ptrs {
        unsafe { Rimalloc.deallocate(p, layout) };
    }
}
