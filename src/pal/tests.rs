//! Checks the selected backend against the contract in `contract.rs`.

#[cfg(all(target_os = "macos", rimalloc_os_process))]
mod apple;
#[cfg(rimalloc_pal = "hooks")]
mod hooks_host;
#[cfg(all(target_os = "macos", rimalloc_os_process))]
mod sys_apple;
#[cfg(all(target_os = "freebsd", rimalloc_os_process))]
mod sys_freebsd;
#[cfg(all(any(target_os = "linux", target_os = "android"), rimalloc_os_process))]
pub(crate) mod sys_linux;
#[cfg(all(windows, rimalloc_os_process))]
mod sys_windows;

use core::ptr;

use super::{ActivePal as P, Pal, ThreadSlot, Tls as _};
use crate::allocator::config::{PAGE_FLAG_MASK, THREADID_ABANDONED_MAPPED};

type ActiveTls = <P as Pal>::Tls;

pub(crate) fn node_mask(nodes: &[u8]) -> super::NumaNodeMask {
    let mut mask = super::NumaNodeMask::EMPTY;
    for &node in nodes {
        mask.set(node);
    }
    mask
}

fn slots() -> [*mut u8; ThreadSlot::COUNT] {
    [
        ActiveTls::get::<{ ThreadSlot::THEAP_DEFAULT }>(),
        ActiveTls::get::<{ ThreadSlot::THEAP_CACHED }>(),
        ActiveTls::get::<{ ThreadSlot::THEAP_MAIN }>(),
        ActiveTls::get::<{ ThreadSlot::THREAD_LOCALS }>(),
        ActiveTls::get::<{ ThreadSlot::RECURSE }>(),
    ]
}

fn set(slot: usize, value: *mut u8) {
    match slot {
        ThreadSlot::THEAP_DEFAULT => ActiveTls::set::<{ ThreadSlot::THEAP_DEFAULT }>(value),
        ThreadSlot::THEAP_CACHED => ActiveTls::set::<{ ThreadSlot::THEAP_CACHED }>(value),
        ThreadSlot::THEAP_MAIN => ActiveTls::set::<{ ThreadSlot::THEAP_MAIN }>(value),
        ThreadSlot::THREAD_LOCALS => ActiveTls::set::<{ ThreadSlot::THREAD_LOCALS }>(value),
        _ => ActiveTls::set::<{ ThreadSlot::RECURSE }>(value),
    }
}

fn run_in_new_thread<T: Send + 'static>(body: impl FnOnce() -> T + Send + 'static) -> T {
    match std::thread::spawn(body).join() {
        Ok(value) => value,
        Err(_) => panic!("test thread panicked"),
    }
}

#[test]
fn thread_id_meets_the_contract() {
    let tid = ActiveTls::thread_id().get();
    assert_eq!(tid, ActiveTls::thread_id().get());
    assert_eq!(tid, crate::allocator::init::current_thread_id::<P>());
    assert!(tid > 1);
    assert_eq!(tid & PAGE_FLAG_MASK, 0);
    assert_ne!(tid, THREADID_ABANDONED_MAPPED);

    let child = run_in_new_thread(|| ActiveTls::thread_id().get());
    assert!(child > 1);
    assert_eq!(child & PAGE_FLAG_MASK, 0);
    assert_ne!(child, THREADID_ABANDONED_MAPPED);
    assert_ne!(tid, child);
}

