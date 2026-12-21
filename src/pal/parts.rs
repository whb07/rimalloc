//! Ready-made composable PAL parts shipped with the allocator core.
//!
//! Embedders and built-in OS backends compose these building blocks into a
//! [`Pal`](super::contract::Pal) implementation instead of re-implementing
//! locks, context-backed TLS, or fixed-region memory stubs.

#[cfg(any(
    test,
    miri,
    rimalloc_pal = "hooks",
    target_os = "none",
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd",
))]
use core::marker::PhantomData;
#[cfg(any(
    test,
    miri,
    rimalloc_pal = "hooks",
    target_os = "none",
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd",
))]
use core::sync::atomic::Ordering;

#[cfg(any(test, rimalloc_pal = "hooks", target_os = "none"))]
use core::cell::Cell;
#[cfg(any(test, rimalloc_pal = "hooks", target_os = "none"))]
use core::ffi::c_void;
#[cfg(any(test, rimalloc_pal = "hooks", target_os = "none"))]
use core::num::NonZeroUsize;
#[cfg(any(test, rimalloc_pal = "hooks", target_os = "none"))]
use core::ptr::{self, NonNull};
#[cfg(any(
    test,
    all(
        not(miri),
        any(target_os = "linux", target_os = "android", target_os = "freebsd")
    )
))]
use core::sync::atomic::AtomicU32;

#[cfg(any(test, miri, rimalloc_pal = "hooks", target_os = "none"))]
use super::contract::Threads;
#[cfg(test)]
use super::contract::{
    CommitOutcome, DecommitOutcome, MemConfig, Memory, OsAlloc, OsAllocRequest, OsError, PageAccess,
};
#[cfg(any(
    test,
    miri,
    rimalloc_pal = "hooks",
    target_os = "none",
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd",
))]
use super::contract::{LockWord, RawLock};
#[cfg(any(test, rimalloc_pal = "hooks", target_os = "none"))]
use super::contract::{ThreadSlot, Tls};

// ---------------------------------------------------------------------------
// Context-backed TLS & manual thread exit (`ContextTls<C>`, `ManualExit<C, Y>`)
// ---------------------------------------------------------------------------

#[cfg(any(test, rimalloc_pal = "hooks", target_os = "none"))]
const CONTEXT_WORDS: usize = 8;

/// Slot inside [`ThreadContext`] storing the armed exit token for manual thread
/// teardown (`ManualExit`).
#[cfg(any(test, rimalloc_pal = "hooks", target_os = "none"))]
pub(crate) const CONTEXT_EXIT_SLOT: usize = ThreadSlot::COUNT;

#[cfg(any(test, rimalloc_pal = "hooks", target_os = "none"))]
const _: () = assert!(CONTEXT_EXIT_SLOT < CONTEXT_WORDS);

/// Cache-line-aligned per-thread allocator state for embedders without OS TLS.
///
/// All-zero is the valid initial state, matching [`ThreadContext::new`] and
/// zeroed static storage. Its address doubles as the thread ID under
/// [`ContextTls`], so a context must not move while its thread can allocate.
#[cfg(any(test, rimalloc_pal = "hooks", target_os = "none"))]
#[repr(C, align(64))]
pub struct ThreadContext {
    words: [Cell<*mut u8>; CONTEXT_WORDS],
}

// SAFETY: the allocator accesses a context only on the thread whose
// `ThreadContextSource::current` returns it.
#[cfg(any(test, rimalloc_pal = "hooks", target_os = "none"))]
unsafe impl Sync for ThreadContext {}

// SAFETY: the words are raw addresses touched only from the owning thread.
#[cfg(any(test, rimalloc_pal = "hooks", target_os = "none"))]
unsafe impl Send for ThreadContext {}

#[cfg(any(test, rimalloc_pal = "hooks", target_os = "none"))]
impl ThreadContext {
    /// A zero-initialized context for a thread that has not allocated yet.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            words: [const { Cell::new(ptr::null_mut()) }; CONTEXT_WORDS],
        }
    }

    #[inline(always)]
    pub(crate) fn word(&self, index: usize) -> *mut u8 {
        self.words[index].get()
    }

    #[inline(always)]
    pub(crate) fn set_word(&self, index: usize, value: *mut u8) {
        self.words[index].set(value);
    }

    #[inline(always)]
    pub(crate) fn clear(&self) {
        for cell in &self.words {
            cell.set(ptr::null_mut());
        }
    }
}

