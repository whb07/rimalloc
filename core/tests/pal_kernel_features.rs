//! Small 4 MiB fixed-region heap and lock-free `try_alloc_atomic` /
//! `try_alloc_zeroed_atomic` / `try_free_atomic` via composed `rimalloc-core`
//! parts. The platform counts every lock, memory and service call, so the
//! test can hold the atomic entry points to their contract: they reach none.

#![cfg(all(unix, not(miri)))]

use core::alloc::Layout;
use core::ffi::CStr;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;

use rimalloc_core::parts::{
    ContextTls, FixedRegion, ManualExit, SpinLock, ThreadContext, ThreadContextSource,
};
use rimalloc_core::{
    Allocator, CommitOutcome, DecommitOutcome, Heap, LockWord, MemConfig, Memory, OsAlloc,
    OsAllocRequest, OsError, PageAccess, Pal, RawLock, Services, Stats,
};

#[path = "support/pal_embedder.rs"]
mod embedder;

const ADDRESS_BASE: usize = 0x2000_0000_0000;

static LOCK_CALLS: AtomicUsize = AtomicUsize::new(0);
static MEMORY_CALLS: AtomicUsize = AtomicUsize::new(0);
static SERVICE_CALLS: AtomicUsize = AtomicUsize::new(0);

type InnerLock = SpinLock<ManualExit<embedder::StdYield>>;
type InnerMemory = FixedRegion<ADDRESS_BASE, 28, { 2 << 20 }>;
type InnerServices = embedder::PosixServices;

struct CountingLock;

// SAFETY: forwards to the shipped spin lock; counting neither allocates nor
// touches `errno`.
unsafe impl RawLock for CountingLock {
    fn lock(word: &LockWord) {
        LOCK_CALLS.fetch_add(1, Ordering::Relaxed);
        InnerLock::lock(word);
    }
    fn try_lock(word: &LockWord) -> bool {
        LOCK_CALLS.fetch_add(1, Ordering::Relaxed);
        InnerLock::try_lock(word)
    }
    unsafe fn unlock(word: &LockWord) {
        // SAFETY: forwarded from the caller, which holds `word`.
        unsafe { InnerLock::unlock(word) }
    }
}

struct CountingMemory;

// SAFETY: forwards to the shipped fixed-region part.
unsafe impl Memory for CountingMemory {
    const OS_ALLOC_AVAILABLE: bool = InnerMemory::OS_ALLOC_AVAILABLE;
    const HAS_VIRTUAL_RESERVE: bool = InnerMemory::HAS_VIRTUAL_RESERVE;
    const SUPPORTS_ALIGNED_HINT: bool = InnerMemory::SUPPORTS_ALIGNED_HINT;
    const FOREIGN_POINTERS: bool = InnerMemory::FOREIGN_POINTERS;
    const ADDRESS_BASE: bool = InnerMemory::ADDRESS_BASE;
    const ARENA_RESERVE_BYTES_BY_DEFAULT: usize = InnerMemory::ARENA_RESERVE_BYTES_BY_DEFAULT;

    fn mem_config() -> MemConfig {
        MEMORY_CALLS.fetch_add(1, Ordering::Relaxed);
        InnerMemory::mem_config()
    }
    unsafe fn alloc(req: OsAllocRequest) -> Result<OsAlloc, OsError> {
        MEMORY_CALLS.fetch_add(1, Ordering::Relaxed);
        unsafe { InnerMemory::alloc(req) }
    }
    unsafe fn free(addr: NonNull<u8>, size: usize) -> Result<(), OsError> {
        MEMORY_CALLS.fetch_add(1, Ordering::Relaxed);
        unsafe { InnerMemory::free(addr, size) }
    }
    unsafe fn commit(start: NonNull<u8>, size: usize) -> Result<CommitOutcome, OsError> {
        MEMORY_CALLS.fetch_add(1, Ordering::Relaxed);
        unsafe { InnerMemory::commit(start, size) }
    }
    unsafe fn decommit(start: NonNull<u8>, size: usize) -> Result<DecommitOutcome, OsError> {
        MEMORY_CALLS.fetch_add(1, Ordering::Relaxed);
        unsafe { InnerMemory::decommit(start, size) }
    }
    unsafe fn reset(start: NonNull<u8>, size: usize) -> Result<(), OsError> {
        MEMORY_CALLS.fetch_add(1, Ordering::Relaxed);
        unsafe { InnerMemory::reset(start, size) }
    }
    unsafe fn protect(start: NonNull<u8>, size: usize, access: PageAccess) -> Result<(), OsError> {
        MEMORY_CALLS.fetch_add(1, Ordering::Relaxed);
        unsafe { InnerMemory::protect(start, size, access) }
    }
}