/// A raw `pthread` start routine reads the slots before the new thread has
/// allocated; `std::thread` allocates first, which initializes the thread's
/// heap on targets where this test binary's `malloc` is the allocator under
/// test.
#[cfg(unix)]
#[test]
fn slots_start_at_their_initial_values_on_a_new_thread() {
    use core::ffi::c_void;

    extern "C" fn read_slots(out: *mut c_void) -> *mut c_void {
        // SAFETY: `out` is the spawning thread's array, which outlives the join.
        unsafe {
            out.cast::<[usize; ThreadSlot::COUNT]>()
                .write(slots().map(|slot| slot as usize))
        };
        ptr::null_mut()
    }

    let mut initial = [usize::MAX; ThreadSlot::COUNT];
    // SAFETY: the thread is joined before `initial` is read or dropped.
    unsafe {
        let mut thread = core::mem::zeroed::<libc::pthread_t>();
        let out = ptr::from_mut(&mut initial).cast::<c_void>();
        assert_eq!(
            libc::pthread_create(&raw mut thread, ptr::null(), read_slots, out),
            0
        );
        assert_eq!(libc::pthread_join(thread, ptr::null_mut()), 0);
    }

    let theap_empty = crate::allocator::init::empty_theap().as_ptr() as usize;
    let locals_empty = ptr::from_ref(&crate::allocator::thread_local::THREAD_LOCALS_EMPTY) as usize;
    let expected = if ActiveTls::INIT_AS_NULL {
        [0; ThreadSlot::COUNT]
    } else {
        [theap_empty, theap_empty, 0, locals_empty, 0]
    };
    assert_eq!(initial, expected);
}

/// On targets where this test binary's own `malloc` is the allocator under
/// test, a marker in a heap slot must not be live across an allocation. Each
/// slot is therefore written, snapshotted onto the stack and restored before
/// anything is checked.
#[test]
fn slots_are_independent_words() {
    run_in_new_thread(|| {
        let initial = slots();
        let mut markers = [0_usize; ThreadSlot::COUNT];
        let mut seen = [[ptr::null_mut(); ThreadSlot::COUNT]; ThreadSlot::COUNT];
        for slot in 0..ThreadSlot::COUNT {
            set(slot, ptr::from_mut(&mut markers[slot]).cast());
            seen[slot] = slots();
            set(slot, initial[slot]);
        }
        let restored = slots();

        assert_eq!(restored, initial);
        for slot in 0..ThreadSlot::COUNT {
            let mut expected = initial;
            expected[slot] = ptr::from_mut(&mut markers[slot]).cast();
            assert_eq!(seen[slot], expected, "slot {slot}");
        }
    });
}

#[test]
fn a_slot_is_private_to_its_thread() {
    run_in_new_thread(|| {
        // Only diagnostic output reads the recursion flag, so it may stay set
        // while another thread starts.
        let mut marker = 0_usize;
        ActiveTls::set::<{ ThreadSlot::RECURSE }>(ptr::from_mut(&mut marker).cast());
        let elsewhere = run_in_new_thread(|| ActiveTls::get::<{ ThreadSlot::RECURSE }>() as usize);
        let here = ActiveTls::get::<{ ThreadSlot::RECURSE }>() as usize;
        ActiveTls::set::<{ ThreadSlot::RECURSE }>(ptr::null_mut());

        assert_eq!(elsewhere, 0);
        assert_eq!(here, ptr::from_mut(&mut marker) as usize);
    });
}

/// An explicit `thread_done` must disarm the exit hook, or the destructor
/// would run on a heap that has already been released.
#[cfg(all(unix, rimalloc_os_process))]
#[test]
fn explicit_thread_done_disarms_the_exit_hook() {
    use crate::allocator::init::{thread_done, thread_init};

    let key = super::backend::thread_exit_key();
    let cleared = run_in_new_thread(move || {
        let mut cleared = true;
        for _ in 0..3 {
            thread_init::<P>();
            // SAFETY: initialization registered the process-lifetime key;
            // `pthread_getspecific` only reads this thread's value.
            assert!(!unsafe { libc::pthread_getspecific(key) }.is_null());
            unsafe { thread_done::<P>(core::ptr::null_mut()) };
            // SAFETY: the key stays registered after thread teardown. Only the
            // pointer value is inspected, never the released heap.
            cleared &= unsafe { libc::pthread_getspecific(key) }.is_null();
        }
        // Restore a live association even when testing a broken version, so
        // its stale destructor cannot run while the failure is reported.
        thread_init::<P>();
        cleared
    });
    assert!(
        cleared,
        "explicit teardown left a released thread heap armed"
    );
}

