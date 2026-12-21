//! Allocator synchronization primitives, fork gate, and atomic helpers.

use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::alloc_debug_assert;
use crate::pal::{LockWord, Pal, RawLock as _, Services as _, Threads as _, Tls as _};

/// Interior-mutable static cell for process-lifetime allocator singletons.
///
/// Replaces `static mut` while making raw pointer acquisition explicit and
/// keeping `Sync` sound under the allocator's synchronization protocols.
#[repr(transparent)]
pub(crate) struct SyncCell<T>(UnsafeCell<T>);

// SAFETY: callers synchronize every concurrent read/write through the
// allocator's locks, atomics, or one-time initialization gates.
unsafe impl<T> Sync for SyncCell<T> {}

impl<T> SyncCell<T> {
    #[inline(always)]
    pub(crate) const fn new(value: T) -> Self {
        Self(UnsafeCell::new(value))
    }

    #[inline(always)]
    pub(crate) const fn as_ptr(&self) -> *mut T {
        self.0.get()
    }
}

/// Immutable static wrapper for read-only sentinels containing raw pointers.
#[repr(transparent)]
pub(crate) struct SyncSentinel<T>(T);

// SAFETY: the wrapped sentinel is never mutated after compile-time
// initialization, so shared access from any thread is sound.
unsafe impl<T> Sync for SyncSentinel<T> {}

impl<T> SyncSentinel<T> {
    #[inline(always)]
    pub(crate) const fn new(value: T) -> Self {
        Self(value)
    }

    #[inline(always)]
    pub(crate) const fn as_ptr(&self) -> *mut T {
        core::ptr::from_ref(&self.0).cast_mut()
    }
}

/// The allocator's fork-safe mutex lock, backed by a fixed 8-byte [`LockWord`].
#[repr(transparent)]
#[derive(Debug)]
pub(crate) struct AllocLock {
    word: LockWord,
}

impl AllocLock {
    #[inline(always)]
    pub const fn new() -> Self {
        Self {
            word: LockWord::new(),
        }
    }

    #[inline]
    pub(crate) fn lock<P: Pal>(&self) -> AllocLockGuard<'_, P> {
        let _fork_gate = ForkGateGuard::enter::<P>();
        <P::Lock>::lock(&self.word);
        AllocLockGuard {
            lock: self,
            _fork_gate,
            _pal: PhantomData,
        }
    }

    #[inline]
    pub(crate) fn try_lock<P: Pal>(&self) -> Option<AllocLockGuard<'_, P>> {
        let _fork_gate = ForkGateGuard::try_enter::<P>()?;
        if <P::Lock>::try_lock(&self.word) {
            Some(AllocLockGuard {
                lock: self,
                _fork_gate,
                _pal: PhantomData,
            })
        } else {
            None
        }
    }
}

impl Default for AllocLock {
    fn default() -> Self {
        Self::new()
    }
}

/// RAII guard holding an [`AllocLock`] and a fork-gate entry until dropped.
///
/// `!Send + !Sync` so locks cannot be unlocked on a thread other than the one
/// that acquired them.
pub(crate) struct AllocLockGuard<'a, P: Pal> {
    lock: &'a AllocLock,
    _fork_gate: ForkGateGuard,
    _pal: PhantomData<*mut P>,
}

impl<P: Pal> Drop for AllocLockGuard<'_, P> {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: `self` holds exclusive ownership of `self.lock`. Rust drops
        // struct fields after `Drop::drop`, so `self.lock` is unlocked before
        // `_fork_gate` exits `FORK_GATE`.
        unsafe { <P::Lock>::unlock(&self.lock.word) };
    }
}

/// Fork-safe mutex protecting `T` without heap allocation.
pub(crate) struct AllocMutex<T> {
    lock: AllocLock,
    data: UnsafeCell<T>,
}

#[cfg(rimalloc_inspect)]
impl<T> AllocMutex<T> {
    pub(crate) const DATA_OFFSET: usize = core::mem::offset_of!(Self, data);
}

// SAFETY: `AllocLock` provides mutual exclusion; moving or sharing `T` across
// threads is safe whenever `T: Send`.
unsafe impl<T: Send> Send for AllocMutex<T> {}
// SAFETY: all accesses to `self.data` are serialized by `self.lock`.
unsafe impl<T: Send> Sync for AllocMutex<T> {}

impl<T> AllocMutex<T> {
    #[inline(always)]
    pub(crate) const fn new(data: T) -> Self {
        Self {
            lock: AllocLock::new(),
            data: UnsafeCell::new(data),
        }
    }

    #[inline]
    pub(crate) fn lock<P: Pal>(&self) -> AllocMutexGuard<'_, T, P> {
        let _guard = self.lock.lock::<P>();
        AllocMutexGuard {
            _guard,
            data: self.data.get(),
        }
    }

    /// Takes the lock if it is free right now.
    #[inline]
    pub(crate) fn try_lock<P: Pal>(&self) -> Option<AllocMutexGuard<'_, T, P>> {
        let _guard = self.lock.try_lock::<P>()?;
        Some(AllocMutexGuard {
            _guard,
            data: self.data.get(),
        })
    }
}

