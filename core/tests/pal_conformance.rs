//! Exercises `rimalloc_core::conformance` (`check_tls`, `check_lock`,
//! `check_memory`) against ready-made core parts and a custom `WaitWord`
//! implementation (runs on all platforms including Windows and Miri).

use core::cell::Cell;
use core::num::NonZeroUsize;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Condvar, Mutex, OnceLock};
use std::thread;

use rimalloc_core::conformance::{
    check_error_preserved, check_getenv_case_insensitive, check_lock, check_memory, check_pal,
    check_services, check_tls,
};
use rimalloc_core::parts::{
    ContextTls, FixedRegion, ManualExit, SpinLock, ThreadContext, ThreadContextSource, WaitLock,
    WaitWord,
};
use rimalloc_core::{
    CommitMode, CommitOutcome, DecommitOutcome, LockWord, MemConfig, Memory, MemorySource, OsAlloc,
    OsAllocRequest, OsError, PageAccess, Pal, RawLock, Services, Threads, Tls,
};

struct StdThreads;

// SAFETY: default exit hooks are no-ops and `thread::yield_now` neither
// allocates nor unwinds.
unsafe impl Threads for StdThreads {
    fn yield_now() {
        thread::yield_now();
    }
}

struct TestServices;

// SAFETY: never allocates from `rimalloc-core` or unwinds.
unsafe impl Services for TestServices {
    fn abort() -> ! {
        std::process::abort()
    }

    fn getenv(name: &core::ffi::CStr, result: &mut [u8]) -> Result<Option<usize>, ()> {
        if name.to_bytes().eq_ignore_ascii_case(b"RIMALLOC_FAKE_VAR") {
            let val = b"12345";
            if val.len() > result.len() {
                return Err(());
            }
            result[..val.len()].copy_from_slice(val);
            return Ok(Some(val.len()));
        }
        Ok(None)
    }
}

struct TestPal;

// SAFETY: composes shipped parts and `StdAllocMemory`.
unsafe impl Pal for TestPal {
    type Tls = ContextTls<ThreadLocalCtx>;
    type Memory = StdAllocMemory;
    type Lock = SpinLock<StdThreads>;
    type Threads = StdThreads;
    type Services = TestServices;
}

struct ThreadLocalCtx;

// SAFETY: each thread gets its own zeroed `ThreadContext` at a stable TLS
// address for the duration of this test.
unsafe impl ThreadContextSource for ThreadLocalCtx {
    fn current() -> NonNull<ThreadContext> {
        thread_local! {
            static CTX: ThreadContext = const { ThreadContext::new() };
        }
        CTX.with(|c| NonNull::from(c))
    }
}

struct CondvarWait;

fn wait_table() -> &'static (Mutex<()>, Condvar) {
    static TABLE: OnceLock<(Mutex<()>, Condvar)> = OnceLock::new();
    TABLE.get_or_init(|| (Mutex::new(()), Condvar::new()))
}

// SAFETY: checks `*word == expected` under a condvar mutex so wakeups are never
// lost, and never allocates from `rimalloc-core` or unwinds.
unsafe impl WaitWord for CondvarWait {
    fn wait(word: &AtomicU32, expected: u32) {
        let (lock, cv) = wait_table();
        let mut guard = lock.lock().unwrap();
        while word.load(Ordering::Acquire) == expected {
            guard = cv.wait(guard).unwrap();
        }
    }

    fn wake_one(_word: &AtomicU32) {
        let (lock, cv) = wait_table();
        let _guard = lock.lock().unwrap();
        cv.notify_one();
    }
}

struct StdAllocMemory;

// SAFETY: delegates to Rust's global allocator for page-aligned zeroed blocks.
unsafe impl Memory for StdAllocMemory {
    const SOURCE: MemorySource = MemorySource::Committed;
    const FOREIGN_POINTERS: bool = true;
    const ADDRESS_BASE: bool = false;

    fn mem_config() -> MemConfig {
        MemConfig::new(4096, 4096, MemConfig::DEFAULT.virtual_address_bits())
            .with_can_decommit(true)
    }