#[cfg(rimalloc_os_process)]
#[test]
fn process_hooks_are_registered_with_the_loader() {
    // The attach hook is what ends preloading.
    assert!(!crate::allocator::init::is_preloading());
}

#[test]
fn memcpy_and_memset_accept_null_and_dangling_for_zero_length() {
    let mut byte = 0x5au8;
    let valid_mut = ptr::from_mut(&mut byte);
    let valid_const = ptr::from_ref(&byte);
    let dangling_mut = ptr::dangling_mut::<u8>();
    let dangling_const = ptr::dangling::<u8>();

    // SAFETY: zero-length `memcpy_fast`, `memset_fast`, and `memzero_fast` must
    // not dereference either pointer, allowing null or dangling inputs per their
    // contract.
    unsafe {
        super::memcpy_fast(ptr::null_mut(), ptr::null(), 0);
        super::memcpy_fast(valid_mut, ptr::null(), 0);
        super::memcpy_fast(ptr::null_mut(), valid_const, 0);
        super::memcpy_fast(dangling_mut, dangling_const, 0);
        super::memset_fast::<P>(ptr::null_mut(), 0xaa, 0);
        super::memset_fast::<P>(dangling_mut, 0xaa, 0);
        super::memset_fast::<P>(ptr::null_mut(), 0, 0);
        assert_eq!(
            super::memzero_fast::<P>(ptr::null_mut(), 0),
            ptr::null_mut()
        );
        assert_eq!(super::memzero_fast::<P>(dangling_mut, 0), dangling_mut);
    }
    assert_eq!(byte, 0x5a);
}

/// Fills `buf` with `0xa5`, zeroes `len` bytes from `buf[start]` with `f`, and
/// checks that `f` returned that pointer and zeroed exactly that range.
fn check_zero_fill(
    buf: &mut [u8],
    start: usize,
    len: usize,
    f: unsafe fn(*mut u8, usize) -> *mut u8,
    label: &str,
) {
    assert!(start + len <= buf.len());
    buf.fill(0xa5);
    // SAFETY: `start + len <= buf.len()`, checked above.
    let dst = unsafe { buf.as_mut_ptr().add(start) };
    // SAFETY: `dst..dst + len` lies inside the writable `buf`.
    let ret = unsafe { f(dst, len) };
    assert_eq!(ret, dst, "{label}: return pointer, len {len} start {start}");
    assert!(
        buf[..start].iter().all(|&b| b == 0xa5),
        "{label} before: len {len} start {start}"
    );
    assert!(
        buf[start..start + len].iter().all(|&b| b == 0),
        "{label} inside: len {len} start {start}"
    );
    assert!(
        buf[start + len..].iter().all(|&b| b == 0xa5),
        "{label} after: len {len} start {start}"
    );
}

unsafe fn memzero_wrap(dst: *mut u8, n: usize) -> *mut u8 {
    // SAFETY: forwarded from `check_zero_fill`.
    unsafe { super::memzero_fast::<P>(dst, n) }
}

#[test]
fn memzero_fast_zeroes_small_ranges_and_returns_dst() {
    let mut buf = [0u8; 320];
    for len in [0, 1, 3, 7, 8, 15, 16, 31, 32, 63, 64, 128, 256] {
        for off in [0, 1, 7] {
            check_zero_fill(&mut buf, 16 + off, len, memzero_wrap, "memzero_fast");
        }
    }
}

