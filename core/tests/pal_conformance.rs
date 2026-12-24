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
    OsAllocRequest, OsError, PageAccess, Pal, RawLock, Services, Tls,
};

#[path = "support/pal_embedder.rs"]
mod embedder;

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
    type Lock = SpinLock<embedder::StdThreads>;
    type Threads = embedder::StdThreads;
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
    check_lock::<SpinLock<embedder::StdThreads>>().expect("SpinLock<StdThreads> conformance");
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

#[test]
fn check_getenv_case_insensitive_handles_edge_lengths_and_rejects_bugs() {
    struct LenServices<const LEN: usize>;
    unsafe impl<const LEN: usize> Services for LenServices<LEN> {
        fn abort() -> ! {
            std::process::abort()
        }
        fn getenv(name: &core::ffi::CStr, result: &mut [u8]) -> Result<Option<usize>, ()> {
            if name.to_bytes().eq_ignore_ascii_case(b"RIMALLOC_EDGE_VAR") {
                if LEN > result.len() {
                    return Err(());
                }
                result[..LEN].fill(b'a');
                return Ok(Some(LEN));
            }
            Ok(None)
        }
    }

    // Positive boundary lengths including empty, 64, 128/129, 256, and >256.
    check_getenv_case_insensitive::<LenServices<0>>(c"rimalloc_edge_var").expect("len=0");
    check_getenv_case_insensitive::<LenServices<1>>(c"rimalloc_edge_var").expect("len=1");
    check_getenv_case_insensitive::<LenServices<64>>(c"rimalloc_edge_var").expect("len=64");
    check_getenv_case_insensitive::<LenServices<128>>(c"rimalloc_edge_var").expect("len=128");
    check_getenv_case_insensitive::<LenServices<129>>(c"rimalloc_edge_var").expect("len=129");
    check_getenv_case_insensitive::<LenServices<256>>(c"rimalloc_edge_var").expect("len=256");
    check_getenv_case_insensitive::<LenServices<300>>(c"rimalloc_edge_var").expect("len=300");

    // 1. Case-sensitive lookup misses lowercase query.
    struct CaseSensitiveServices;
    unsafe impl Services for CaseSensitiveServices {
        fn abort() -> ! {
            std::process::abort()
        }
        fn getenv(name: &core::ffi::CStr, result: &mut [u8]) -> Result<Option<usize>, ()> {
            if name.to_bytes() == b"RIMALLOC_EDGE_VAR" {
                if 5 > result.len() {
                    return Err(());
                }
                result[..5].copy_from_slice(b"12345");
                return Ok(Some(5));
            }
            Ok(None)
        }
    }
    assert!(check_getenv_case_insensitive::<CaseSensitiveServices>(c"rimalloc_edge_var").is_err());

    // 2. Exact-fit NUL off-by-one bug (requires `len + 1` bytes).
    struct NeedsExtraNulServices;
    unsafe impl Services for NeedsExtraNulServices {
        fn abort() -> ! {
            std::process::abort()
        }
        fn getenv(name: &core::ffi::CStr, result: &mut [u8]) -> Result<Option<usize>, ()> {
            if name.to_bytes().eq_ignore_ascii_case(b"RIMALLOC_EDGE_VAR") {
                if 5 >= result.len() {
                    return Err(());
                }
                result[..5].copy_from_slice(b"12345");
                return Ok(Some(5));
            }
            Ok(None)
        }
    }
    assert!(check_getenv_case_insensitive::<NeedsExtraNulServices>(c"rimalloc_edge_var").is_err());

    // 3. Bogus `Ok(Some(0))` on `&mut []` even when the value exceeds 256 bytes.
    struct BogusEmptyProbeLongServices;
    unsafe impl Services for BogusEmptyProbeLongServices {
        fn abort() -> ! {
            std::process::abort()
        }
        fn getenv(name: &core::ffi::CStr, result: &mut [u8]) -> Result<Option<usize>, ()> {
            if name.to_bytes().eq_ignore_ascii_case(b"RIMALLOC_EDGE_VAR") {
                return if result.is_empty() {
                    Ok(Some(0))
                } else {
                    Err(())
                };
            }
            Ok(None)
        }
    }
    assert!(
        check_getenv_case_insensitive::<BogusEmptyProbeLongServices>(c"rimalloc_edge_var").is_err()
    );

    // 4. Silent truncation on an undersized buffer instead of returning `Err(())`.
    struct TruncatingServices;
    unsafe impl Services for TruncatingServices {
        fn abort() -> ! {
            std::process::abort()
        }
        fn getenv(name: &core::ffi::CStr, result: &mut [u8]) -> Result<Option<usize>, ()> {
            if name.to_bytes().eq_ignore_ascii_case(b"RIMALLOC_EDGE_VAR") {
                if result.is_empty() {
                    return Err(());
                }
                let val = b"12345";
                let n = val.len().min(result.len());
                result[..n].copy_from_slice(&val[..n]);
                return Ok(Some(n));
            }
            Ok(None)
        }
    }
    assert!(check_getenv_case_insensitive::<TruncatingServices>(c"rimalloc_edge_var").is_err());

    // 5. Inconsistent `Ok(None)` on a non-empty buffer after matching `&mut []`.
    struct FlakyPresenceServices;
    unsafe impl Services for FlakyPresenceServices {
        fn abort() -> ! {
            std::process::abort()
        }
        fn getenv(name: &core::ffi::CStr, result: &mut [u8]) -> Result<Option<usize>, ()> {
            if name.to_bytes().eq_ignore_ascii_case(b"RIMALLOC_EDGE_VAR") && result.is_empty() {
                return Err(());
            }
            Ok(None)
        }
    }
    assert!(check_getenv_case_insensitive::<FlakyPresenceServices>(c"rimalloc_edge_var").is_err());
}