pub(crate) struct AllocMutexGuard<'a, T, P: Pal> {
    _guard: AllocLockGuard<'a, P>,
    data: *mut T,
}

impl<T, P: Pal> Deref for AllocMutexGuard<'_, T, P> {
    type Target = T;

    #[inline(always)]
    fn deref(&self) -> &T {
        // SAFETY: `_guard` provides exclusive access for `'a`.
        unsafe { &*self.data }
    }
}

impl<T, P: Pal> DerefMut for AllocMutexGuard<'_, T, P> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: `_guard` provides exclusive access for `'a`.
        unsafe { &mut *self.data }
    }
}

/// Non-blocking single-winner try-lock backed by an `AtomicBool`.
pub(crate) struct AtomicTryLock(AtomicBool);

impl AtomicTryLock {
    #[inline(always)]
    pub(crate) const fn new() -> Self {
        Self(AtomicBool::new(false))
    }

    /// Takes the lock if it is free. A held lock is seen with a load, so
    /// threads that lose write nothing to its cache line.
    #[inline]
    pub(crate) fn try_lock(&self) -> Option<AtomicTryLockGuard<'_>> {
        if self.is_locked() {
            return None;
        }
        self.0
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| AtomicTryLockGuard { lock: self })
    }

    /// Whether another thread holds the lock (a hint: it may change at once).
    #[inline]
    pub(crate) fn is_locked(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

pub(crate) struct AtomicTryLockGuard<'a> {
    lock: &'a AtomicTryLock,
}

impl Drop for AtomicTryLockGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.lock.0.store(false, Ordering::Release);
    }
}

/// One-time initialization gate that allows same-thread reentrancy without
/// deadlocking while blocking other threads until initialization finishes.
#[derive(Debug)]
pub(crate) struct ReentrantOnce {
    tid: AtomicUsize,
    lock: AllocLock,
}

impl ReentrantOnce {
    #[inline(always)]
    pub(crate) const fn new() -> Self {
        Self {
            tid: AtomicUsize::new(0),
            lock: AllocLock::new(),
        }
    }

    /// Fast-path check that initialization has finished and been published.
    #[inline(always)]
    pub(crate) fn is_done(&self) -> bool {
        self.tid.load(Ordering::Acquire) == 1
    }

    /// Runs `f` at most once across all threads. Reentrant calls on the
    /// initializing thread return immediately without blocking.
    #[inline]
    pub(crate) fn call_once<P: Pal>(&self, f: impl FnOnce()) {
        if self.is_done() {
            return;
        }
        self.call_once_slow::<P>(f);
    }

    #[cold]
    #[inline(never)]
    fn call_once_slow<P: Pal>(&self, f: impl FnOnce()) {
        let current_tid = P::Tls::thread_id().get();
        let once_tid = self.tid.load(Ordering::Acquire);
        if once_tid == 1 || once_tid == current_tid {
            return;
        }
        let guard = self.lock.lock::<P>();
        if self
            .tid
            .compare_exchange(0, current_tid, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        struct CompleteOnDrop<'a, P: Pal> {
            tid: &'a AtomicUsize,
            completed: bool,
            _guard: AllocLockGuard<'a, P>,
        }
        impl<P: Pal> Drop for CompleteOnDrop<'_, P> {
            fn drop(&mut self) {
                self.tid
                    .store(usize::from(self.completed), Ordering::Release);
            }
        }

        let mut complete = CompleteOnDrop {
            tid: &self.tid,
            completed: false,
            _guard: guard,
        };
        f();
        complete.completed = true;
    }
}

// Fork gate. Every held allocator lock holds an entry in the gate. Before
// `fork`, `fork_prepare` waits until no thread holds an allocator lock and
// closes the gate, so the child never inherits a lock owned by a thread that
// does not exist there. The forking thread may still take locks while the gate
// is closed: fork handlers run on it and allocate.
//
// Lock-free transitions whose steps the child must see all of or none of hold
// an entry too. `fork` copies memory while the other threads keep running, so
// the child can get one page from before a step and another from after it.
//
// Entering is frequent and forking is rare, so the entries are counted in
// shards, each on its own cache line, and the forking thread pays for visiting
// them all. A thread always uses the same shard, and a shard closes only at
// zero: a thread that holds an entry finds its shard open, so it can always
// take nested ones, and the thread closing the gate waits for it.
#[repr(C, align(128))]
struct ForkGateShard(AtomicUsize);

// A static cannot depend on the platform type, so its size depends on the target:
// without an OS there is nothing to fork, and one shard saves memory.
const FORK_GATE_SHARD_BITS: u32 = if cfg!(target_os = "none") { 0 } else { 6 };
static FORK_GATE: [ForkGateShard; 1 << FORK_GATE_SHARD_BITS] =
    [const { ForkGateShard(AtomicUsize::new(0)) }; 1 << FORK_GATE_SHARD_BITS];
static FORK_OWNER: AtomicUsize = AtomicUsize::new(0);
const FORK_GATE_CLOSED: usize = 1 << (usize::BITS - 1);

/// The gate shard of the thread `tid`. Thread ids are addresses a fixed stride
/// apart, which a multiplicative hash spreads evenly.
#[inline(always)]
fn fork_gate_shard(tid: usize) -> &'static AtomicUsize {
    let hash = (tid as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32;
    &FORK_GATE[(hash >> (32 - FORK_GATE_SHARD_BITS)) as usize & (FORK_GATE.len() - 1)].0
}

/// RAII scope holding one entry in the fork gate so non-lock critical sections
/// such as `PURGE_GUARD` quiesce cleanly across `fork`.
///
/// The private field means only [`Self::try_enter`] can make one: dropping a
/// guard that never entered would underflow a shard into its closed state and
/// make every later `AllocLock::lock` on it spin forever. `None` on platforms
/// without [`Services::HAS_FORK`](crate::pal::Services::HAS_FORK), which enter
/// no shard.
pub(crate) struct ForkGateGuard(Option<&'static AtomicUsize>);

impl ForkGateGuard {
    /// Enters the gate, waiting out a fork in progress on another thread.
    #[inline]
    pub(crate) fn enter<P: Pal>() -> Self {
        loop {
            if let Some(guard) = Self::try_enter::<P>() {
                return guard;
            }
            P::Threads::yield_now();
        }
    }

    #[inline]
    pub(crate) fn try_enter<P: Pal>() -> Option<Self> {
        if !P::Services::HAS_FORK {
            return Some(Self(None));
        }
        let tid = P::Tls::thread_id().get();
        let shard = fork_gate_shard(tid);
        let mut state = shard.load(Ordering::Relaxed);
        loop {
            if state & FORK_GATE_CLOSED != 0 && FORK_OWNER.load(Ordering::Acquire) != tid {
                return None;
            }
            match shard.compare_exchange_weak(
                state,
                state + 1,
                Ordering::Acquire,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(Self(Some(shard))),
                Err(current) => state = current,
            }
        }
    }
}

impl Drop for ForkGateGuard {
    #[inline]
    fn drop(&mut self) {
        let Some(shard) = self.0 else {
            return;
        };
        let prev = shard.fetch_sub(1, Ordering::Release);
        alloc_debug_assert!((prev & !FORK_GATE_CLOSED) > 0);
    }
}

/// `pthread_atfork` / Darwin zone `force_lock` prepare handler: waits until no
/// thread holds an allocator lock, then keeps other threads from taking one
/// until the fork completes.
pub(crate) extern "C" fn fork_prepare<P: Pal>() {
    let tid = P::Tls::thread_id().get();
    // Serialize concurrent `fork()` callers before publishing ownership so a
    // second forking thread cannot overwrite `FORK_OWNER` while the first holds
    // the closed gate.
    while FORK_OWNER
        .compare_exchange_weak(0, tid, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        P::Threads::yield_now();
    }
    // A thread kept out of a closed shard holds no entry, so it cannot be what
    // an entry in a later shard waits for.
    for shard in &FORK_GATE {
        while shard
            .0
            .compare_exchange_weak(0, FORK_GATE_CLOSED, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            P::Threads::yield_now();
        }
    }
}

/// `pthread_atfork` / Darwin zone `force_unlock` & `reinit_lock` handler:
/// reopens the gate and releases fork-prepare serialization.
pub(crate) extern "C" fn fork_reopen() {
    for shard in &FORK_GATE {
        shard.0.store(0, Ordering::Release);
    }
    FORK_OWNER.store(0, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;
    type P = crate::pal::ActivePal;

    #[test]
    fn atomic_try_lock_acquires_once_and_releases_on_drop() {
        let lock = AtomicTryLock::new();
        let guard = lock.try_lock().expect("first acquire succeeds");
        assert!(lock.try_lock().is_none());

        drop(guard);
        assert!(lock.try_lock().is_some());
    }

    #[test]
    fn reentrant_once_runs_once_and_permits_same_thread_reentrancy() {
        let once = ReentrantOnce::new();
        let mut runs = 0usize;
        assert!(!once.is_done());

        once.call_once::<P>(|| {
            runs += 1;
            // Same-thread reentrant call must return immediately without deadlocking.
            once.call_once::<P>(|| {
                runs += 100;
            });
        });

        assert!(once.is_done());
        assert_eq!(runs, 1);
        once.call_once::<P>(|| {
            runs += 10;
        });
        assert_eq!(runs, 1);
    }

    #[test]
    fn alloc_lock_and_mutex_acquire_and_release_on_drop() {
        let lock = AllocLock::new();
        let guard = lock.lock::<P>();
        assert!(lock.try_lock::<P>().is_none());
        drop(guard);
        let guard = lock.try_lock::<P>().expect("lock released on drop");
        drop(guard);

        let mutex = AllocMutex::new(41usize);
        {
            let mut value = mutex.lock::<P>();
            *value += 1;
        }
        assert_eq!(*mutex.lock::<P>(), 42);
    }
}