#[cfg(any(test, rimalloc_pal = "hooks", target_os = "none"))]
impl Default for ThreadContext {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(any(test, rimalloc_pal = "hooks", target_os = "none"))]
impl core::fmt::Debug for ThreadContext {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ThreadContext").finish_non_exhaustive()
    }
}

/// The thread context of a system with exactly one thread of execution.
#[cfg(any(test, rimalloc_pal = "hooks", target_os = "none"))]
#[derive(Debug)]
pub struct SingleThreaded;

#[cfg(any(test, rimalloc_pal = "hooks", target_os = "none"))]
impl SingleThreaded {
    /// Returns the sole static [`ThreadContext`].
    ///
    /// # Safety
    /// Only one thread of execution may ever call the allocator, and nothing
    /// that can interrupt it may call non-atomic entry points on this context.
    #[must_use]
    pub unsafe fn thread_context() -> NonNull<ThreadContext> {
        static CONTEXT: ThreadContext = ThreadContext::new();
        NonNull::from(&CONTEXT)
    }
}

/// Supplies the calling thread's [`ThreadContext`] to [`ContextTls`] and
/// [`ManualExit`].
///
/// # Safety
/// `current()` must return a pointer to a live, fixed-address [`ThreadContext`]
/// exclusive to the calling thread for its lifetime, initialized to all zeros
/// before first use, without allocating, locking, or unwinding.
#[cfg(any(test, rimalloc_pal = "hooks", target_os = "none"))]
pub unsafe trait ThreadContextSource: 'static {
    fn current() -> NonNull<ThreadContext>;
}

/// Ready-made [`Tls`] part backed by an embedder-supplied [`ThreadContext`].
#[cfg(any(test, rimalloc_pal = "hooks", target_os = "none"))]
pub struct ContextTls<C>(PhantomData<C>);

// SAFETY: `C::current()` upholds context exclusivity, fixed 64-byte alignment
// (so `addr > 1` with low 6 bits clear, never 4), and zero-allocation access.
#[cfg(any(test, rimalloc_pal = "hooks", target_os = "none"))]
unsafe impl<C: ThreadContextSource> Tls for ContextTls<C> {
    const INIT_AS_NULL: bool = true;

    #[inline(always)]
    fn get<const SLOT: usize>() -> *mut u8 {
        // SAFETY: `C::current()` returns the calling thread's live context.
        unsafe { C::current().as_ref() }.word(SLOT)
    }

    #[inline(always)]
    fn set<const SLOT: usize>(value: *mut u8) {
        // SAFETY: `C::current()` returns the calling thread's live context.
        unsafe { C::current().as_ref() }.set_word(SLOT, value);
    }

    #[inline(always)]
    fn thread_id() -> NonZeroUsize {
        // SAFETY: `ThreadContext` is 64-byte aligned and non-null.
        unsafe { NonZeroUsize::new_unchecked(C::current().as_ptr().addr()) }
    }
}

/// Yield strategy for [`ManualExit`].
#[cfg(any(test, rimalloc_pal = "hooks", target_os = "none"))]
pub trait ThreadYield: 'static {
    fn yield_now();
}

/// Default spin-loop yield strategy for [`ManualExit`].
#[cfg(any(test, rimalloc_pal = "hooks", target_os = "none"))]
pub struct SpinYield;

#[cfg(any(test, rimalloc_pal = "hooks", target_os = "none"))]
impl ThreadYield for SpinYield {
    #[inline(always)]
    fn yield_now() {
        core::hint::spin_loop();
    }
}

/// Ready-made [`Threads`] part for embedders that invoke `thread_exit`
/// explicitly on thread teardown.
#[cfg(any(test, rimalloc_pal = "hooks", target_os = "none"))]
pub struct ManualExit<C, Y = SpinYield>(PhantomData<(C, Y)>);