// Not under Miri, which uses the portable fallback and spent ten minutes
// interpreting these fills.
#[test]
#[cfg(not(miri))]
fn memset_fast_zero_fills_large_ranges_at_every_alignment() {
    #[repr(C, align(64))]
    struct Buf([u8; 4096 + 256]);
    const GUARD: usize = 64;
    let mut buf = Buf([0; 4096 + 256]);

    // Exhaustive small-to-medium byte lengths covering every tier boundary.
    for len in 0..=300 {
        for off in [0, 1, 5, 15, 16, 31, 32, 63] {
            check_zero_fill(&mut buf.0, GUARD + off, len, memzero_wrap, "memzero_fast");
        }
    }

    unsafe fn memset_zero(dst: *mut u8, n: usize) -> *mut u8 {
        // SAFETY: forwarded from `check_zero_fill`.
        unsafe { super::memset_fast::<P>(dst, 0, n) };
        dst
    }

    // Around every length the `DC ZVA` and 128B-loop paths treat differently:
    // thresholds (256 B, Apple's 1 KiB, the 1.5 KiB layout split), one/two/three
    // blocks, and lengths ending just before or after a 64B boundary, tested at
    // all 64 start alignments.
    let lens = [
        0, 64, 128, 255, 256, 257, 300, 319, 320, 321, 383, 384, 385, 447, 448, 511, 512, 513,
        1000, 1023, 1024, 1025, 1535, 1536, 1537, 2047, 2048, 2049, 3072, 4033, 4095, 4096,
    ];
    for len in lens {
        for off in 0..64 {
            check_zero_fill(&mut buf.0, GUARD + off, len, memzero_wrap, "memzero_fast");
            check_zero_fill(&mut buf.0, GUARD + off, len, memset_zero, "memset_fast(0)");
        }
    }

    // Multi-page fills crossing 4 KiB and 16 KiB page boundaries.
    let mut page_buf = vec![0u8; 65536 + 256];
    for len in [16384, 16385, 65536] {
        for off in [0, 1, 31, 63] {
            check_zero_fill(&mut page_buf, GUARD + off, len, memzero_wrap, "multi-page");
        }
    }

    // Directly exercise architecture fallback kernels even on AVX2 / ZVA64 hosts.
    #[cfg(all(rimalloc_zero_asm, target_arch = "x86_64"))]
    {
        unsafe fn sse2_wrap(dst: *mut u8, n: usize) -> *mut u8 {
            // SAFETY: forwarded from `check_zero_fill`.
            unsafe { super::arch::zero::memzero_sse2(dst, n) }
        }
        assert_eq!(unsafe { sse2_wrap(ptr::null_mut(), 0) }, ptr::null_mut());
        for len in 0..=300 {
            for off in [0, 1, 5, 15, 16, 31, 63] {
                check_zero_fill(&mut buf.0, GUARD + off, len, sse2_wrap, "x86_sse2");
            }
        }
        for len in [128, 129, 255, 256, 511, 512, 513, 1024, 4096] {
            for off in 0..32 {
                check_zero_fill(&mut buf.0, GUARD + off, len, sse2_wrap, "x86_sse2");
            }
        }
    }

    #[cfg(all(rimalloc_zero_asm, target_arch = "aarch64"))]
    {
        unsafe fn gpr_large_wrap(dst: *mut u8, n: usize) -> *mut u8 {
            // SAFETY: forwarded from `check_zero_fill` (`len >= 128`).
            unsafe { super::arch::zero::memzero_gpr_large(dst, n) }
        }
        for len in [
            128, 129, 160, 192, 193, 255, 256, 257, 319, 320, 384, 511, 512, 513, 1024, 3072, 4096,
        ] {
            for off in 0..64 {
                check_zero_fill(
                    &mut buf.0,
                    GUARD + off,
                    len,
                    gpr_large_wrap,
                    "aarch64_gpr_large",
                );
            }
        }
    }
}

