//! Ready-made composable PAL parts shipped with the allocator core.
//!
//! Embedders and built-in OS backends compose these building blocks into a
//! [`Pal`](super::contract::Pal) implementation instead of re-implementing
//! locks, context-backed TLS, or fixed-region memory stubs.

use core::cell::Cell;
use core::ffi::c_void;
use core::fmt;
use core::marker::PhantomData;
use core::num::NonZeroUsize;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicU32, Ordering};

use super::contract::{
    CommitOutcome, DecommitOutcome, LockWord, MemConfig, Memory, OsAlloc, OsAllocRequest, OsError,
    PageAccess, RawLock, ThreadSlot, Threads, Tls,
};

// ---------------------------------------------------------------------------
// Context-backed TLS & manual thread exit (`ContextTls<C>`, `ManualExit<Y>`)
// ---------------------------------------------------------------------------

const CONTEXT_WORDS: usize = 8;

const _: () = assert!(ThreadSlot::COUNT <= CONTEXT_WORDS);

/// Cache-line-aligned per-thread allocator state for embedders without OS TLS.
///
/// All-zero is the valid initial state, matching [`ThreadContext::new`] and
/// zeroed static storage. Its address doubles as the thread ID under
/// [`ContextTls`], so a context must not move while its thread can allocate.
#[repr(C, align(64))]
pub struct ThreadContext {
    words: [Cell<*mut u8>; CONTEXT_WORDS],
}

// SAFETY: the allocator accesses a context only on the thread whose
// `ThreadContextSource::current` returns it.
unsafe impl Sync for ThreadContext {}

// SAFETY: the words are raw addresses touched only from the owning thread.
unsafe impl Send for ThreadContext {}

impl ThreadContext {
    /// A zero-initialized context for a thread that has not allocated yet.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            words: [const { Cell::new(ptr::null_mut()) }; CONTEXT_WORDS],
        }
    }

    #[inline(always)]
    fn word(&self, index: usize) -> *mut u8 {
        self.words[index].get()
    }

    #[inline(always)]
    fn set_word(&self, index: usize, value: *mut u8) {
        self.words[index].set(value);
    }
}

impl Default for ThreadContext {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for ThreadContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ThreadContext").finish_non_exhaustive()
    }
}

/// The thread context of a system with exactly one thread of execution.
#[derive(Debug)]
pub struct SingleThreaded;

impl SingleThreaded {
    /// Returns the sole static [`ThreadContext`].
    ///
    /// # Safety
    /// Only one thread of execution may ever call the allocator, and nothing
    /// that can interrupt it may call any allocator entry point (including
    /// `try_alloc_atomic` / `try_free_atomic`) on this context while another
    /// allocator call is in progress.
    #[must_use]
    pub unsafe fn thread_context() -> NonNull<ThreadContext> {
        static CONTEXT: ThreadContext = ThreadContext::new();
        NonNull::from(&CONTEXT)
    }
}

/// Supplies the calling thread's [`ThreadContext`] to [`ContextTls`].
///
/// # Safety
/// `current()` must return a pointer to a live, fixed-address [`ThreadContext`]
/// exclusive to the calling thread for its lifetime, initialized to all zeros
/// before first use, without allocating, locking, or unwinding.
pub unsafe trait ThreadContextSource: 'static {
    /// Returns the calling thread's live [`ThreadContext`].
    fn current() -> NonNull<ThreadContext>;
}

/// Ready-made [`Tls`] part backed by an embedder-supplied [`ThreadContext`].
pub struct ContextTls<C>(PhantomData<C>);

impl<C> fmt::Debug for ContextTls<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ContextTls").finish()
    }
}

// SAFETY: `C::current()` upholds context exclusivity, fixed 64-byte alignment
// (so `addr > 1` with low 6 bits clear, never 4), and zero-allocation access.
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
pub trait ThreadYield: 'static {
    /// Hints the CPU or scheduler to let another thread make progress.
    fn yield_now();
}

/// Default spin-loop yield strategy for [`ManualExit`].
#[derive(Debug)]
pub struct SpinYield;

impl ThreadYield for SpinYield {
    #[inline(always)]
    fn yield_now() {
        core::hint::spin_loop();
    }
}

/// Ready-made [`Threads`] part for embedders that invoke
/// [`Allocator::thread_exit`](crate::Allocator::thread_exit) explicitly on
/// thread teardown.
pub struct ManualExit<Y = SpinYield>(PhantomData<Y>);

impl<Y> fmt::Debug for ManualExit<Y> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ManualExit").finish()
    }
}