// SAFETY: stores the armed teardown token in `ThreadContext` without
// allocating or unwinding; embedder upholds calling `thread_exit` on teardown.
#[cfg(any(test, rimalloc_pal = "hooks", target_os = "none"))]
unsafe impl<C: ThreadContextSource, Y: ThreadYield> Threads for ManualExit<C, Y> {
    unsafe fn exit_hook_install(_on_exit: unsafe extern "C" fn(*mut c_void)) {}

    unsafe fn exit_hook_arm(token: Option<NonNull<c_void>>) {
        let ptr = token.map_or(ptr::null_mut(), |p| p.as_ptr().cast::<u8>());
        // SAFETY: `C::current()` returns the calling thread's live context.
        unsafe { C::current().as_ref() }.set_word(CONTEXT_EXIT_SLOT, ptr);
    }

    #[inline(always)]
    fn yield_now() {
        Y::yield_now();
    }
}

// ---------------------------------------------------------------------------
// Locks (`SpinLock<T>`, `WaitWord`, `WaitLock<W>`)
// ---------------------------------------------------------------------------

/// Ready-made test-and-test-and-set spinlock over [`LockWord`], yielding via
/// `T::yield_now()` while contended.
#[cfg(any(test, miri, rimalloc_pal = "hooks", target_os = "none"))]
pub struct SpinLock<T>(PhantomData<T>);

// SAFETY: `word` holds `1` exclusively while locked; only atomic operations
// and `T::yield_now()` run, preserving `errno` and never allocating.
#[cfg(any(test, miri, rimalloc_pal = "hooks", target_os = "none"))]
unsafe impl<T: Threads> RawLock for SpinLock<T> {
    #[inline]
    fn lock(word: &LockWord) {
        // SAFETY: `SpinLock` accesses `word` exclusively as `AtomicU32`.
        let atomic = unsafe { word.as_atomic_u32() };
        while atomic
            .compare_exchange_weak(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            while atomic.load(Ordering::Relaxed) != 0 {
                T::yield_now();
            }
        }
    }

    #[inline]
    fn try_lock(word: &LockWord) -> bool {
        // SAFETY: `SpinLock` accesses `word` exclusively as `AtomicU32`.
        let atomic = unsafe { word.as_atomic_u32() };
        atomic.load(Ordering::Relaxed) == 0
            && atomic
                .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
    }

    #[inline]
    unsafe fn unlock(word: &LockWord) {
        // SAFETY: `SpinLock` accesses `word` exclusively as `AtomicU32`.
        unsafe { word.as_atomic_u32() }.store(0, Ordering::Release);
    }
}

/// Platform wait-on-address primitive backing [`WaitLock`] (Linux `futex`,
/// FreeBSD `_umtx_op`, `libc-rust` `pal::wait`).
///
/// # Safety
/// - `wait(word, expected)` must return immediately if `*word != expected` and
///   otherwise sleep until woken (spurious wakeups are permitted).
/// - `wake_one(word)` must wake at least one thread sleeping on `word`, if any.
/// - Neither method may allocate, unwind, or modify `errno` / `LastError`.
#[cfg(any(
    test,
    all(
        not(miri),
        any(target_os = "linux", target_os = "android", target_os = "freebsd")
    )
))]
pub unsafe trait WaitWord: 'static {
    fn wait(word: &AtomicU32, expected: u32);
    fn wake_one(word: &AtomicU32);
}

/// Three-state blocking mutex over [`LockWord`] and [`WaitWord`].
///
/// State word: `0` unlocked, `1` locked with no waiter, `2` locked with a
/// possible waiter. Uncontended lock/unlock are one atomic RMW each and never
/// enter the kernel.
#[cfg(any(
    test,
    all(
        not(miri),
        any(target_os = "linux", target_os = "android", target_os = "freebsd")
    )
))]
pub struct WaitLock<W>(PhantomData<W>);

