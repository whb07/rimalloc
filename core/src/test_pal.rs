//! Pure-`std` test platform composed from shipped core parts (`ContextTls`,
//! `SpinLock`) and [`TestThreads`] over `std::alloc::alloc_zeroed`.
//!
//! Used exclusively by `rimalloc-core`'s own `#[cfg(test)]` unit tests (zero
//! `libc` dependency; runs identically on Linux, macOS, Windows, and Miri).

use core::alloc::Layout;
use core::cell::{Cell, RefCell};
use core::ffi::CStr;
use core::marker::PhantomData;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicUsize, Ordering};
use std::boxed::Box;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::Write;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;
use std::vec::Vec;

use crate::pal::contract::{
    CommitOutcome, DecommitOutcome, HugePageOps, MemConfig, Memory, MemorySource, OptionDefaults,
    OsAlloc, OsAllocRequest, OsError, PageAccess, Pal, Services, Threads,
};
use crate::pal::parts::{ContextTls, SpinLock, ThreadContext, ThreadContextSource};

const PAGE_SIZE: usize = 4096;

static EXIT_HOOK: OnceLock<unsafe extern "C" fn(*mut core::ffi::c_void)> = OnceLock::new();

struct ThreadCtxGuard {
    ctx: NonNull<ThreadContext>,
}

impl Drop for ThreadCtxGuard {
    fn drop(&mut self) {
        // `CURRENT_CTX` and `EXIT_TOKEN` are `const`-initialized `!needs_drop`
        // TLS cells, so they remain valid while the installed exit hook reads
        // and clears thread slots for whichever `Pal` bound this process.
        let token = EXIT_TOKEN.with(|cell| cell.replace(ptr::null_mut()));
        if !token.is_null()
            && let Some(&cb) = EXIT_HOOK.get()
        {
            // SAFETY: `token` was armed via `exit_hook_arm` for the bound `Pal`.
            unsafe { cb(token) };
        }
        CURRENT_CTX.with(|cell| cell.set(ptr::null_mut()));
        // SAFETY: `self.ctx` was created by `Box::into_raw` below and is freed once.
        unsafe { drop(Box::from_raw(self.ctx.as_ptr())) };
    }
}

std::thread_local! {
    static CURRENT_CTX: Cell<*mut ThreadContext> = const { Cell::new(ptr::null_mut()) };
    static EXIT_TOKEN: Cell<*mut core::ffi::c_void> = const { Cell::new(ptr::null_mut()) };
    static CTX_GUARD: RefCell<Option<ThreadCtxGuard>> = const { RefCell::new(None) };
}

pub(crate) struct TestCtx;

// SAFETY: allocates a fixed-address 64-byte-aligned `ThreadContext` per live
// thread and tears down allocator state in `ThreadCtxGuard::drop` before
// freeing the context.
unsafe impl ThreadContextSource for TestCtx {
    fn current() -> NonNull<ThreadContext> {
        let ptr = CURRENT_CTX.with(Cell::get);
        if let Some(nn) = NonNull::new(ptr) {
            return nn;
        }
        let raw = Box::into_raw(Box::new(ThreadContext::new()));
        // SAFETY: `Box::into_raw` is non-null.
        let ctx = unsafe { NonNull::new_unchecked(raw) };
        CURRENT_CTX.with(|cell| cell.set(raw));
        let _ = CTX_GUARD.try_with(|slot| {
            *slot.borrow_mut() = Some(ThreadCtxGuard { ctx });
        });
        ctx
    }
}

pub(crate) struct TestThreads;

// SAFETY: `exit_hook_install` / `exit_hook_arm` dispatch through
// `ThreadCtxGuard::drop` for the bound `Pal`, and `std::thread::yield_now`
// neither allocates nor unwinds.
unsafe impl Threads for TestThreads {
    unsafe fn exit_hook_install(cb: unsafe extern "C" fn(*mut core::ffi::c_void)) {
        let _ = EXIT_HOOK.set(cb);
    }

    unsafe fn exit_hook_arm(token: Option<NonNull<core::ffi::c_void>>) {
        if token.is_some() {
            let _ = TestCtx::current();
        }
        EXIT_TOKEN.with(|cell| cell.set(token.map_or(ptr::null_mut(), NonNull::as_ptr)));
    }

    #[inline]
    fn yield_now() {
        std::thread::yield_now();
    }
}

static LIVE: Mutex<Vec<(usize, Layout)>> = Mutex::new(Vec::new());

/// The large page size [`StdMemory`] reports.
pub(crate) const LARGE_PAGE_SIZE: usize = 2 << 20;

/// Number of [`HugePageOps::enable`] calls [`StdMemory`] has received.
pub(crate) static THP_ENABLE_CALLS: AtomicUsize = AtomicUsize::new(0);

/// Number of mappings [`StdMemory`] was asked to back with huge pages.
pub(crate) static THP_MAPPINGS: AtomicUsize = AtomicUsize::new(0);

fn count_thp_enable(_addr: NonNull<u8>, size: usize) {
    assert!(size > 0, "huge pages are requested for a real range");
    THP_ENABLE_CALLS.fetch_add(1, Ordering::Relaxed);
}

pub(crate) struct StdMemory;