#[test]
fn prop_memcpy_and_memset_preserve_neighbors_across_sizes_and_alignments() {
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    let mut rng = StdRng::seed_from_u64(0xC091_0001);
    let mut src_buf = [0u8; 320];
    let mut dst_buf = [0u8; 320];

    for case in 0..64u8 {
        let len = match case % 8 {
            0 => 0,
            1 => 1,
            2 => 7,
            3 => 16,
            4 => 63,
            5 => 128,
            _ => rng.gen_range(0..=257),
        };
        let src_off = rng.gen_range(0..32);
        let dst_off = rng.gen_range(0..32);
        let fill = rng.r#gen::<u8>();
        let sentinel = fill.wrapping_add(0x55);

        for (i, b) in src_buf.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(31).wrapping_add(case);
        }
        dst_buf.fill(sentinel);

        // SAFETY: `src_off + len <= 320` and `dst_off + len <= 320`, and the
        // two stack buffers are disjoint.
        unsafe {
            super::memset_fast::<P>(dst_buf.as_mut_ptr().add(dst_off), fill, len);
        }
        assert!(dst_buf[..dst_off].iter().all(|&b| b == sentinel));
        assert!(dst_buf[dst_off..dst_off + len].iter().all(|&b| b == fill));
        assert!(dst_buf[dst_off + len..].iter().all(|&b| b == sentinel));

        // SAFETY: as above.
        unsafe {
            super::memcpy_fast(
                dst_buf.as_mut_ptr().add(dst_off),
                src_buf.as_ptr().add(src_off),
                len,
            );
        }
        assert!(dst_buf[..dst_off].iter().all(|&b| b == sentinel));
        assert_eq!(
            &dst_buf[dst_off..dst_off + len],
            &src_buf[src_off..src_off + len]
        );
        assert!(dst_buf[dst_off + len..].iter().all(|&b| b == sentinel));
    }
}

#[cfg(all(unix, rimalloc_os_process))]
#[test]
fn write_stderr_preserves_errno_even_when_write_fails() {
    // Isolate FD 2 manipulation in a subprocess so parallel unit tests in the
    // parent process never observe a closed or replaced stderr descriptor.
    const CHILD_ENV: &str = "RIMALLOC_WRITE_STDERR_ERRNO_CHILD";
    if std::env::var_os(CHILD_ENV).is_some() {
        // SAFETY: this child process runs only this single-threaded check.
        unsafe {
            assert_eq!(libc::close(2), 0);
            *super::backend::sys::errno_location() = 42;
            use super::Services as _;
            <P as Pal>::Services::write_stderr(b"errno-check");
            let after = *super::backend::sys::errno_location();
            *super::backend::sys::errno_location() = 0;
            assert_eq!(after, 42, "write_stderr clobbered thread errno");
        }
        return;
    }

    let exe = std::env::current_exe().expect("test executable path");
    let status = std::process::Command::new(exe)
        .env(CHILD_ENV, "1")
        .args([
            "--exact",
            "pal::tests::write_stderr_preserves_errno_even_when_write_fails",
            "--nocapture",
        ])
        .status()
        .expect("spawn child test");
    assert!(status.success(), "child process failed: {status}");
}

#[cfg(all(unix, rimalloc_os_process))]
#[test]
fn decommit_failure_returns_err() {
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    // Unaligned address (1 byte into a page) makes `madvise` fail with EINVAL
    // without touching any valid mapping.
    let invalid = core::ptr::NonNull::new(ptr::without_provenance_mut::<u8>(page + 1)).unwrap();
    use super::Memory as _;
    // SAFETY: testing error path of `Memory::decommit` on an invalid unaligned address.
    let res = unsafe { <P as Pal>::Memory::decommit(invalid, page) };
    assert!(res.is_err(), "unaligned decommit must fail");
}