// SAFETY: `exit_hook_install` and `exit_hook_arm` are no-ops that neither
// allocate nor unwind; `Allocator::thread_exit` resolves the thread heap from
// TLS directly when the embedder calls it on teardown.
unsafe impl<Y: ThreadYield> Threads for ManualExit<Y> {
    unsafe fn exit_hook_install(_on_exit: unsafe extern "C" fn(*mut c_void)) {}

    unsafe fn exit_hook_arm(_token: Option<NonNull<c_void>>) {}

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
pub struct SpinLock<T>(PhantomData<T>);

impl<T> fmt::Debug for SpinLock<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpinLock").finish()
    }
}

// SAFETY: `word` holds `1` exclusively while locked; only atomic operations
// and `T::yield_now()` run, preserving `errno` and never allocating.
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
/// - The comparison and going to sleep must be one atomic step with respect to
///   `wake_one`: a `wake_one(word)` that starts after `*word` changed must
///   not be missed by a `wait` that read the old value. (A futex does this in
///   the kernel; an implementation built from "load, compare, park" needs a
///   lock that `wake_one` also takes, or it loses wakeups and [`WaitLock`]
///   hangs.)
/// - `wake_one(word)` must wake at least one thread sleeping on `word`, if any.
/// - Neither method may allocate, unwind, or modify `errno` / `LastError`.
pub unsafe trait WaitWord: 'static {
    /// Sleeps while `*word == expected` (spurious wakeups are allowed).
    fn wait(word: &AtomicU32, expected: u32);
    /// Wakes at least one waiter sleeping on `word`, if any.
    fn wake_one(word: &AtomicU32);
}

/// Three-state blocking mutex over [`LockWord`] and [`WaitWord`].
///
/// State word: `0` unlocked, `1` locked with no waiter, `2` locked with a
/// possible waiter. Uncontended lock/unlock are one atomic RMW each and never
/// enter the kernel.
pub struct WaitLock<W>(PhantomData<W>);

impl<W> fmt::Debug for WaitLock<W> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WaitLock").finish()
    }
}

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
/// up front via [`Allocator::add_region`](crate::Allocator::add_region) and
/// have no OS page allocator.
///
/// The optional const parameters configure the addressable base, virtual
/// address width (smaller `VA_BITS` shrinks the top-level page map carved from
/// the first donated region), and minimum arena size.
///
/// Donated memory is never protected, decommitted or released. The `secure`
/// feature therefore keeps its encoded free lists and padding checks but
/// places no guard pages, and `guarded` sampling is off: a sampled block
/// could not be given its guard page.
#[derive(Debug)]
pub struct FixedRegion<
    const ADDRESS_BASE: usize = 0,
    const VA_BITS: usize = { crate::allocator::config::MAX_VA_BITS },
    const MIN_ARENA_SIZE: usize = { crate::allocator::arena::ARENA_MIN_SIZE },
>;

// SAFETY: refuses `alloc` (`OS_ALLOC_AVAILABLE = false`) and `protect`
// (`ENOSYS`) truthfully without allocating, mutating `errno`, or unwinding.
unsafe impl<const ADDRESS_BASE: usize, const VA_BITS: usize, const MIN_ARENA_SIZE: usize> Memory
    for FixedRegion<ADDRESS_BASE, VA_BITS, MIN_ARENA_SIZE>
{
    const OS_ALLOC_AVAILABLE: bool = false;
    const HAS_VIRTUAL_RESERVE: bool = false;
    const SUPPORTS_ALIGNED_HINT: bool = false;
    const FOREIGN_POINTERS: bool = true;
    const ADDRESS_BASE: bool = ADDRESS_BASE != 0;
    const ARENA_RESERVE_BYTES_BY_DEFAULT: usize = 2 * 1024 * 1024;

    fn mem_config() -> MemConfig {
        const {
            assert!(
                ADDRESS_BASE.is_multiple_of(crate::allocator::config::ARENA_SLICE_SIZE),
                "FixedRegion ADDRESS_BASE must be a multiple of 64 KiB"
            );
            assert!(
                MIN_ARENA_SIZE >= 2 * crate::allocator::config::ARENA_SLICE_SIZE
                    && MIN_ARENA_SIZE.is_multiple_of(crate::allocator::config::ARENA_SLICE_SIZE),
                "FixedRegion MIN_ARENA_SIZE must be a multiple of 64 KiB and at least 128 KiB"
            );
            assert!(
                VA_BITS >= 16 && VA_BITS <= crate::allocator::config::MAX_VA_BITS,
                "FixedRegion VA_BITS must be from 16 to the architecture's maximum (47 on x86-64, otherwise 48)"
            );
        }
        MemConfig::new(4096, 4096, VA_BITS)
            .with_address_range(ADDRESS_BASE, 1usize << VA_BITS)
            .with_min_arena_size(MIN_ARENA_SIZE)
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