// SAFETY: `std::alloc::alloc_zeroed` allocations are exclusively owned,
// page-aligned, zeroed, and tracked until `free` releases them.
unsafe impl Memory for StdMemory {
    const SOURCE: MemorySource = MemorySource::Committed;
    const FOREIGN_POINTERS: bool = false;
    const ADDRESS_BASE: bool = false;
    const OPTION_DEFAULTS: OptionDefaults = OptionDefaults::DEFAULT
        .with_arena_reserve(64 * 1024 * 1024)
        .with_page_map_commit(true);
    // Transparent huge pages and a large page size are claimed so that the
    // core's huge-page policy (arming, purge sizing, the guarded exclusion) is
    // tested on every host and not only where the host happens to have them.
    // `alloc` and `enable` only count what they are asked and `collapse` does
    // nothing.
    const TRANSPARENT_HUGE_PAGES: Option<HugePageOps> = Some(HugePageOps {
        enable: count_thp_enable,
        collapse: |_, _| {},
    });

    fn mem_config() -> MemConfig {
        MemConfig::new(PAGE_SIZE, PAGE_SIZE, crate::allocator::config::MAX_VA_BITS)
            .with_can_decommit(true)
            .with_large_page_size(LARGE_PAGE_SIZE)
            .with_transparent_huge_pages(true)
    }

    unsafe fn alloc(req: OsAllocRequest) -> Result<OsAlloc, OsError> {
        if req.large_pages.transparent_huge_pages {
            assert!(
                crate::allocator::arena::thp_armed(),
                "a mapping asks for huge pages before the allocator uses them"
            );
            THP_MAPPINGS.fetch_add(1, Ordering::Relaxed);
        }
        let align = req.try_alignment.get().max(PAGE_SIZE);
        let layout = Layout::from_size_align(req.size.get(), align).map_err(|_| OsError::ENOMEM)?;
        // SAFETY: `req.size` is nonzero.
        let ptr =
            NonNull::new(unsafe { std::alloc::alloc_zeroed(layout) }).ok_or(OsError::ENOMEM)?;
        LIVE.lock().unwrap().push((ptr.as_ptr().addr(), layout));
        Ok(OsAlloc {
            ptr,
            is_large: false,
            is_zero: true,
        })
    }

    unsafe fn free(addr: NonNull<u8>, size: usize) -> Result<(), OsError> {
        let layout = {
            let mut live = LIVE.lock().unwrap();
            let index = live
                .iter()
                .position(|&(base, _)| base == addr.as_ptr().addr())
                .expect("the allocator frees an allocation whole, from its base");
            live.swap_remove(index).1
        };
        assert_eq!(
            layout.size(),
            size,
            "the allocator frees an allocation whole"
        );
        // SAFETY: `addr` was returned by `alloc` for `layout` and removed from `LIVE`.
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
        Ok(())
    }
}

pub(crate) struct StdServices;

// SAFETY: standard-library abort, monotonic clock, stderr, and env access
// without allocating from `rimalloc-core` (tests use the system global allocator).
unsafe impl Services for StdServices {
    // Tests close and reopen the fork gate without forking.
    const HAS_FORK: bool = true;

    fn abort() -> ! {
        std::process::abort()
    }

    fn clock_now_ms() -> Option<u64> {
        static START: OnceLock<Instant> = OnceLock::new();
        let elapsed = START.get_or_init(Instant::now).elapsed().as_millis();
        Some(elapsed.min(u128::from(u64::MAX)) as u64)
    }

    fn random_buf(buf: &mut [u8]) -> bool {
        let mut offset = 0usize;
        while offset < buf.len() {
            let mut hasher = RandomState::new().build_hasher();
            hasher.write_usize(offset);
            let bytes = hasher.finish().to_ne_bytes();
            let take = (buf.len() - offset).min(bytes.len());
            buf[offset..offset + take].copy_from_slice(&bytes[..take]);
            offset += take;
        }
        true
    }

    fn write_stderr(msg: &[u8]) {
        let _ = std::io::stderr().write_all(msg);
    }

    fn getenv(name: &CStr, result: &mut [u8]) -> Result<Option<usize>, ()> {
        let Some((_, val)) = std::env::vars_os()
            .find(|(key, _)| key.as_encoded_bytes().eq_ignore_ascii_case(name.to_bytes()))
        else {
            return Ok(None);
        };
        let bytes = val.as_encoded_bytes();
        result
            .get_mut(..bytes.len())
            .ok_or(())?
            .copy_from_slice(bytes);
        Ok(Some(bytes.len()))
    }
}

/// The test platform with another memory part or zero-fill kernel, for the
/// tests of what depends on them. Each choice is a `Pal` type of its own.
pub(crate) struct TestPalWith<M = StdMemory, const SIMD: bool = false>(PhantomData<M>);

pub(crate) type TestPal = TestPalWith;

// SAFETY: composes shipped core parts (`ContextTls`, `SpinLock`) with
// `TestThreads`, `M`, and `StdServices`.
unsafe impl<M: Memory + 'static, const SIMD: bool> Pal for TestPalWith<M, SIMD> {
    type Tls = ContextTls<TestCtx>;
    type Memory = M;
    type Lock = SpinLock<TestThreads>;
    type Threads = TestThreads;
    type Services = StdServices;
    const SIMD_ZERO: bool = SIMD;
}