struct CountingServices;

// SAFETY: forwards to the POSIX test services.
unsafe impl Services for CountingServices {
    fn abort() -> ! {
        InnerServices::abort()
    }
    fn clock_now_ms() -> Option<i64> {
        SERVICE_CALLS.fetch_add(1, Ordering::Relaxed);
        InnerServices::clock_now_ms()
    }
    fn random_buf(buf: &mut [u8]) -> bool {
        SERVICE_CALLS.fetch_add(1, Ordering::Relaxed);
        InnerServices::random_buf(buf)
    }
    fn write_stderr(msg: &[u8]) {
        SERVICE_CALLS.fetch_add(1, Ordering::Relaxed);
        InnerServices::write_stderr(msg);
    }
    fn getenv(name: &CStr, result: &mut [u8]) -> Result<Option<usize>, ()> {
        SERVICE_CALLS.fetch_add(1, Ordering::Relaxed);
        InnerServices::getenv(name, result)
    }
}

struct KernelCtx;

// SAFETY: each thread gets its own zeroed `ThreadContext` and runs
// `thread_exit` from its pthread destructor.
unsafe impl ThreadContextSource for KernelCtx {
    fn current() -> NonNull<ThreadContext> {
        embedder::thread_context(|| unsafe { ALLOC.thread_exit() })
    }
}

struct KernelPal;

// SAFETY: shipped parts behind counting wrappers, over POSIX thread contexts.
unsafe impl Pal for KernelPal {
    type Tls = ContextTls<KernelCtx>;
    type Memory = CountingMemory;
    type Lock = CountingLock;
    type Threads = ManualExit<embedder::StdYield>;
    type Services = CountingServices;
}

static ALLOC: Allocator<KernelPal> = Allocator::new();

fn platform_calls() -> [usize; 3] {
    [
        LOCK_CALLS.load(Ordering::Relaxed),
        MEMORY_CALLS.load(Ordering::Relaxed),
        SERVICE_CALLS.load(Ordering::Relaxed),
    ]
}

/// Runs `f`, which must take no lock and make no memory or service call. No
/// other thread may be inside the allocator meanwhile.
fn atomically<T>(what: &str, f: impl FnOnce() -> T) -> T {
    let before = platform_calls();
    let result = f();
    assert_eq!(
        platform_calls(),
        before,
        "{what} reached the platform ([locks, memory, services])"
    );
    result
}