/// A value longer than the buffer is truncated, as upstream's `environ` path
/// does, so the option parser still sees it. The variable is set in a child
/// process: changing the environment in this multi-threaded test binary would
/// race other tests reading it.
#[cfg(all(
    rimalloc_os_process,
    any(target_os = "linux", target_os = "macos", target_os = "freebsd")
))]
#[test]
fn getenv_reports_too_long_present_and_missing() {
    const MARKER: &str = "RIMALLOC_TEST_GETENV_CHILD";
    const NAME: &str = "RIMALLOC_TEST_LONG_ENV";
    const EMPTY: &str = "RIMALLOC_TEST_EMPTY_ENV";
    if std::env::var_os(MARKER).is_none() {
        let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .env(MARKER, "1")
            .env(NAME, "x".repeat(100))
            .env(EMPTY, "")
            .env_remove("RIMALLOC_TEST_UNSET_ENV")
            .args([
                "--exact",
                "pal::tests::getenv_reports_too_long_present_and_missing",
            ])
            .status()
            .expect("spawn test child");
        assert!(status.success(), "getenv child failed: {status}");
        return;
    }
    use super::Services as _;
    let mut small = [0u8; 65];
    assert_eq!(
        <P as Pal>::Services::getenv(c"rimalloc_test_long_env", &mut small),
        Err(())
    );
    assert_eq!(
        <P as Pal>::Services::getenv(c"rimalloc_test_empty_env", &mut small),
        Ok(Some(0))
    );

    let mut fits = [0u8; 100];
    assert_eq!(
        <P as Pal>::Services::getenv(c"RIMALLOC_TEST_LONG_ENV", &mut fits),
        Ok(Some(100))
    );
    assert!(fits.iter().all(|&b| b == b'x'));
    assert_eq!(
        <P as Pal>::Services::getenv(c"RIMALLOC_TEST_UNSET_ENV", &mut fits),
        Ok(None)
    );
}