    unsafe fn alloc(req: OsAllocRequest) -> Result<OsAlloc, OsError> {
        let align = req.try_alignment.get().max(4096);
        let layout = core::alloc::Layout::from_size_align(req.size.get(), align)
            .map_err(|_| OsError::ENOMEM)?;
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
        let ptr = NonNull::new(ptr).ok_or(OsError::ENOMEM)?;
        Ok(OsAlloc {
            ptr,
            is_large: false,
            is_zero: true,
        })
    }

    unsafe fn free(addr: NonNull<u8>, size: usize) -> Result<(), OsError> {
        let layout =
            core::alloc::Layout::from_size_align(size, 4096).map_err(|_| OsError::ENOMEM)?;
        unsafe { std::alloc::dealloc(addr.as_ptr(), layout) };
        Ok(())
    }

    unsafe fn commit(_start: NonNull<u8>, _size: usize) -> Result<CommitOutcome, OsError> {
        Ok(CommitOutcome { is_zero: false })
    }

    unsafe fn decommit(_start: NonNull<u8>, _size: usize) -> Result<DecommitOutcome, OsError> {
        Ok(DecommitOutcome {
            needs_recommit: false,
        })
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

#[test]
fn ready_made_parts_pass_conformance_checks() {
    check_tls::<ContextTls<ThreadLocalCtx>>().expect("ContextTls conformance");
    check_lock::<SpinLock<ManualExit>>().expect("SpinLock<ManualExit> conformance");
    check_lock::<SpinLock<StdThreads>>().expect("SpinLock<StdThreads> conformance");
    check_lock::<WaitLock<CondvarWait>>().expect("WaitLock conformance");
    check_memory::<FixedRegion>().expect("FixedRegion default conformance");
    check_memory::<FixedRegion<0x4000_0000, 25, { 2 << 20 }>>()
        .expect("FixedRegion parameterized conformance");
    check_memory::<FixedRegion<0x4000_0000, 25, { 2 << 20 }, 16384>>()
        .expect("FixedRegion 16 KiB page conformance");
    check_memory::<StdAllocMemory>().expect("StdAllocMemory conformance");
    check_services::<TestServices>().expect("Services conformance");
    check_getenv_case_insensitive::<TestServices>(c"rimalloc_fake_var")
        .expect("case-insensitive getenv conformance");
    check_pal::<TestPal>().expect("Pal conformance");

    thread_local! {
        static FAKE_ERR: Cell<i32> = const { Cell::new(0) };
    }
    check_error_preserved::<TestPal>(
        |err| FAKE_ERR.with(|c| c.set(err)),
        || FAKE_ERR.with(Cell::get),
    )
    .expect("error preservation conformance");
}

/// `StdAllocMemory` that can reserve, with one promise broken: `ZERO` claims a
/// reservation reads zero though `commit` hands out dirty memory, `BITS` is the
/// address width it reports.
struct Broken<const ZERO: bool, const BITS: usize>;

// SAFETY: not upheld on purpose; only `check_memory` uses it.
unsafe impl<const ZERO: bool, const BITS: usize> Memory for Broken<ZERO, BITS> {
    const SOURCE: MemorySource = MemorySource::Reservable;
    const FOREIGN_POINTERS: bool = true;
    const ADDRESS_BASE: bool = false;

    fn mem_config() -> MemConfig {
        MemConfig::new(4096, 4096, BITS)
    }
    unsafe fn alloc(req: OsAllocRequest) -> Result<OsAlloc, OsError> {
        let reserve = req.commit == CommitMode::ReserveOnly;
        // SAFETY: forwarded.
        let alloc = unsafe { StdAllocMemory::alloc(req) }?;
        Ok(OsAlloc {
            is_zero: !reserve || ZERO,
            ..alloc
        })
    }
    unsafe fn free(addr: NonNull<u8>, size: usize) -> Result<(), OsError> {
        // SAFETY: forwarded.
        unsafe { StdAllocMemory::free(addr, size) }
    }
    unsafe fn commit(start: NonNull<u8>, size: usize) -> Result<CommitOutcome, OsError> {
        // SAFETY: the range is live and exclusively owned.
        unsafe { start.as_ptr().write_bytes(0xAA, size) };
        Ok(CommitOutcome { is_zero: false })
    }
    unsafe fn decommit(start: NonNull<u8>, size: usize) -> Result<DecommitOutcome, OsError> {
        // SAFETY: forwarded.
        unsafe { StdAllocMemory::decommit(start, size) }
    }
    unsafe fn reset(_start: NonNull<u8>, _size: usize) -> Result<(), OsError> {
        Ok(())
    }
    unsafe fn protect(_: NonNull<u8>, _: usize, _: PageAccess) -> Result<(), OsError> {
        Err(OsError::ENOSYS)
    }
}

/// Slots shared by every thread and thread identity, as if `Tls` were a global.
struct OneSlot;

// SAFETY: not upheld on purpose; only `check_tls` uses it, on one thread.
unsafe impl Tls for OneSlot {
    const INIT_AS_NULL: bool = true;

    fn get<const SLOT: usize>() -> *mut u8 {
        ONE_SLOT.load(Ordering::Relaxed)
    }
    fn set<const SLOT: usize>(value: *mut u8) {
        ONE_SLOT.store(value, Ordering::Relaxed);
    }
    fn thread_id() -> NonZeroUsize {
        NonZeroUsize::new(16).unwrap()
    }
}

static ONE_SLOT: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());

/// A lock everyone gets.
struct OpenLock;

// SAFETY: not upheld on purpose; only `check_lock` uses it, on one thread.
unsafe impl RawLock for OpenLock {
    fn try_lock(_word: &LockWord) -> bool {
        true
    }
    fn lock(_word: &LockWord) {}
    unsafe fn unlock(_word: &LockWord) {}
}

#[test]
fn check_tls_rejects_slots_that_alias() {
    assert!(check_tls::<OneSlot>().is_err());
}

#[test]
fn check_lock_rejects_a_lock_that_does_not_exclude() {
    assert!(check_lock::<OpenLock>().is_err());
}

#[test]
fn check_memory_rejects_false_zero_claims_bad_geometry_and_unreachable_addresses() {
    const BITS: usize = MemConfig::DEFAULT.virtual_address_bits();
    check_memory::<Broken<false, BITS>>().expect("dirty commit, truthfully reported");
    assert!(check_memory::<Broken<true, BITS>>().is_err());
    // No host maps memory below 64 KiB.
    assert!(check_memory::<Broken<false, 16>>().is_err());
    // An invalid `mem_config` is reported before anything is allocated.
    assert!(check_memory::<Broken<false, 0>>().is_err());

    // Non-zero `address_base` with `ADDRESS_BASE = false` is rejected.
    struct BadBase;
    unsafe impl Memory for BadBase {
        const SOURCE: MemorySource = MemorySource::Donated;
        const FOREIGN_POINTERS: bool = true;
        const ADDRESS_BASE: bool = false;
        fn mem_config() -> MemConfig {
            MemConfig::new(4096, 4096, 30).with_address_range(0x10_0000, 1 << 30)
        }
        unsafe fn alloc(_: OsAllocRequest) -> Result<OsAlloc, OsError> {
            Err(OsError::ENOMEM)
        }
        unsafe fn free(_: NonNull<u8>, _: usize) -> Result<(), OsError> {
            Ok(())
        }
        unsafe fn commit(_: NonNull<u8>, _: usize) -> Result<CommitOutcome, OsError> {
            Ok(CommitOutcome { is_zero: false })
        }
        unsafe fn decommit(_: NonNull<u8>, _: usize) -> Result<DecommitOutcome, OsError> {
            Ok(DecommitOutcome {
                needs_recommit: false,
            })
        }
        unsafe fn reset(_: NonNull<u8>, _: usize) -> Result<(), OsError> {
            Ok(())
        }
        unsafe fn protect(_: NonNull<u8>, _: usize, _: PageAccess) -> Result<(), OsError> {
            Err(OsError::ENOSYS)
        }
    }
    assert!(check_memory::<BadBase>().is_err());

    // Sub-granularity allocation rejection when `page_size < alloc_granularity`.
    struct RejectsSmallAlloc;
    unsafe impl Memory for RejectsSmallAlloc {
        const SOURCE: MemorySource = MemorySource::Committed;
        const FOREIGN_POINTERS: bool = true;
        const ADDRESS_BASE: bool = false;
        fn mem_config() -> MemConfig {
            MemConfig::new(4096, 65536, BITS)
        }
        unsafe fn alloc(req: OsAllocRequest) -> Result<OsAlloc, OsError> {
            if req.size.get() < 65536 {
                return Err(OsError::ENOMEM);
            }
            unsafe { StdAllocMemory::alloc(req) }
        }
        unsafe fn free(addr: NonNull<u8>, size: usize) -> Result<(), OsError> {
            unsafe { StdAllocMemory::free(addr, size) }
        }
        unsafe fn commit(s: NonNull<u8>, n: usize) -> Result<CommitOutcome, OsError> {
            unsafe { StdAllocMemory::commit(s, n) }
        }
        unsafe fn decommit(s: NonNull<u8>, n: usize) -> Result<DecommitOutcome, OsError> {
            unsafe { StdAllocMemory::decommit(s, n) }
        }
        unsafe fn reset(s: NonNull<u8>, n: usize) -> Result<(), OsError> {
            unsafe { StdAllocMemory::reset(s, n) }
        }
        unsafe fn protect(s: NonNull<u8>, n: usize, a: PageAccess) -> Result<(), OsError> {
            unsafe { StdAllocMemory::protect(s, n, a) }
        }
    }
    assert!(check_memory::<RejectsSmallAlloc>().is_err());

    // Over-rounding decommit that clobbers neighboring pages is caught.
    struct ClobbersNeighbors;
    unsafe impl Memory for ClobbersNeighbors {
        const SOURCE: MemorySource = MemorySource::Committed;
        const FOREIGN_POINTERS: bool = true;
        const ADDRESS_BASE: bool = false;
        fn mem_config() -> MemConfig {
            MemConfig::new(4096, 4096, BITS).with_can_decommit(true)
        }
        unsafe fn alloc(req: OsAllocRequest) -> Result<OsAlloc, OsError> {
            unsafe { StdAllocMemory::alloc(req) }
        }
        unsafe fn free(addr: NonNull<u8>, size: usize) -> Result<(), OsError> {
            unsafe { StdAllocMemory::free(addr, size) }
        }
        unsafe fn commit(_: NonNull<u8>, _: usize) -> Result<CommitOutcome, OsError> {
            Ok(CommitOutcome { is_zero: false })
        }
        unsafe fn decommit(start: NonNull<u8>, size: usize) -> Result<DecommitOutcome, OsError> {
            // Simulate over-rounding into the next page when decommitting 1 page.
            if size == 4096 {
                // SAFETY: only called by `check_memory`'s 3-page isolation test on page 1.
                unsafe { start.as_ptr().add(4096).write(0xFF) };
            }
            Ok(DecommitOutcome {
                needs_recommit: false,
            })
        }
        unsafe fn reset(s: NonNull<u8>, n: usize) -> Result<(), OsError> {
            unsafe { StdAllocMemory::reset(s, n) }
        }
        unsafe fn protect(s: NonNull<u8>, n: usize, a: PageAccess) -> Result<(), OsError> {
            unsafe { StdAllocMemory::protect(s, n, a) }
        }
    }
    assert!(check_memory::<ClobbersNeighbors>().is_err());
}

#[test]
fn wait_lock_enforces_mutual_exclusion_under_contention() {
    static LOCK: LockWord = LockWord::new();
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    const THREADS: usize = 4;
    const ITERS: usize = if cfg!(miri) { 25 } else { 2000 };

    let barrier = Arc::new(Barrier::new(THREADS));
    let handles: Vec<_> = (0..THREADS)
        .map(|_| {
            let b = Arc::clone(&barrier);
            thread::spawn(move || {
                b.wait();
                for _ in 0..ITERS {
                    WaitLock::<CondvarWait>::lock(&LOCK);
                    let v = COUNTER.load(Ordering::Relaxed);
                    COUNTER.store(v + 1, Ordering::Relaxed);
                    // SAFETY: this thread acquired `LOCK` above.
                    unsafe { WaitLock::<CondvarWait>::unlock(&LOCK) };
                }
            })
        })
        .collect();
    for h in handles {
        h.join().expect("worker");
    }
    assert_eq!(COUNTER.load(Ordering::Relaxed), THREADS * ITERS);
}
