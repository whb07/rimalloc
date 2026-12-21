//! Verifies custom [`Memory`] with `can_decommit = true`, strict `PROT_NONE`
//! decommit enforcement, and non-zero recommit (`is_zero = false`) on a
//! clockless `Pal`.

#![cfg(all(unix, not(miri)))]

use core::alloc::Layout;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use rimalloc_core::parts::{ContextTls, ManualExit, SpinLock, ThreadContext, ThreadContextSource};
use rimalloc_core::{
    Allocator, CommitOutcome, Config, DecommitOutcome, MemConfig, Memory, OsAlloc, OsAllocRequest,
    OsError, PageAccess, Pal,
};

#[path = "support/pal_embedder.rs"]
mod embedder;

static DECOMMIT_CALLS: AtomicUsize = AtomicUsize::new(0);
static DECOMMIT_BYTES: AtomicUsize = AtomicUsize::new(0);
static COMMIT_CALLS: AtomicUsize = AtomicUsize::new(0);
static COMMIT_BYTES: AtomicUsize = AtomicUsize::new(0);
static MIN_ARENA_ALLOC_BYTES: AtomicUsize = AtomicUsize::new(usize::MAX);

const MIN_ARENA_SIZE: usize = 2 << 20;

fn decommitted_pages() -> &'static Mutex<HashSet<usize>> {
    static SET: OnceLock<Mutex<HashSet<usize>>> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(HashSet::new()))
}

struct VmCtx;

// SAFETY: each thread gets its own zeroed `ThreadContext` and tears it down on exit.
unsafe impl ThreadContextSource for VmCtx {
    fn current() -> NonNull<ThreadContext> {
        embedder::thread_context(|| unsafe { ALLOC.thread_exit() })
    }
}

struct VmMemory;

// SAFETY: `alloc`/`free`/`decommit`/`commit` maintain valid page-aligned POSIX
// mappings, never allocate from this allocator, and report `is_zero` truthfully.
unsafe impl Memory for VmMemory {
    const OS_ALLOC_AVAILABLE: bool = true;
    const HAS_VIRTUAL_RESERVE: bool = false;
    const SUPPORTS_ALIGNED_HINT: bool = false;
    const FOREIGN_POINTERS: bool = true;
    const ADDRESS_BASE: bool = false;
    const ARENA_RESERVE_BYTES_BY_DEFAULT: usize = 2 * 1024 * 1024;

    fn mem_config() -> MemConfig {
        let page = embedder::page_size();
        MemConfig::new(page, page, MemConfig::DEFAULT.virtual_address_bits())
            .with_min_arena_size(MIN_ARENA_SIZE)
            .with_can_decommit(true)
    }

    unsafe fn alloc(req: OsAllocRequest) -> Result<OsAlloc, OsError> {
        let size = req.size.get();
        if size >= MIN_ARENA_SIZE {
            MIN_ARENA_ALLOC_BYTES.fetch_min(size, Ordering::Relaxed);
        }
        let align = req.try_alignment.get().max(4096);
        let (ptr, is_zero) = embedder::os_alloc(size, align).ok_or(OsError::ENOMEM)?;
        Ok(OsAlloc {
            ptr,
            is_large: false,
            is_zero,
        })
    }

    unsafe fn free(addr: NonNull<u8>, size: usize) -> Result<(), OsError> {
        let page = embedder::page_size();
        let base = addr.as_ptr() as usize;
        let mut set = decommitted_pages().lock().unwrap();
        for a in (base..base + size).step_by(page) {
            set.remove(&a);
        }
        drop(set);
        embedder::os_free(addr, size);
        Ok(())
    }

    unsafe fn decommit(start: NonNull<u8>, size: usize) -> Result<DecommitOutcome, OsError> {
        DECOMMIT_CALLS.fetch_add(1, Ordering::Relaxed);
        DECOMMIT_BYTES.fetch_add(size, Ordering::Relaxed);
        let page = embedder::page_size();
        let base = start.as_ptr() as usize;
        let mut set = decommitted_pages().lock().unwrap();
        for addr in (base..base + size).step_by(page) {
            assert!(
                set.insert(addr),
                "decommit called on already-decommitted page 0x{addr:x}"
            );
        }
        drop(set);
        let rc = unsafe { libc::mprotect(start.as_ptr().cast(), size, libc::PROT_NONE) };
        assert_eq!(rc, 0, "mprotect(PROT_NONE) failed");
        Ok(DecommitOutcome {
            needs_recommit: true,
        })
    }