#[cfg(any(
    test,
    all(
        not(miri),
        any(target_os = "linux", target_os = "android", target_os = "freebsd")
    )
))]
impl<W: WaitWord> WaitLock<W> {
    const UNLOCKED: u32 = 0;
    const LOCKED: u32 = 1;
    const CONTENDED: u32 = 2;
    const SPIN_ROUNDS: u32 = 100;

    #[cold]
    fn lock_contended(atomic: &AtomicU32) {
        let mut state = atomic.load(Ordering::Relaxed);
        let mut spins = 0;
        while state == Self::LOCKED && spins < Self::SPIN_ROUNDS {
            core::hint::spin_loop();
            state = atomic.load(Ordering::Relaxed);
            spins += 1;
        }
        if state == Self::UNLOCKED
            && atomic
                .compare_exchange(
                    Self::UNLOCKED,
                    Self::LOCKED,
                    Ordering::Acquire,
                    Ordering::Relaxed,
                )
                .is_ok()
        {
            return;
        }
        while atomic.swap(Self::CONTENDED, Ordering::Acquire) != Self::UNLOCKED {
            W::wait(atomic, Self::CONTENDED);
        }
    }
}

// SAFETY: a thread owns `word` from the exchange moving it off `UNLOCKED`
// until `unlock`, and `WaitWord` preserves `errno` and never allocates.
#[cfg(any(
    test,
    all(
        not(miri),
        any(target_os = "linux", target_os = "android", target_os = "freebsd")
    )
))]
unsafe impl<W: WaitWord> RawLock for WaitLock<W> {
    #[inline]
    fn lock(word: &LockWord) {
        // SAFETY: `WaitLock` accesses `word` exclusively as `AtomicU32`.
        let atomic = unsafe { word.as_atomic_u32() };
        if atomic
            .compare_exchange(
                Self::UNLOCKED,
                Self::LOCKED,
                Ordering::Acquire,
                Ordering::Relaxed,
            )
            .is_err()
        {
            Self::lock_contended(atomic);
        }
    }

    #[inline]
    fn try_lock(word: &LockWord) -> bool {
        // SAFETY: `WaitLock` accesses `word` exclusively as `AtomicU32`.
        let atomic = unsafe { word.as_atomic_u32() };
        atomic
            .compare_exchange(
                Self::UNLOCKED,
                Self::LOCKED,
                Ordering::Acquire,
                Ordering::Relaxed,
            )
            .is_ok()
    }

    #[inline]
    unsafe fn unlock(word: &LockWord) {
        // SAFETY: `WaitLock` accesses `word` exclusively as `AtomicU32`.
        let atomic = unsafe { word.as_atomic_u32() };
        if atomic.swap(Self::UNLOCKED, Ordering::Release) == Self::CONTENDED {
            W::wake_one(atomic);
        }
    }
}

// ---------------------------------------------------------------------------
// Fixed-region memory part (`FixedRegion`)
// ---------------------------------------------------------------------------

/// Ready-made [`Memory`] part for fixed-region embedders that donate all RAM
/// up front via `add_region` and have no OS page allocator.
#[cfg(test)]
pub struct FixedRegion;

// SAFETY: refuses `alloc` (`OS_ALLOC_AVAILABLE = false`) and `protect`
// (`ENOSYS`) truthfully without allocating, mutating `errno`, or unwinding.
#[cfg(test)]
unsafe impl Memory for FixedRegion {
    const OS_ALLOC_AVAILABLE: bool = false;
    const HAS_VIRTUAL_RESERVE: bool = false;
    const SUPPORTS_ALIGNED_HINT: bool = false;
    const FOREIGN_POINTERS: bool = true;
    const ADDRESS_BASE: bool = true;
    const ARENA_RESERVE_BYTES_BY_DEFAULT: usize = 2 * 1024 * 1024;

    fn mem_config() -> MemConfig {
        MemConfig::new(4096, 4096, crate::allocator::config::MAX_VA_BITS)
            .with_min_arena_size(2 * 1024 * 1024)
    }

    unsafe fn alloc(_req: OsAllocRequest) -> Result<OsAlloc, OsError> {
        Err(OsError::ENOMEM)
    }

    unsafe fn free(_addr: NonNull<u8>, _size: usize) -> Result<(), OsError> {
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