#[test]
fn ready_made_pal_parts_satisfy_contract() {
    use core::ffi::c_void;
    use core::num::NonZeroUsize;
    use core::ptr::NonNull;
    use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

    use super::contract::{
        CommitMode, LargePageRequest, LockWord, Memory as _, OsAllocRequest, OsError, PageAccess,
        RawLock as _, Threads as _, Tls as _,
    };
    use super::parts::{
        CONTEXT_EXIT_SLOT, ContextTls, FixedRegion, ManualExit, SingleThreaded, SpinLock,
        ThreadContext, ThreadContextSource, WaitLock, WaitWord,
    };

    // 1. ContextTls + ManualExit + SingleThreaded
    struct SingleCtx;
    unsafe impl ThreadContextSource for SingleCtx {
        fn current() -> NonNull<ThreadContext> {
            unsafe { SingleThreaded::thread_context() }
        }
    }
    type TestTls = ContextTls<SingleCtx>;
    type TestThreads = ManualExit<SingleCtx>;
    const {
        assert!(TestTls::INIT_AS_NULL);
    }
    let tid = TestTls::thread_id().get();
    assert!(tid > 1 && (tid & PAGE_FLAG_MASK) == 0 && tid != THREADID_ABANDONED_MAPPED);
    let marker = ptr::without_provenance_mut::<u8>(0x1234_5670);
    TestTls::set::<{ ThreadSlot::THEAP_DEFAULT }>(marker);
    assert_eq!(TestTls::get::<{ ThreadSlot::THEAP_DEFAULT }>(), marker);
    let token = NonNull::new(ptr::without_provenance_mut::<c_void>(0xABCD_EF00)).unwrap();
    unsafe { TestThreads::exit_hook_arm(Some(token)) };
    assert_eq!(
        unsafe { SingleCtx::current().as_ref() }.word(CONTEXT_EXIT_SLOT),
        token.as_ptr().cast::<u8>()
    );
    unsafe { SingleCtx::current().as_ref() }.clear();
    assert!(TestTls::get::<{ ThreadSlot::THEAP_DEFAULT }>().is_null());

    // 2. SpinLock over LockWord
    type TestSpin = SpinLock<TestThreads>;
    let spin_word = LockWord::new();
    assert!(TestSpin::try_lock(&spin_word));
    assert!(!TestSpin::try_lock(&spin_word));
    unsafe { TestSpin::unlock(&spin_word) };
    TestSpin::lock(&spin_word);
    unsafe { TestSpin::unlock(&spin_word) };
    assert!(!spin_word.as_mut_ptr().is_null());

    // 3. WaitLock over LockWord + WaitWord (contended wait/wake path)
    static WAITS: AtomicUsize = AtomicUsize::new(0);
    static WAKES: AtomicUsize = AtomicUsize::new(0);
    struct YieldWait;
    unsafe impl WaitWord for YieldWait {
        fn wait(word: &AtomicU32, expected: u32) {
            WAITS.fetch_add(1, Ordering::Relaxed);
            if word.load(Ordering::Acquire) == expected {
                std::thread::yield_now();
            }
        }
        fn wake_one(_word: &AtomicU32) {
            WAKES.fetch_add(1, Ordering::Relaxed);
        }
    }
    type TestWait = WaitLock<YieldWait>;
    let wait_word = LockWord::new();
    assert!(TestWait::try_lock(&wait_word));
    assert!(!TestWait::try_lock(&wait_word));
    unsafe { TestWait::unlock(&wait_word) };

    // Contended multi-threaded increment verifies mutual exclusion and wake path.
    struct GuardedCounter {
        word: LockWord,
        value: core::cell::UnsafeCell<usize>,
    }
    // SAFETY: `value` is accessed only while holding `word` via `TestWait`.
    unsafe impl Sync for GuardedCounter {}
    let shared = std::sync::Arc::new(GuardedCounter {
        word: LockWord::new(),
        value: core::cell::UnsafeCell::new(0),
    });
    let mut handles = Vec::new();
    for _ in 0..4 {
        let shared = std::sync::Arc::clone(&shared);
        handles.push(std::thread::spawn(move || {
            for _ in 0..250 {
                TestWait::lock(&shared.word);
                unsafe { *shared.value.get() += 1 };
                unsafe { TestWait::unlock(&shared.word) };
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(unsafe { *shared.value.get() }, 1000);

    // 4. FixedRegion memory part + MemConfig builders
    const {
        assert!(!FixedRegion::OS_ALLOC_AVAILABLE);
        assert!(!FixedRegion::HAS_VIRTUAL_RESERVE);
        assert!(!FixedRegion::SUPPORTS_ALIGNED_HINT);
        assert!(FixedRegion::FOREIGN_POINTERS);
        assert!(FixedRegion::ADDRESS_BASE);
    }
    let cfg = FixedRegion::mem_config()
        .with_large_page_size(2 * 1024 * 1024)
        .with_address_range(0x1000_0000, 1 << 28)
        .with_overcommit(false)
        .with_partial_free(false)
        .with_transparent_huge_pages(false);
    assert_eq!(cfg.page_size(), 4096);
    assert_eq!(cfg.large_page_size(), 2 * 1024 * 1024);
    assert_eq!(cfg.address_base(), 0x1000_0000);
    assert!(!cfg.can_decommit());
    assert!(!cfg.has_overcommit());
    assert!(!cfg.has_partial_free());
    let req = OsAllocRequest {
        size: NonZeroUsize::new(4096).unwrap(),
        try_alignment: NonZeroUsize::new(4096).unwrap(),
        commit: CommitMode::Commit,
        hint: None,
        overcommit: false,
        large_pages: LargePageRequest::default(),
        os_tag: 0,
        numa_node: None,
    };
    assert_eq!(unsafe { FixedRegion::alloc(req) }, Err(OsError::ENOMEM));
    let dummy = NonNull::new(ptr::without_provenance_mut::<u8>(4096)).unwrap();
    assert_eq!(
        unsafe { FixedRegion::protect(dummy, 4096, PageAccess::NoAccess) },
        Err(OsError::ENOSYS)
    );
}
