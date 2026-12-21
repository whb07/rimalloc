//! Exercises a `libc-rust`-shaped `rimalloc-core` embedder:
//! - C-shaped API (`alloc_raw`, `zalloc_raw`, `alloc_aligned_raw`,
//!   `zalloc_aligned_raw`, `realloc_raw`, `free_raw`, `usable_size_raw`)
//! - Guaranteed 16-byte alignment across `0..=256` on alloc, zalloc, and
//!   shrink-realloc (including `realloc_raw(Some(p), 0)`)
//! - `CAllocError::InvalidAlignment` and `CAllocError::OutOfMemory` without
//!   mutating `errno`
//! - Public `fork_prepare` / `fork_parent` / `fork_child` around a real
//!   `libc::fork()` with background allocation traffic
//! - Public `thread_exit` and `AT_SECURE`-style `getenv -> Ok(None)`.

#![cfg(all(unix, not(miri)))]

use core::ffi::CStr;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

use rimalloc_core::parts::{ContextTls, ManualExit, SpinLock, ThreadContext, ThreadContextSource};
use rimalloc_core::{
    Allocator, CAllocError, CommitOutcome, Config, DecommitOutcome, Heap, MemConfig, Memory,
    OsAlloc, OsAllocRequest, OsError, PageAccess, Pal, Services,
};

#[path = "support/pal_embedder.rs"]
mod embedder;

static SECURE_EXEC: AtomicBool = AtomicBool::new(false);

struct LibcCtx;

// SAFETY: each thread gets its own zeroed `ThreadContext` and runs
// `ALLOC.thread_exit()` from its pthread destructor before freeing it.
unsafe impl ThreadContextSource for LibcCtx {
    fn current() -> NonNull<ThreadContext> {
        embedder::thread_context(|| unsafe { ALLOC.thread_exit() })
    }
}

struct LibcServices;

// SAFETY: neither `abort`, `write_stderr`, nor `getenv` allocates or unwinds.
unsafe impl Services for LibcServices {
    const HAS_FORK: bool = true;

    fn abort() -> ! {
        embedder::abort()
    }

    fn write_stderr(msg: &[u8]) {
        embedder::diagnostic(msg);
    }

    fn getenv(name: &CStr, result: &mut [u8]) -> Result<Option<usize>, ()> {
        if SECURE_EXEC.load(Ordering::Acquire)
            || !name.to_bytes().eq_ignore_ascii_case(b"rimalloc_test_var")
        {
            return Ok(None);
        }
        let val = b"1";
        result.get_mut(..val.len()).ok_or(())?.copy_from_slice(val);
        Ok(Some(val.len()))
    }
}

static OS_FREE_CALLS: AtomicUsize = AtomicUsize::new(0);
static OS_FREE_BYTES: AtomicUsize = AtomicUsize::new(0);

struct CountingLibcMemory;

// SAFETY: delegates all OS operations to `embedder::PosixMemory` while
// configuring a 4 MiB arena object threshold and counting `free` calls.
unsafe impl Memory for CountingLibcMemory {
    const OS_ALLOC_AVAILABLE: bool = true;
    const HAS_VIRTUAL_RESERVE: bool = true;
    const SUPPORTS_ALIGNED_HINT: bool = false;
    const FOREIGN_POINTERS: bool = false;
    const ADDRESS_BASE: bool = false;
    const ARENA_MAX_OBJECT_SIZE_BYTES_BY_DEFAULT: usize = 4 * 1024 * 1024;

    fn mem_config() -> MemConfig {
        embedder::PosixMemory::mem_config()
    }

    unsafe fn alloc(req: OsAllocRequest) -> Result<OsAlloc, OsError> {
        // SAFETY: forwarded to `PosixMemory`.
        unsafe { embedder::PosixMemory::alloc(req) }
    }

    unsafe fn free(addr: NonNull<u8>, size: usize) -> Result<(), OsError> {
        OS_FREE_CALLS.fetch_add(1, Ordering::Relaxed);
        OS_FREE_BYTES.fetch_add(size, Ordering::Relaxed);
        // SAFETY: forwarded to `PosixMemory`.
        unsafe { embedder::PosixMemory::free(addr, size) }
    }

    unsafe fn commit(start: NonNull<u8>, size: usize) -> Result<CommitOutcome, OsError> {
        // SAFETY: forwarded to `PosixMemory`.
        unsafe { embedder::PosixMemory::commit(start, size) }
    }

    unsafe fn decommit(start: NonNull<u8>, size: usize) -> Result<DecommitOutcome, OsError> {
        // SAFETY: forwarded to `PosixMemory`.
        unsafe { embedder::PosixMemory::decommit(start, size) }
    }

    unsafe fn reset(start: NonNull<u8>, size: usize) -> Result<(), OsError> {
        // SAFETY: forwarded to `PosixMemory`.
        unsafe { embedder::PosixMemory::reset(start, size) }
    }

