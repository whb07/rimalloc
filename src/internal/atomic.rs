//! Allocator synchronization primitives, fork gate, and atomic helpers.

#![allow(non_camel_case_types, non_upper_case_globals)]

use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};

use crate::allocator::init::_mi_thread_id;
use crate::pal::{self, RawLock as _};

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

/// The allocator's fork-safe mutex lock, wrapping the platform `RawLock`.
#[repr(transparent)]
#[derive(Debug)]
pub struct AllocLock {
    lock: pal::Lock,
}

pub type mi_lock_t = AllocLock;

impl AllocLock {
    #[inline(always)]
    pub const fn new() -> Self {
        Self {
            lock: pal::Lock::INIT,
        }
    }

    #[inline]
    pub(crate) fn lock(&self) -> AllocLockGuard<'_> {
        while !fork_gate_try_enter() {
            crate::prim::_mi_prim_thread_yield();
        }
        self.lock.lock();
        AllocLockGuard { lock: self }
    }

    #[inline]
    pub(crate) fn try_lock(&self) -> Option<AllocLockGuard<'_>> {
        if !fork_gate_try_enter() {
            return None;
        }
        if self.lock.try_lock() {
            Some(AllocLockGuard { lock: self })
        } else {
            fork_gate_exit();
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
pub(crate) struct AllocLockGuard<'a> {
    lock: &'a AllocLock,
}

impl Drop for AllocLockGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: `self` holds exclusive ownership of `self.lock`.
        unsafe { self.lock.lock.unlock() };
        fork_gate_exit();
    }
}

/// Fork-safe mutex protecting `T` without heap allocation.
pub(crate) struct AllocMutex<T> {
    lock: AllocLock,
    data: UnsafeCell<T>,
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
    pub(crate) fn lock(&self) -> AllocMutexGuard<'_, T> {
        let _guard = self.lock.lock();
        AllocMutexGuard {
            _guard,
            data: self.data.get(),
        }
    }
}

pub(crate) struct AllocMutexGuard<'a, T> {
    _guard: AllocLockGuard<'a>,
    data: *mut T,
}

impl<T> Deref for AllocMutexGuard<'_, T> {
    type Target = T;

    #[inline(always)]
    fn deref(&self) -> &T {
        // SAFETY: `_guard` provides exclusive access for `'a`.
        unsafe { &*self.data }
    }
}

impl<T> DerefMut for AllocMutexGuard<'_, T> {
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

    #[inline]
    pub(crate) fn try_lock(&self) -> Option<AtomicTryLockGuard<'_>> {
        self.0
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| AtomicTryLockGuard { lock: self })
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
    pub(crate) fn call_once(&self, f: impl FnOnce()) {
        if self.is_done() {
            return;
        }
        self.call_once_slow(f);
    }

    #[cold]
    #[inline(never)]
    fn call_once_slow(&self, f: impl FnOnce()) {
        let current_tid = _mi_thread_id();
        let once_tid = self.tid.load(Ordering::Acquire);
        if once_tid == 1 || once_tid == current_tid {
            return;
        }
        let guard = self.lock.lock();
        if self
            .tid
            .compare_exchange(0, current_tid, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        struct CompleteOnDrop<'a> {
            tid: &'a AtomicUsize,
            _guard: AllocLockGuard<'a>,
        }
        impl Drop for CompleteOnDrop<'_> {
            fn drop(&mut self) {
                self.tid.store(1, Ordering::Release);
            }
        }

        let _complete = CompleteOnDrop {
            tid: &self.tid,
            _guard: guard,
        };
        f();
    }
}

#[inline]
unsafe fn atomic_i64<'a>(p: *mut i64) -> &'a AtomicI64 {
    unsafe { &*(p as *mut AtomicI64) }
}

#[inline]
unsafe fn atomic_i64_const<'a>(p: *const i64) -> &'a AtomicI64 {
    unsafe { &*(p as *const AtomicI64) }
}