    unsafe fn commit(start: NonNull<u8>, size: usize) -> Result<CommitOutcome, OsError> {
        COMMIT_CALLS.fetch_add(1, Ordering::Relaxed);
        COMMIT_BYTES.fetch_add(size, Ordering::Relaxed);
        let page = embedder::page_size();
        let base = start.as_ptr() as usize;
        let mut set = decommitted_pages().lock().unwrap();
        for addr in (base..base + size).step_by(page) {
            assert!(
                set.remove(&addr),
                "commit called on already-committed page 0x{addr:x}"
            );
        }
        drop(set);
        let rc = unsafe {
            libc::mprotect(
                start.as_ptr().cast(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
            )
        };
        assert_eq!(rc, 0, "mprotect(PROT_READ|PROT_WRITE) failed");
        unsafe { start.as_ptr().write_bytes(0xCC, size) };
        Ok(CommitOutcome { is_zero: false })
    }

    unsafe fn reset(_start: NonNull<u8>, _size: usize) -> Result<(), OsError> {
        Ok(())
    }

    unsafe fn protect(
        _start: NonNull<u8>,
        _size: usize,
        _access: PageAccess,
    ) -> Result<(), OsError> {
        Err(OsError::ENOSYS)
    }
}

struct VmPal;

// SAFETY: composes shipped parts with `VmMemory` and clockless `PosixServices`.
unsafe impl Pal for VmPal {
    type Tls = ContextTls<VmCtx>;
    type Memory = VmMemory;
    type Lock = SpinLock<ManualExit<VmCtx, embedder::StdYield>>;
    type Threads = ManualExit<VmCtx, embedder::StdYield>;
    type Services = embedder::PosixServices;
}

static ALLOC: Allocator<VmPal> = Allocator::new();

#[test]
fn os_decommit_reclaims_idle_slices_and_os_commit_restores_them() {
    let layout = Layout::from_size_align(64 * 1024, 8).unwrap();
    let mut ptrs = Vec::new();
    for _ in 0..16 {
        let slice = ALLOC.allocate(layout).expect("allocate");
        let p = slice.as_ptr().cast::<u8>();
        unsafe { p.write_bytes(0x55, 64 * 1024) };
        ptrs.push(slice.cast::<u8>());
    }
    assert_eq!(
        MIN_ARENA_ALLOC_BYTES.load(Ordering::Relaxed),
        MIN_ARENA_SIZE,
        "expected initial arena reserve to be 2 MiB (MIN_ARENA_SIZE)"
    );

    let before_free = DECOMMIT_CALLS.load(Ordering::Relaxed);
    for p in ptrs.drain(..) {
        unsafe { ALLOC.deallocate(p, layout) };
    }
    assert_eq!(
        DECOMMIT_CALLS.load(Ordering::Relaxed),
        before_free,
        "without clock_now_ms(), frees must not synchronously thrash decommit before collect(true)"
    );

    ALLOC.collect(true);

    assert!(
        DECOMMIT_CALLS.load(Ordering::Relaxed) > 0,
        "forced collection should invoke Memory::decommit"
    );
    assert!(
        DECOMMIT_BYTES.load(Ordering::Relaxed) >= 64 * 1024,
        "expected at least one 64 KiB slice decommitted"
    );

    let over_aligned = Layout::from_size_align(64, 256 * 1024).unwrap();
    let aligned_block = ALLOC
        .allocate_zeroed(over_aligned)
        .expect("over-aligned allocate_zeroed");
    assert_eq!(
        aligned_block.as_ptr().cast::<u8>() as usize % (256 * 1024),
        0
    );
    unsafe { ALLOC.deallocate(aligned_block.cast(), over_aligned) };

    for _ in 0..16 {
        let slice = ALLOC.allocate_zeroed(layout).expect("allocate_zeroed");
        let p = slice.as_ptr().cast::<u8>();
        let bytes = unsafe { core::slice::from_raw_parts(p, 64 * 1024) };
        assert!(
            bytes.iter().all(|&b| b == 0),
            "recommitted memory must be zeroed when commit reports is_zero = false"
        );
        ptrs.push(slice.cast::<u8>());
    }
    assert!(
        COMMIT_CALLS.load(Ordering::Relaxed) > 0,
        "allocating from decommitted arena slices must invoke Memory::commit"
    );
    assert!(COMMIT_BYTES.load(Ordering::Relaxed) >= 64 * 1024);

    for p in ptrs.drain(0..8) {
        unsafe { ALLOC.deallocate(p, layout) };
    }
    ALLOC.collect(true);
    let large_layout = Layout::from_size_align(128 * 1024, 16).unwrap();
    for _ in 0..4 {
        let slice = ALLOC
            .allocate_zeroed(large_layout)
            .expect("mixed-slice allocate_zeroed");
        let bytes = unsafe { core::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), 128 * 1024) };
        assert!(
            bytes.iter().all(|&b| b == 0),
            "mixed committed/decommitted slice allocation must return all zeroes"
        );
        unsafe { ALLOC.deallocate(slice.cast(), large_layout) };
    }

    for p in ptrs {
        unsafe { ALLOC.deallocate(p, layout) };
    }

    let prev_delay = Config::<VmPal>::purge_delay_ms();
    ALLOC.collect(true);
    Config::<VmPal>::set_purge_delay_ms(100);
    let singleton = Layout::from_size_align(768 * 1024, 16).unwrap();
    let block = ALLOC.allocate(singleton).expect("allocate singleton");
    unsafe {
        block.as_ptr().cast::<u8>().write_bytes(0x33, 768 * 1024);
        ALLOC.deallocate(block.cast(), singleton);
    }
    let before = DECOMMIT_CALLS.load(Ordering::Relaxed);
    Config::<VmPal>::set_purge_delay_ms(0);
    Config::<VmPal>::set_purge_delay_ms(100);
    ALLOC.collect(false);
    assert!(
        DECOMMIT_CALLS.load(Ordering::Relaxed) > before,
        "clockless Delayed->Immediate->Delayed must drain DUE_NOW arenas on collect(false)"
    );
    Config::<VmPal>::set_purge_delay_ms(prev_delay);
}