    unsafe fn protect(start: NonNull<u8>, size: usize, access: PageAccess) -> Result<(), OsError> {
        // SAFETY: forwarded to `PosixMemory`.
        unsafe { embedder::PosixMemory::protect(start, size, access) }
    }
}

struct LibcPal;

// SAFETY: composes shipped parts upholding all `Pal` obligations.
unsafe impl Pal for LibcPal {
    type Tls = ContextTls<LibcCtx>;
    type Memory = CountingLibcMemory;
    type Lock = SpinLock<ManualExit<LibcCtx, embedder::StdYield>>;
    type Threads = ManualExit<LibcCtx, embedder::StdYield>;
    type Services = LibcServices;
}

static ALLOC: Allocator<LibcPal> = Allocator::new();

#[test]
fn c_shaped_api_alignment_zero_size_shrink_realloc_and_errors() {
    // 1. Every plain C size 0..=256 is 16-byte aligned and has unique ZST blocks.
    let z1 = ALLOC.alloc_raw(0).expect("alloc_raw(0)");
    let z2 = ALLOC.alloc_raw(0).expect("alloc_raw(0) #2");
    assert_ne!(z1, z2, "size-0 allocations must be distinct");
    assert_eq!(z1.addr().get() % 16, 0);
    assert_eq!(z2.addr().get() % 16, 0);
    assert!(unsafe { ALLOC.usable_size_raw(Some(z1)) } >= 16);
    assert_eq!(unsafe { ALLOC.usable_size_raw(None) }, 0);
    unsafe {
        ALLOC.free_raw(None);
        ALLOC.free_raw(Some(z1));
        ALLOC.free_raw(Some(z2));
    }

    for size in 0..=256usize {
        let p = ALLOC.alloc_raw(size).expect("alloc_raw");
        assert_eq!(p.addr().get() % 16, 0, "alloc_raw({size}) not 16B aligned");
        assert!(unsafe { ALLOC.usable_size_raw(Some(p)) } >= size.max(16));
        unsafe { p.as_ptr().write_bytes(0xAB, size.max(1)) };

        // Shrink-realloc down to 1, 7, 0 must preserve 16-byte alignment and
        // return a non-null unique block.
        let shrunk = unsafe { ALLOC.realloc_raw(Some(p), size % 16) }.expect("shrink realloc_raw");
        assert_eq!(
            shrunk.addr().get() % 16,
            0,
            "shrink realloc_raw({size} -> {}) not 16B aligned",
            size % 16
        );
        let preserved = size.min(size % 16);
        let bytes = unsafe { core::slice::from_raw_parts(shrunk.as_ptr(), preserved) };
        assert!(bytes.iter().all(|&b| b == 0xAB));

        let r0 = unsafe { ALLOC.realloc_raw(Some(shrunk), 0) }.expect("realloc_raw(p, 0)");
        assert_eq!(r0.addr().get() % 16, 0);
        unsafe { ALLOC.free_raw(Some(r0)) };

        let z = ALLOC.zalloc_raw(size).expect("zalloc_raw");
        assert_eq!(z.addr().get() % 16, 0, "zalloc_raw({size}) not 16B aligned");
        let zbytes = unsafe { core::slice::from_raw_parts(z.as_ptr(), size.max(16)) };
        assert!(zbytes.iter().all(|&b| b == 0));
        unsafe { ALLOC.free_raw(Some(z)) };
    }

    // 2. realloc_raw(None, n) behaves like alloc_raw(n).
    let from_none = unsafe { ALLOC.realloc_raw(None, 48) }.expect("realloc_raw(None, 48)");
    assert_eq!(from_none.addr().get() % 16, 0);
    unsafe { ALLOC.free_raw(Some(from_none)) };

    // 3. Invalid alignments return InvalidAlignment; oversize returns OutOfMemory.
    for bad_align in [0usize, 3, 6, 12, 24, 48, usize::MAX] {
        assert_eq!(
            ALLOC.alloc_aligned_raw(64, bad_align),
            Err(CAllocError::InvalidAlignment)
        );
        assert_eq!(
            ALLOC.zalloc_aligned_raw(64, bad_align),
            Err(CAllocError::InvalidAlignment)
        );
    }
    assert_eq!(ALLOC.alloc_raw(usize::MAX), Err(CAllocError::OutOfMemory));
    assert_eq!(
        ALLOC.alloc_aligned_raw(usize::MAX, 64),
        Err(CAllocError::OutOfMemory)
    );

    // Valid alignments including size == 0 and large alignments.
    for align in [1usize, 2, 4, 8, 16, 32, 64, 256, 4096, 65536] {
        let p = ALLOC
            .zalloc_aligned_raw(0, align)
            .expect("zalloc_aligned_raw(0)");
        assert_eq!(p.addr().get() % align, 0);
        assert_eq!(unsafe { p.as_ptr().read() }, 0);
        unsafe { ALLOC.free_raw(Some(p)) };

        let p2 = ALLOC
            .alloc_aligned_raw(128, align)
            .expect("alloc_aligned_raw(128)");
        assert_eq!(p2.addr().get() % align, 0);
        unsafe { ALLOC.free_raw(Some(p2)) };
    }

    // 4. Heap<P> C-shaped API round-trip.
    let heap = Heap::<LibcPal>::new().expect("Heap::new");
    let hp = heap.alloc_raw(5).expect("heap alloc_raw");
    assert_eq!(hp.addr().get() % 16, 0);
    assert!(heap.owns(hp.as_ptr()));
    let hgrown = unsafe { heap.realloc_raw(Some(hp), 512) }.expect("heap realloc_raw");
    assert_eq!(hgrown.addr().get() % 16, 0);
    assert!(unsafe { heap.usable_size_raw(Some(hgrown)) } >= 512);
    unsafe { heap.free_raw(Some(hgrown)) };
    assert_eq!(
        heap.alloc_aligned_raw(32, 3),
        Err(CAllocError::InvalidAlignment)
    );
    drop(heap);

    // 5. AT_SECURE-style getenv suppression.
    let mut buf = [0u8; 16];
    SECURE_EXEC.store(false, Ordering::Release);
    assert_eq!(
        LibcServices::getenv(c"RIMALLOC_TEST_VAR", &mut buf),
        Ok(Some(1))
    );
    SECURE_EXEC.store(true, Ordering::Release);
    assert_eq!(
        LibcServices::getenv(c"RIMALLOC_TEST_VAR", &mut buf),
        Ok(None)
    );
    SECURE_EXEC.store(false, Ordering::Release);

    // 6. Allocations above `ARENA_MAX_OBJECT_SIZE_BYTES_BY_DEFAULT` (4 MiB)
    // bypass arenas and call `Memory::free` immediately on free.
    assert_eq!(Config::<LibcPal>::arena_max_object_size(), 4 * 1024 * 1024);
    let big_size = 8 * 1024 * 1024;
    let big = ALLOC.alloc_raw(big_size).expect("alloc_raw(8 MiB)");
    assert_eq!(big.addr().get() % 16, 0);
    let frees_before = OS_FREE_CALLS.load(Ordering::Relaxed);
    let bytes_before = OS_FREE_BYTES.load(Ordering::Relaxed);
    unsafe { ALLOC.free_raw(Some(big)) };
    assert!(
        OS_FREE_CALLS.load(Ordering::Relaxed) > frees_before,
        "freeing > arena_max_object_size must release OS backing immediately"
    );
    assert!(
        OS_FREE_BYTES.load(Ordering::Relaxed) - bytes_before >= big_size,
        "immediate OS free must cover the 8 MiB allocation"
    );
}