#[test]
fn small_arena_and_atomic_fast_paths() {
    let small_layout = Layout::from_size_align(64, 16).unwrap();
    // An uninitialized thread: the atomic paths must not initialize anything.
    assert!(
        atomically("try_alloc_atomic before init", || unsafe {
            ALLOC.try_alloc_atomic(small_layout)
        })
        .is_none()
    );
    assert_eq!(platform_calls(), [0, 0, 0]);

    const HEAP_BYTES: usize = 4 << 20;
    let region = embedder::map_in_span(ADDRESS_BASE, 16 << 20, 16, HEAP_BYTES);
    unsafe { region.as_ptr().write_bytes(0xA5, HEAP_BYTES) };
    assert!(unsafe { ALLOC.add_region(region, HEAP_BYTES, false) });

    let anchor = ALLOC.allocate(small_layout).expect("warmup anchor");
    // The counters are live: donating memory and the first allocation took
    // locks, and reading the geometry was a memory call.
    let warm = platform_calls();
    assert!(warm[0] > 0 && warm[1] > 0, "counters are dead: {warm:?}");

    let p1 = atomically("try_alloc_atomic", || unsafe {
        ALLOC.try_alloc_atomic(small_layout)
    })
    .expect("atomic fast path hit");
    assert_eq!(p1.as_ptr() as usize % 16, 0);
    assert!(unsafe { ALLOC.usable_size(p1) } >= 64);

    let p2 = atomically("try_alloc_zeroed_atomic", || unsafe {
        ALLOC.try_alloc_zeroed_atomic(small_layout)
    })
    .expect("atomic zeroed fast path hit");
    assert_eq!(p2.as_ptr() as usize % 16, 0);
    let bytes = unsafe { core::slice::from_raw_parts(p2.as_ptr(), 64) };
    assert!(bytes.iter().all(|&b| b == 0));

    let zst = Layout::from_size_align(0, 1).unwrap();
    let big = Layout::from_size_align(4096, 16).unwrap();
    let over_aligned = Layout::from_size_align(64, 2048).unwrap();
    for refused in [zst, big, over_aligned] {
        assert!(
            atomically("a refused try_alloc_atomic", || unsafe {
                ALLOC.try_alloc_atomic(refused)
            })
            .is_none()
        );
    }

    let small_aligned = Layout::from_size_align(4, 16).unwrap();
    if let Some(p_sa) = unsafe { ALLOC.try_alloc_atomic(small_aligned) } {
        assert_eq!(p_sa.as_ptr() as usize % 16, 0);
        unsafe { ALLOC.deallocate(p_sa, small_aligned) };
    }

    assert!(atomically("try_free_atomic (local)", || unsafe {
        ALLOC.try_free_atomic(p1)
    }));
    assert!(atomically("try_free_atomic (local)", || unsafe {
        ALLOC.try_free_atomic(p2)
    }));
    assert!(
        !atomically("try_free_atomic (last block)", || unsafe {
            ALLOC.try_free_atomic(anchor.cast())
        }),
        "last live block on a page must return false from try_free_atomic"
    );
    unsafe { ALLOC.deallocate(anchor.cast(), small_layout) };

    // Blocks of another thread: first while it is alive (its page is foreign
    // and owned), then after it exited holding one (its page is abandoned).
    let (to_main, from_owner) = mpsc::channel::<[usize; 3]>();
    let (to_owner, from_main) = mpsc::channel::<()>();
    let owner = thread::spawn(move || {
        let blocks: [usize; 3] = core::array::from_fn(|_| {
            ALLOC.allocate(small_layout).unwrap().cast::<u8>().as_ptr() as usize
        });
        to_main.send(blocks).unwrap();
        // Quiescent, outside the allocator, while the main thread measures.
        from_main.recv().unwrap();
    });
    let [foreign, kept, abandoned] = from_owner
        .recv()
        .unwrap()
        .map(|addr| NonNull::new(addr as *mut u8).unwrap());
    let freed = atomically("try_free_atomic (foreign)", || unsafe {
        ALLOC.try_free_atomic(foreign)
    });
    // Debug, padded and tracked builds decline a foreign block so that a
    // failed publication leaves nothing half-recorded.
    assert_eq!(freed, !cfg!(any(debug_assertions, feature = "secure")));
    to_owner.send(()).unwrap();
    owner.join().unwrap();
    assert!(
        !atomically("try_free_atomic (abandoned)", || unsafe {
            ALLOC.try_free_atomic(abandoned)
        }),
        "try_free_atomic must never claim an abandoned page"
    );
    unsafe {
        if !freed {
            ALLOC.deallocate(foreign, small_layout);
        }
        ALLOC.deallocate(kept, small_layout);
        ALLOC.deallocate(abandoned, small_layout);
    }

    let block_layout = Layout::from_size_align(4000, 8).unwrap();
    let mut blocks = Vec::new();
    for _ in 0..1024 {
        let Ok(slice) = ALLOC.allocate(block_layout) else {
            break;
        };
        blocks.push(slice.cast::<u8>());
    }
    assert!(
        blocks.len() * 4000 >= 3 << 20,
        "expected >= 3 MiB usable from a 4 MiB region, got {} KiB",
        (blocks.len() * 4000) / 1024
    );
    for p in blocks {
        unsafe { ALLOC.deallocate(p, block_layout) };
    }

    for &size in &[100 * 1024, 256 * 1024, 512 * 1024] {
        let large_layout = Layout::from_size_align(size, 16).unwrap();
        let slice = ALLOC
            .allocate_zeroed(large_layout)
            .expect("large object in (84.7 KiB, 512 KiB] must succeed in 4 MiB fixed heap");
        assert!(slice.len() >= size);
        let bytes = unsafe { core::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), size) };
        assert!(bytes.iter().all(|&b| b == 0));
        unsafe { ALLOC.deallocate(slice.cast(), large_layout) };
    }
    ALLOC.collect(true);

    let heap = Heap::<KernelPal>::new().expect("isolated heap in 4 MiB fixed region");
    let hblock = heap
        .allocate_zeroed(small_layout)
        .expect("heap small alloc");
    let snap = Stats::capture::<KernelPal>();
    assert!(snap.reserved_bytes > 0);
    assert!(snap.committed_bytes >= snap.reserved_bytes);
    assert!(snap.arena_count >= 1);
    assert!(snap.active_threads >= 1);
    unsafe { heap.deallocate(hblock.cast(), small_layout) };
    drop(heap);
}
