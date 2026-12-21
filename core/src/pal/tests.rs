use core::ptr;

use crate::allocator::config::{PAGE_FLAG_MASK, THREADID_ABANDONED_MAPPED};
use crate::test_pal::TestPal as P;

pub(crate) fn node_mask(nodes: &[u8]) -> super::NumaNodeMask {
    let mut mask = super::NumaNodeMask::EMPTY;
    for &node in nodes {
        mask.set(node);
    }
    mask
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

fn check_zero_fill(
    buf: &mut [u8],
    start: usize,
    len: usize,
    f: unsafe fn(*mut u8, usize) -> *mut u8,
    label: &str,
) {
    assert!(start + len <= buf.len());
    buf.fill(0xa5);
    let dst = unsafe { buf.as_mut_ptr().add(start) };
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

#[test]
#[cfg(not(miri))]
fn memset_fast_zero_fills_large_ranges_at_every_alignment() {
    #[repr(C, align(64))]
    struct Buf([u8; 4096 + 256]);
    const GUARD: usize = 64;
    let mut buf = Buf([0; 4096 + 256]);

    for len in 0..=300 {
        for off in [0, 1, 5, 15, 16, 31, 32, 63] {
            check_zero_fill(&mut buf.0, GUARD + off, len, memzero_wrap, "memzero_fast");
        }
    }

    unsafe fn memset_zero(dst: *mut u8, n: usize) -> *mut u8 {
        unsafe { super::memset_fast::<P>(dst, 0, n) };
        dst
    }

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

    let mut page_buf = std::vec![0u8; 65536 + 256];
    for len in [16384, 16385, 65536] {
        for off in [0, 1, 31, 63] {
            check_zero_fill(&mut page_buf, GUARD + off, len, memzero_wrap, "multi-page");
        }
    }

    #[cfg(all(rimalloc_zero_asm, target_arch = "x86_64"))]
    {
        unsafe fn sse2_wrap(dst: *mut u8, n: usize) -> *mut u8 {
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
            3 => 15,
            4 => 16,
            5 => 31,
            6 => 64,
            _ => rng.gen_range(65..=220),
        };
        let src_off = rng.gen_range(0..=32);
        let dst_off = rng.gen_range(0..=32);
        let sentinel = 0xD0u8.wrapping_add(case);
        let fill_byte = 0x20u8.wrapping_add(case);

        dst_buf.fill(sentinel);
        unsafe {
            super::memset_fast::<P>(dst_buf.as_mut_ptr().add(dst_off), fill_byte, len);
        }
        assert!(dst_buf[..dst_off].iter().all(|&b| b == sentinel));
        assert!(
            dst_buf[dst_off..dst_off + len]
                .iter()
                .all(|&b| b == fill_byte)
        );
        assert!(dst_buf[dst_off + len..].iter().all(|&b| b == sentinel));

        for (i, b) in src_buf.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(17).wrapping_add(case);
        }
        dst_buf.fill(sentinel);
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

#[test]
fn ready_made_pal_parts_satisfy_contract() {
    use core::ffi::c_void;
    use core::num::NonZeroUsize;
    use core::ptr::NonNull;
    use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

    use super::contract::{
        CommitMode, LargePageRequest, LockWord, Memory as _, OsAllocRequest, OsError, PageAccess,
        RawLock as _, ThreadSlot, Threads as _, Tls as _,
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

    struct GuardedCounter {
        word: LockWord,
        value: core::cell::UnsafeCell<usize>,
    }
    unsafe impl Sync for GuardedCounter {}
    let shared = std::sync::Arc::new(GuardedCounter {
        word: LockWord::new(),
        value: core::cell::UnsafeCell::new(0),
    });
    let mut handles = std::vec::Vec::new();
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
    type DefaultFixed = FixedRegion;
    type BasedFixed = FixedRegion<0x1000_0000, 28>;
    const {
        assert!(!DefaultFixed::OS_ALLOC_AVAILABLE);
        assert!(!DefaultFixed::HAS_VIRTUAL_RESERVE);
        assert!(!DefaultFixed::SUPPORTS_ALIGNED_HINT);
        assert!(DefaultFixed::FOREIGN_POINTERS);
        assert!(!DefaultFixed::ADDRESS_BASE);
        assert!(BasedFixed::ADDRESS_BASE);
    }
    let cfg = BasedFixed::mem_config()
        .with_large_page_size(2 * 1024 * 1024)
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
    assert_eq!(unsafe { DefaultFixed::alloc(req) }, Err(OsError::ENOMEM));
    let dummy = NonNull::new(ptr::without_provenance_mut::<u8>(4096)).unwrap();
    assert_eq!(
        unsafe { DefaultFixed::protect(dummy, 4096, PageAccess::NoAccess) },
        Err(OsError::ENOSYS)
    );
}