#[test]
fn public_fork_hooks_quiesce_allocator_across_real_fork() {
    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = Arc::clone(&stop);
    let worker = thread::spawn(move || {
        while !worker_stop.load(Ordering::Relaxed) {
            let p = ALLOC.alloc_raw(128).expect("worker alloc_raw");
            unsafe {
                p.as_ptr().write_bytes(0x5A, 128);
                ALLOC.free_raw(Some(p));
            }
        }
    });

    // Ensure allocator is initialized and parent holds a live block across fork.
    let parent_block = ALLOC.alloc_raw(256).expect("parent block");
    unsafe { parent_block.as_ptr().write_bytes(0xCC, 256) };

    // SAFETY: pairing `fork_prepare` with `fork_parent` / `fork_child` around `libc::fork`.
    unsafe {
        ALLOC.fork_prepare();
        let pid = libc::fork();
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            ALLOC.fork_child();
            // Child frees parent's block and allocates fresh blocks cleanly.
            let bytes = core::slice::from_raw_parts(parent_block.as_ptr(), 256);
            if !bytes.iter().all(|&b| b == 0xCC) {
                libc::_exit(2);
            }
            ALLOC.free_raw(Some(parent_block));
            let Ok(child_p) = ALLOC.zalloc_raw(1024) else {
                libc::_exit(3);
            };
            let ok = child_p.addr().get() % 16 == 0
                && core::slice::from_raw_parts(child_p.as_ptr(), 1024)
                    .iter()
                    .all(|&b| b == 0);
            ALLOC.free_raw(Some(child_p));
            libc::_exit(if ok { 0 } else { 4 });
        } else {
            ALLOC.fork_parent();
            let mut status: libc::c_int = 0;
            assert_eq!(libc::waitpid(pid, &raw mut status, 0), pid);
            assert!(
                libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
                "forked child failed with status {status}"
            );
        }
    }

    stop.store(true, Ordering::Relaxed);
    worker.join().expect("worker");
    unsafe { ALLOC.free_raw(Some(parent_block)) };
}