#[test]
fn check_error_preserved_matches_obligation_5_boundary() {
    thread_local! {
        static ERR: Cell<i32> = const { Cell::new(0) };
    }
    let set_err = |e| ERR.with(|c| c.set(e));
    let get_err = || ERR.with(Cell::get);

    // `Services::getenv` is only called at startup (not in Obligation 5), so a
    // `Pal` whose `getenv` sets `errno`/`LastError` must still pass.
    struct ErrnoSettingGetenv;
    unsafe impl Services for ErrnoSettingGetenv {
        fn abort() -> ! {
            std::process::abort()
        }
        fn getenv(_name: &core::ffi::CStr, _result: &mut [u8]) -> Result<Option<usize>, ()> {
            ERR.with(|c| c.set(99));
            Ok(None)
        }
    }
    struct GetenvPal;
    unsafe impl Pal for GetenvPal {
        type Tls = ContextTls<ThreadLocalCtx>;
        type Memory = StdAllocMemory;
        type Lock = SpinLock<embedder::StdThreads>;
        type Threads = embedder::StdThreads;
        type Services = ErrnoSettingGetenv;
    }
    check_error_preserved::<GetenvPal>(set_err, get_err)
        .expect("Services::getenv is outside Obligation 5 and must not fail check_error_preserved");

    // Obligation 5 services (`clock_now_ms`, `write_stderr`) MUST fail if they clobber errno.
    struct ClobbersClock;
    unsafe impl Services for ClobbersClock {
        fn abort() -> ! {
            std::process::abort()
        }
        fn clock_now_ms() -> Option<u64> {
            ERR.with(|c| c.set(99));
            Some(1)
        }
    }
    struct BadClockPal;
    unsafe impl Pal for BadClockPal {
        type Tls = ContextTls<ThreadLocalCtx>;
        type Memory = StdAllocMemory;
        type Lock = SpinLock<embedder::StdThreads>;
        type Threads = embedder::StdThreads;
        type Services = ClobbersClock;
    }
    assert!(check_error_preserved::<BadClockPal>(set_err, get_err).is_err());

    struct ClobbersStderr;
    unsafe impl Services for ClobbersStderr {
        fn abort() -> ! {
            std::process::abort()
        }
        fn write_stderr(_msg: &[u8]) {
            ERR.with(|c| c.set(99));
        }
    }
    struct BadStderrPal;
    unsafe impl Pal for BadStderrPal {
        type Tls = ContextTls<ThreadLocalCtx>;
        type Memory = StdAllocMemory;
        type Lock = SpinLock<embedder::StdThreads>;
        type Threads = embedder::StdThreads;
        type Services = ClobbersStderr;
    }
    assert!(check_error_preserved::<BadStderrPal>(set_err, get_err).is_err());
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
    unsafe fn commit(start: NonNull<u8>, size: usize) -> Result<CommitOutcome, OsError> {
        // SAFETY: the range is live and exclusively owned.
        unsafe { start.as_ptr().write_bytes(0xAA, size) };
        Ok(CommitOutcome { is_zero: false })
    }
    embedder::forward_memory!(StdAllocMemory: free, decommit, reset, protect);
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
        embedder::forward_memory!(FixedRegion: alloc, free, commit, decommit, reset, protect);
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
        embedder::forward_memory!(StdAllocMemory: free, commit, decommit, reset, protect);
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
        embedder::forward_memory!(StdAllocMemory: alloc, free, commit, reset, protect);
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
