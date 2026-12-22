//! Verifies the low-address-space direct-allocation fallback in `os::alloc_aligned`
//! and runtime `Config::set_arena_max_object_size` clamping.

#![cfg(all(unix, not(miri)))]

use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use rimalloc_core::{
    Allocator, CommitOutcome, Config, DecommitOutcome, MemConfig, Memory, OsAlloc, OsAllocRequest,
    OsError, PageAccess,
};

#[path = "support/pal_embedder.rs"]
mod embedder;

/// When enabled, refuses every OS allocation strictly larger than 64 KiB
/// (blocking both arena reservation and 128 KiB over-reserve) while serving
/// exact 64 KiB requests on 64 KiB-aligned boundaries.
static TIGHT_VM_64K_ONLY: AtomicBool = AtomicBool::new(false);
static OVERRESERVE_REJECTS: AtomicUsize = AtomicUsize::new(0);
static EXACT_64K_GRANTS: AtomicUsize = AtomicUsize::new(0);

struct LowVmMemory;

// SAFETY: delegates to `embedder::PosixMemory` with a deterministic 64 KiB
// size cap when `TIGHT_VM_64K_ONLY` is set.
unsafe impl Memory for LowVmMemory {
    const OS_ALLOC_AVAILABLE: bool = true;
    const HAS_VIRTUAL_RESERVE: bool = true;
    const SUPPORTS_ALIGNED_HINT: bool = false;
    const FOREIGN_POINTERS: bool = false;
    const ADDRESS_BASE: bool = false;
    // Disable arena reservation so every fresh page goes directly through
    // `os::alloc_aligned` and exercises the 64 KiB low-VM fallback cleanly.
    const ARENA_RESERVE_BYTES_BY_DEFAULT: usize = 0;

    fn mem_config() -> MemConfig {
        embedder::PosixMemory::mem_config()
    }

    unsafe fn alloc(req: OsAllocRequest) -> Result<OsAlloc, OsError> {
        const SLICE: usize = 64 * 1024;
        if TIGHT_VM_64K_ONLY.load(Ordering::Acquire) {
            if req.size.get() > SLICE {
                OVERRESERVE_REJECTS.fetch_add(1, Ordering::Relaxed);
                return Err(OsError::ENOMEM);
            }
            let ptr = embedder::os_alloc(req.size.get(), SLICE).ok_or(OsError::ENOMEM)?;
            EXACT_64K_GRANTS.fetch_add(1, Ordering::Relaxed);
            return Ok(OsAlloc {
                ptr,
                is_large: false,
                is_zero: true,
            });
        }
        // SAFETY: forwarded to `PosixMemory`.
        unsafe { embedder::PosixMemory::alloc(req) }
    }

    unsafe fn free(addr: NonNull<u8>, size: usize) -> Result<(), OsError> {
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

type LowVmPal = embedder::PosixPal<LowVmMemory>;

static ALLOC: Allocator<LowVmPal> = Allocator::new();

#[test]
fn low_vm_direct_fallback_and_config_arena_max_object_size() {
    // Verify `set_arena_max_object_size` clamping, ceiling alignment, and 64 KiB rounding.
    Config::<LowVmPal>::set_arena_max_object_size(1);
    assert_eq!(Config::<LowVmPal>::arena_max_object_size(), 64 * 1024);
    Config::<LowVmPal>::set_arena_max_object_size(100_000);
    assert_eq!(Config::<LowVmPal>::arena_max_object_size(), 128 * 1024);
    Config::<LowVmPal>::set_arena_max_object_size(usize::MAX);
    assert_eq!(
        Config::<LowVmPal>::arena_max_object_size() % (64 * 1024),
        0,
        "clamped maximum must remain 64 KiB slice-aligned"
    );
    Config::<LowVmPal>::set_arena_max_object_size(64 * 1024);

    // Medium/large objects above `arena_max_object_size` (64 KiB) route straight
    // to singleton direct OS allocations and round-trip cleanly.
    let med = ALLOC.alloc_raw(32 * 1024).expect("32 KiB medium alloc");
    assert_eq!(med.addr().get() % 16, 0);
    let large = ALLOC
        .alloc_raw(200 * 1024)
        .expect("200 KiB > threshold alloc");
    assert_eq!(large.addr().get() % 16, 0);
    unsafe {
        ALLOC.free_raw(Some(med));
        ALLOC.free_raw(Some(large));
    }

    // Below 256 KiB such a page comes from an over-reserved mapping whose head
    // cannot be trimmed, so it starts above the mapping's base; it still
    // belongs to its normal bin.
    let blocks: Vec<_> = (0..16)
        .map(|_| ALLOC.alloc_raw(100 * 1024).expect("100 KiB alloc"))
        .collect();
    for block in blocks {
        unsafe { ALLOC.free_raw(Some(block)) };
    }

    // Initialize the page map using a small allocation, then enable tight
    // 64 KiB-only VM mode where 128 KiB over-reserve fails with ENOMEM.
    let warmup = ALLOC.alloc_raw(64).expect("warmup");
    unsafe { ALLOC.free_raw(Some(warmup)) };

    // A 10_000-byte allocation needs a new 64 KiB page for its size class.
    // With `ARENA_RESERVE_BYTES_BY_DEFAULT = 0`, `os::alloc_aligned(64 KiB, 64 KiB)`
    // tries 128 KiB over-reserve (rejected), then succeeds via the exact-64 KiB
    // low-address-space direct fallback.
    TIGHT_VM_64K_ONLY.store(true, Ordering::Release);
    let p = ALLOC.alloc_raw(10_000).expect(
        "10_000-byte allocation must succeed via exact-64 KiB direct fallback when 128 KiB over-reserve fails",
    );
    TIGHT_VM_64K_ONLY.store(false, Ordering::Release);

    assert_eq!(p.addr().get() % 16, 0);
    unsafe {
        p.as_ptr().write_bytes(0x5E, 10_000);
        assert_eq!(p.as_ptr().read(), 0x5E);
        assert_eq!(p.as_ptr().add(9_999).read(), 0x5E);
        ALLOC.free_raw(Some(p));
    }

    assert!(
        OVERRESERVE_REJECTS.load(Ordering::Relaxed) > 0,
        "expected over-reserve/arena attempts to be rejected under tight VM"
    );
    assert!(
        EXACT_64K_GRANTS.load(Ordering::Relaxed) > 0,
        "expected exact 64 KiB direct fallback to succeed"
    );
}