/// # Safety
///
/// `p` must point to valid `i64` storage that is only accessed atomically.
pub unsafe fn mi_atomic_loadi64_relaxed(p: *const i64) -> i64 {
    unsafe { atomic_i64_const(p) }.load(Ordering::Relaxed)
}

/// # Safety
///
/// `p` must point to valid `i64` storage that is only accessed atomically.
pub unsafe extern "C" fn mi_atomic_addi64_relaxed(p: *mut i64, add: i64) -> i64 {
    unsafe { atomic_i64(p) }.fetch_add(add, Ordering::Relaxed)
}

/// # Safety
///
/// `p` must point to valid `i64` storage that is only accessed atomically.
pub unsafe extern "C" fn mi_atomic_maxi64_relaxed(p: *mut i64, x: i64) {
    let atomic = unsafe { atomic_i64(p) };
    if atomic.load(Ordering::Relaxed) < x {
        atomic.fetch_max(x, Ordering::Release);
    }
}

// Fork gate. Every held allocator lock holds an entry in `FORK_GATE`. Before
// `fork`, `_mi_fork_prepare` waits until no thread holds an allocator lock and
// closes the gate, so the child never inherits a lock owned by a thread that
// does not exist there. The gate closes only at zero, so a thread already
// holding a lock can always take nested ones. The forking thread may still
// take locks while the gate is closed: fork handlers run on it and allocate.
static FORK_GATE: AtomicUsize = AtomicUsize::new(0);
static FORK_OWNER: AtomicUsize = AtomicUsize::new(0);
const FORK_GATE_CLOSED: usize = 1 << (usize::BITS - 1);

#[inline]
fn fork_gate_try_enter() -> bool {
    let mut state = FORK_GATE.load(Ordering::Acquire);
    loop {
        if state & FORK_GATE_CLOSED != 0 && FORK_OWNER.load(Ordering::Acquire) != _mi_thread_id() {
            return false;
        }
        match FORK_GATE.compare_exchange_weak(
            state,
            state + 1,
            Ordering::Acquire,
            Ordering::Acquire,
        ) {
            Ok(_) => return true,
            Err(current) => state = current,
        }
    }
}

#[inline]
fn fork_gate_exit() {
    let prev = FORK_GATE.fetch_sub(1, Ordering::Release);
    crate::internal::mi_assert_internal!((prev & !FORK_GATE_CLOSED) > 0);
}

/// RAII scope holding one entry in `FORK_GATE` so non-lock critical sections
/// such as `PURGE_GUARD` quiesce cleanly across `fork`.
pub(crate) struct ForkGateGuard;

impl ForkGateGuard {
    #[inline]
    pub(crate) fn try_enter() -> Option<Self> {
        if fork_gate_try_enter() {
            Some(Self)
        } else {
            None
        }
    }
}

impl Drop for ForkGateGuard {
    #[inline]
    fn drop(&mut self) {
        fork_gate_exit();
    }
}

/// `pthread_atfork` / Darwin zone `force_lock` prepare handler: waits until no
/// thread holds an allocator lock, then keeps other threads from taking one
/// until the fork completes.
pub(crate) extern "C" fn _mi_fork_prepare() {
    let tid = _mi_thread_id();
    // Serialize concurrent `fork()` callers before publishing ownership so a
    // second forking thread cannot overwrite `FORK_OWNER` while the first holds
    // the closed gate.
    while FORK_OWNER
        .compare_exchange_weak(0, tid, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        crate::prim::_mi_prim_thread_yield();
    }
    while FORK_GATE
        .compare_exchange_weak(0, FORK_GATE_CLOSED, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        crate::prim::_mi_prim_thread_yield();
    }
}

/// `pthread_atfork` / Darwin zone `force_unlock` & `reinit_lock` handler:
/// reopens the gate and releases fork-prepare serialization.
pub(crate) extern "C" fn _mi_fork_reopen() {
    FORK_GATE.store(0, Ordering::Release);
    FORK_OWNER.store(0, Ordering::Release);
}
