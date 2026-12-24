//! Conformance checks for platform implementations of [`Tls`], [`RawLock`],
//! [`Memory`], [`Services`], and [`Pal`].
//!
//! Platform authors can invoke [`check_tls`], [`check_lock`], [`check_memory`],
//! [`check_services`], [`check_pal`], and [`check_error_preserved`] from unit
//! tests or bring-up harnesses (including `#![no_std]` environments) to
//! validate single-threaded contract invariants before deploying a
//! [`Pal`](crate::Pal).

use core::fmt;
use core::num::NonZeroUsize;
use core::ptr::{self, NonNull};

use super::contract::{
    CommitMode, LargePageRequest, LockWord, MemConfig, Memory, NumaNodeMask, OsAlloc,
    OsAllocRequest, PageAccess, Pal, RawLock, Services, ThreadSlot, Tls,
};
use crate::allocator::config::{PAGE_FLAG_MASK, THREADID_ABANDONED_MAPPED};

/// Failure reported by a PAL conformance check.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ConformanceError {
    check: &'static str,
    detail: &'static str,
}

impl ConformanceError {
    #[inline]
    const fn new(check: &'static str, detail: &'static str) -> Self {
        Self { check, detail }
    }

    /// Name of the conformance check that failed.
    #[inline]
    #[must_use]
    pub const fn check(self) -> &'static str {
        self.check
    }

    /// Human-readable reason describing the violated obligation.
    #[inline]
    #[must_use]
    pub const fn detail(self) -> &'static str {
        self.detail
    }
}

impl fmt::Display for ConformanceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "PAL conformance failure in {}: {}",
            self.check, self.detail
        )
    }
}

impl core::error::Error for ConformanceError {}

#[inline]
fn require(cond: bool, check: &'static str, detail: &'static str) -> Result<(), ConformanceError> {
    if cond {
        Ok(())
    } else {
        Err(ConformanceError::new(check, detail))
    }
}

#[inline]
fn read_all_slots<T: Tls>() -> [*mut u8; ThreadSlot::COUNT] {
    [
        T::get::<{ ThreadSlot::THEAP_DEFAULT }>(),
        T::get::<{ ThreadSlot::THEAP_CACHED }>(),
        T::get::<{ ThreadSlot::THREAD_LOCALS }>(),
        T::get::<{ ThreadSlot::RECURSE }>(),
    ]
}

#[inline]
fn write_slot<T: Tls>(slot: usize, value: *mut u8) {
    match slot {
        ThreadSlot::THEAP_DEFAULT => T::set::<{ ThreadSlot::THEAP_DEFAULT }>(value),
        ThreadSlot::THEAP_CACHED => T::set::<{ ThreadSlot::THEAP_CACHED }>(value),
        ThreadSlot::THREAD_LOCALS => T::set::<{ ThreadSlot::THREAD_LOCALS }>(value),
        _ => T::set::<{ ThreadSlot::RECURSE }>(value),
    }
}

/// Validates [`Tls`] obligations on the calling thread:
///
/// - `thread_id()` is stable across repeated calls, strictly greater than 1,
///   has its low two flag bits clear, and is not `THREADID_ABANDONED_MAPPED`.
/// - All [`ThreadSlot::COUNT`] slots store independent raw pointer words and
///   restore cleanly without interfering with each other.
///
/// Note: callers whose own test harness shares this TLS should avoid
/// allocating while this function temporarily writes test markers (no
/// allocations are performed inside `check_tls`).
pub fn check_tls<T: Tls>() -> Result<(), ConformanceError> {
    let tid1 = T::thread_id().get();
    let tid2 = T::thread_id().get();
    require(
        tid1 == tid2,
        "check_tls",
        "thread_id is not stable across calls",
    )?;
    require(tid1 > 1, "check_tls", "thread_id must be greater than 1")?;
    require(
        (tid1 & PAGE_FLAG_MASK) == 0,
        "check_tls",
        "thread_id must have its low two bits clear",
    )?;
    require(
        tid1 != THREADID_ABANDONED_MAPPED,
        "check_tls",
        "thread_id must not equal the abandoned-mapped sentinel (4)",
    )?;

    // Snapshot initial slot values, probe each slot independently without
    // allocating, and restore before checking the snapshots.
    let initial = read_all_slots::<T>();
    require(
        T::INIT_AS_NULL
            || [
                ThreadSlot::THEAP_DEFAULT,
                ThreadSlot::THEAP_CACHED,
                ThreadSlot::THREAD_LOCALS,
            ]
            .iter()
            .all(|&slot| !initial[slot].is_null()),
        "check_tls",
        "INIT_AS_NULL is false but a sentinel slot is null",
    )?;
    let mut markers = [0usize; ThreadSlot::COUNT];
    let mut observed = [[ptr::null_mut(); ThreadSlot::COUNT]; ThreadSlot::COUNT];
    for (slot, marker) in markers.iter_mut().enumerate() {
        let ptr = ptr::from_mut(marker).cast::<u8>();
        write_slot::<T>(slot, ptr);
        observed[slot] = read_all_slots::<T>();
        write_slot::<T>(slot, initial[slot]);
    }
    let restored = read_all_slots::<T>();
    require(
        restored == initial,
        "check_tls",
        "TLS slots did not restore to their original values",
    )?;

    for (slot, marker) in markers.iter_mut().enumerate() {
        let mut expected = initial;
        expected[slot] = ptr::from_mut(marker).cast::<u8>();
        require(
            observed[slot] == expected,
            "check_tls",
            "TLS slots are not independent read/write words",
        )?;
    }
    Ok(())
}

/// Validates single-threaded [`RawLock`] invariants over a fresh [`LockWord`]:
///
/// - `try_lock` succeeds on an unlocked word and fails while already held.
/// - `unlock` releases ownership so `try_lock` succeeds again.
/// - `lock` acquires an unlocked word such that `try_lock` fails until
///   `unlock`.
pub fn check_lock<L: RawLock>() -> Result<(), ConformanceError> {
    struct Held<'a, L: RawLock>(&'a LockWord, core::marker::PhantomData<L>);
    impl<L: RawLock> Drop for Held<'_, L> {
        fn drop(&mut self) {
            // SAFETY: constructed only after acquiring `self.0`.
            unsafe { L::unlock(self.0) };
        }
    }

    let word = LockWord::new();
    let verify_held_and_reacquire =
        |held_err: &'static str, reacquire_err: &'static str| -> Result<(), ConformanceError> {
            {
                let _guard = Held::<L>(&word, core::marker::PhantomData);
                require(!L::try_lock(&word), "check_lock", held_err)?;
            }
            require(L::try_lock(&word), "check_lock", reacquire_err)?;
            let _reacquired = Held::<L>(&word, core::marker::PhantomData);
            Ok(())
        };

    require(
        L::try_lock(&word),
        "check_lock",
        "try_lock failed on a freshly initialized LockWord",
    )?;
    verify_held_and_reacquire(
        "try_lock succeeded while the lock was already held",
        "try_lock failed immediately after unlock",
    )?;

    L::lock(&word);
    verify_held_and_reacquire(
        "try_lock succeeded while the lock was held via lock()",
        "try_lock failed after lock/unlock round-trip",
    )?;
    Ok(())
}

fn commit_request(
    cfg: MemConfig,
    size: NonZeroUsize,
    try_alignment: NonZeroUsize,
) -> OsAllocRequest {
    OsAllocRequest {
        size,
        try_alignment,
        commit: CommitMode::Commit,
        hint: None,
        overcommit: cfg.has_overcommit(),
        large_pages: LargePageRequest::default(),
        os_tag: 0,
        numa_node: None,
    }
}

fn with_mapping<M: Memory>(
    req: OsAllocRequest,
    alloc_err: &'static str,
    free_err: &'static str,
    f: impl FnOnce(OsAlloc) -> Result<(), ConformanceError>,
) -> Result<(), ConformanceError> {
    // SAFETY: callers construct `req` with a non-zero multiple of `page_size`.
    let alloc =
        unsafe { M::alloc(req) }.map_err(|_| ConformanceError::new("check_memory", alloc_err))?;
    let check = f(alloc);
    // Always free the mapping even if a check failed.
    // SAFETY: `alloc.ptr..alloc.ptr + req.size` was returned by `M::alloc` above.
    let free = unsafe { M::free(alloc.ptr, req.size.get()) };
    check?;
    free.map_err(|_| ConformanceError::new("check_memory", free_err))
}

/// Validates [`Memory`] geometry and allocation/commit/decommit/protect
/// obligations.
///
/// - Always checks [`Memory::mem_config`] against [`MemConfig::validate`](crate::MemConfig::validate).
/// - When [`Memory::SOURCE`] is [`MemorySource::Donated`](crate::MemorySource::Donated),
///   verifies `alloc` fails rather than returning an allocation.
/// - Otherwise exercises `alloc`, alignment, `is_zero` truthfulness, read/write
///   access, `reset`, `decommit` / `commit`, optional `protect` round-trip, and
///   `free`, then the same on reserved memory if it can be reserved.
pub fn check_memory<M: Memory>() -> Result<(), ConformanceError> {
    let cfg = M::mem_config();
    let page = cfg.page_size();
    let gran = cfg.alloc_granularity();
    if let Err(rule) = cfg.validate() {
        return Err(ConformanceError::new("check_memory", rule));
    }
    require(
        M::ADDRESS_BASE || cfg.address_base() == 0,
        "check_memory",
        "address_base must be zero when Memory::ADDRESS_BASE is false",
    )?;

    let size = NonZeroUsize::new(gran).ok_or_else(|| {
        ConformanceError::new("check_memory", "alloc_granularity was unexpectedly zero")
    })?;
    let req = commit_request(cfg, size, size);

    if !M::SOURCE.has_os_alloc() {
        // SAFETY: probing a disabled OS allocator must fail cleanly.
        if let Ok(alloc) = unsafe { M::alloc(req) } {
            let _ = unsafe { M::free(alloc.ptr, gran) };
            return Err(ConformanceError::new(
                "check_memory",
                "SOURCE is Donated but Memory::alloc succeeded",
            ));
        }
        return Ok(());
    }

    with_mapping::<M>(
        req,
        "Memory::alloc failed",
        "Memory::free failed",
        |alloc| {
            let ptr = alloc.ptr;
            require(
                ptr.addr()
                    .get()
                    .checked_sub(cfg.address_base())
                    .and_then(|offset| offset.checked_add(gran))
                    .is_some_and(|end| end <= cfg.address_span()),
                "check_memory",
                "Memory::alloc returned a range outside the configured address range",
            )?;
            require(
                ptr.addr().get().is_multiple_of(page),
                "check_memory",
                "Memory::alloc returned a pointer not aligned to page_size",
            )?;

            // SAFETY: `ptr..ptr + gran` is exclusively owned committed memory.
            let slice = unsafe { core::slice::from_raw_parts_mut(ptr.as_ptr(), gran) };
            if alloc.is_zero {
                require(
                    slice.iter().all(|&b| b == 0),
                    "check_memory",
                    "Memory::alloc reported is_zero = true on non-zero memory",
                )?;
            }
            slice.fill(0xA5);
            require(
                slice[0] == 0xA5 && slice[gran - 1] == 0xA5,
                "check_memory",
                "committed allocation did not retain written bytes",
            )?;

            // Reset is advisory; whether it succeeds or returns an error, the range
            // must remain readable and writable.
            // SAFETY: `ptr..ptr + gran` is a live committed range from `M::alloc`.
            let _ = unsafe { M::reset(ptr, gran) };
            // SAFETY: range remains committed after `reset`.
            unsafe { ptr.as_ptr().write(0x5A) };

            if cfg.can_decommit() {
                // SAFETY: `ptr..ptr + gran` is a live committed range from `M::alloc`.
                if let Ok(decommit) = unsafe { M::decommit(ptr, gran) } {
                    if decommit.needs_recommit {
                        // SAFETY: recommitting the range just decommitted above.
                        let committed = unsafe { M::commit(ptr, gran) }.map_err(|_| {
                            ConformanceError::new(
                                "check_memory",
                                "Memory::commit failed on a decommitted range",
                            )
                        })?;
                        // SAFETY: `ptr..ptr + gran` is committed again.
                        let slice = unsafe { core::slice::from_raw_parts_mut(ptr.as_ptr(), gran) };
                        if committed.is_zero {
                            require(
                                slice.iter().all(|&b| b == 0),
                                "check_memory",
                                "Memory::commit reported is_zero = true on non-zero memory",
                            )?;
                        }
                        slice[0] = 0x3C;
                    } else {
                        // `needs_recommit == false` promises pages remain directly writable.
                        // SAFETY: range stays writable when `needs_recommit` is false.
                        unsafe { ptr.as_ptr().write(0x3C) };
                    }
                }
            }

            // If `protect(NoAccess)` succeeds, `protect(ReadWrite)` must restore
            // access cleanly.
            // SAFETY: `ptr..ptr + gran` is a live page-aligned allocation.
            if unsafe { M::protect(ptr, gran, PageAccess::NoAccess) }.is_ok() {
                // SAFETY: restoring ReadWrite on the range just protected above.
                unsafe { M::protect(ptr, gran, PageAccess::ReadWrite) }.map_err(|_| {
                    ConformanceError::new(
                        "check_memory",
                        "Memory::protect(ReadWrite) failed after protect(NoAccess)",
                    )
                })?;
                // SAFETY: range is writable again.
                unsafe { ptr.as_ptr().write(0x7E) };
            }
            Ok(())
        },
    )?;

    // Sub-granularity page-sized allocations must succeed when `page < gran`.
    if page < gran {
        let page_nz = NonZeroUsize::new(page).ok_or_else(|| {
            ConformanceError::new("check_memory", "page_size was unexpectedly zero")
        })?;
        let small_req = commit_request(cfg, page_nz, page_nz);
        with_mapping::<M>(
            small_req,
            "Memory::alloc failed for sub-granularity page_size request",
            "Memory::free failed on page_size range",
            |small| {
                let sptr = small.ptr;
                require(
                    sptr.addr().get().is_multiple_of(page),
                    "check_memory",
                    "sub-granularity Memory::alloc pointer not aligned to page_size",
                )?;
                // SAFETY: `sptr..sptr + page` is exclusively owned committed memory.
                unsafe {
                    sptr.as_ptr().write(0x42);
                    sptr.as_ptr().add(page - 1).write(0x24);
                    require(
                        sptr.as_ptr().read() == 0x42 && sptr.as_ptr().add(page - 1).read() == 0x24,
                        "check_memory",
                        "sub-granularity allocation did not retain written bytes",
                    )?;
                }
                Ok(())
            },
        )?;
    }

    // Sub-range decommit/commit must not damage neighboring committed pages.
    if cfg.can_decommit()
        && let Some(three_pages) = page.checked_mul(3)
        && let Some(iso_size) = NonZeroUsize::new(three_pages.max(gran))
    {
        let iso_req = commit_request(cfg, iso_size, size);
        with_mapping::<M>(
            iso_req,
            "Memory::alloc failed for sub-range decommit isolation check",
            "Memory::free failed on isolation range",
            |iso| {
                let iptr = iso.ptr;
                // SAFETY: `iptr..iptr + iso_size` is exclusively owned committed memory
                // of at least `3 * page` bytes.
                unsafe {
                    iptr.as_ptr().write_bytes(0x11, page);
                    iptr.as_ptr().add(page).write_bytes(0x22, page);
                    iptr.as_ptr().add(2 * page).write_bytes(0x33, page);
                    let mid = NonNull::new_unchecked(iptr.as_ptr().add(page));
                    if let Ok(decommit) = M::decommit(mid, page)
                        && decommit.needs_recommit
                    {
                        M::commit(mid, page).map_err(|_| {
                            ConformanceError::new(
                                "check_memory",
                                "Memory::commit failed on sub-range decommitted middle page",
                            )
                        })?;
                    }
                    let head = core::slice::from_raw_parts(iptr.as_ptr(), page);
                    let tail = core::slice::from_raw_parts(iptr.as_ptr().add(2 * page), page);
                    require(
                        head.iter().all(|&b| b == 0x11) && tail.iter().all(|&b| b == 0x33),
                        "check_memory",
                        "sub-range decommit/commit corrupted neighboring pages",
                    )?;
                }
                Ok(())
            },
        )?;
    }

    if M::SOURCE.can_reserve() {
        let reserve_req = OsAllocRequest {
            commit: CommitMode::ReserveOnly,
            ..req
        };
        with_mapping::<M>(
            reserve_req,
            "Memory::alloc(ReserveOnly) failed",
            "Memory::free failed on ReserveOnly range",
            |reserved| {
                let rptr = reserved.ptr;
                // SAFETY: committing a range just reserved via `ReserveOnly`.
                let committed = unsafe { M::commit(rptr, gran) }.map_err(|_| {
                    ConformanceError::new(
                        "check_memory",
                        "Memory::commit failed on a ReserveOnly range",
                    )
                })?;
                // SAFETY: `rptr..rptr + gran` is now committed and exclusively owned.
                let slice = unsafe { core::slice::from_raw_parts_mut(rptr.as_ptr(), gran) };
                if committed.is_zero {
                    require(
                        slice.iter().all(|&b| b == 0),
                        "check_memory",
                        "Memory::commit reported is_zero = true on non-zero reserved memory",
                    )?;
                }
                if reserved.is_zero {
                    require(
                        slice.iter().all(|&b| b == 0),
                        "check_memory",
                        "Memory::alloc(ReserveOnly) reported is_zero = true but the range was not zero once committed",
                    )?;
                }
                slice[0] = 0x55;
                slice[gran - 1] = 0xAA;
                require(
                    slice[0] == 0x55 && slice[gran - 1] == 0xAA,
                    "check_memory",
                    "committed ReserveOnly allocation did not retain written bytes",
                )
            },
        )?;
    }

    Ok(())
}

/// Validates [`Services`] obligations on the calling thread:
///
/// - `clock_now_ms()` is monotonic across consecutive calls when present.
/// - `write_stderr(&[])` and `random_buf` run cleanly without unwinding.
/// - `getenv` returns `Ok(None)` for an unset probe variable (both non-empty
///   and empty output buffers).
pub fn check_services<S: Services>() -> Result<(), ConformanceError> {
    if let (Some(t1), Some(t2)) = (S::clock_now_ms(), S::clock_now_ms()) {
        require(
            t2 >= t1,
            "check_services",
            "clock_now_ms moved backwards across consecutive calls",
        )?;
    }

    S::write_stderr(b"");
    let _ = S::random_buf(&mut []);
    let mut entropy = [0u8; 16];
    let _ = S::random_buf(&mut entropy);

    let mut env_buf = [0u8; 32];
    require(
        S::getenv(c"rimalloc_conformance_probe_unset_7f9a", &mut env_buf) == Ok(None),
        "check_services",
        "getenv must return Ok(None) for an unset variable",
    )?;
    require(
        S::getenv(c"rimalloc_conformance_probe_unset_7f9a", &mut []) == Ok(None),
        "check_services",
        "getenv must return Ok(None) for an unset variable with an empty buffer",
    )?;
    Ok(())
}

/// Validates ASCII case-insensitive lookup, exact-fit copying (no trailing NUL
/// required), and undersized-buffer reporting on [`Services::getenv`].
///
/// Pass a lowercase name `lowercase_set_name` whose uppercase (or mixed-case)
/// counterpart is set in the current non-privileged environment.
pub fn check_getenv_case_insensitive<S: Services>(
    lowercase_set_name: &core::ffi::CStr,
) -> Result<(), ConformanceError> {
    let empty_probe = S::getenv(lowercase_set_name, &mut []);
    require(
        empty_probe != Ok(None),
        "check_getenv_case_insensitive",
        "getenv missed a set variable when queried in lowercase (must ignore ASCII case)",
    )?;
    let mut buf = [0u8; 256];
    match S::getenv(lowercase_set_name, &mut buf) {
        Ok(None) => {
            return Err(ConformanceError::new(
                "check_getenv_case_insensitive",
                "getenv returned Ok(None) on a non-empty buffer after matching on an empty buffer",
            ));
        }
        Ok(Some(0)) => {
            require(
                empty_probe == Ok(Some(0)),
                "check_getenv_case_insensitive",
                "getenv must return Ok(Some(0)) for an empty value with an empty buffer",
            )?;
        }
        Ok(Some(len)) => {
            require(
                empty_probe == Err(()),
                "check_getenv_case_insensitive",
                "getenv must return Err(()) when a non-empty value does not fit in an empty buffer",
            )?;
            require(
                S::getenv(lowercase_set_name, &mut buf[..len - 1]) == Err(()),
                "check_getenv_case_insensitive",
                "getenv must return Err(()) when the buffer is 1 byte shorter than the value",
            )?;
            let mut exact = [0u8; 256];
            require(
                S::getenv(lowercase_set_name, &mut exact[..len]) == Ok(Some(len))
                    && exact[..len] == buf[..len],
                "check_getenv_case_insensitive",
                "getenv must copy all bytes into an exact-fit buffer without a trailing NUL",
            )?;
        }
        Err(()) => {
            // The value exceeds 256 bytes, so it is non-empty and must also
            // have failed the empty-buffer probe.
            require(
                empty_probe == Err(()),
                "check_getenv_case_insensitive",
                "getenv must return Err(()) when a non-empty value does not fit in an empty buffer",
            )?;
        }
    }
    Ok(())
}

/// Runs [`check_tls`], [`check_lock`], [`check_memory`], and [`check_services`]
/// for a composed [`Pal`].
pub fn check_pal<P: Pal>() -> Result<(), ConformanceError> {
    check_tls::<P::Tls>()?;
    check_lock::<P::Lock>()?;
    check_memory::<P::Memory>()?;
    check_services::<P::Services>()?;
    Ok(())
}

/// Validates [`Pal`] obligation 5: operations reachable from `free()` leave
/// the calling thread's platform error slot (`errno` / `LastError`) unchanged.
///
/// `set_err` and `get_err` write and read the platform's thread-local error
/// variable. The original error value is restored before returning.
pub fn check_error_preserved<P: Pal>(
    set_err: fn(i32),
    get_err: fn() -> i32,
) -> Result<(), ConformanceError> {
    const ERR_SENTINEL: i32 = 42;

    struct ErrProbe {
        saved: i32,
        set: fn(i32),
        get: fn() -> i32,
    }
    impl ErrProbe {
        #[inline]
        fn check<R>(
            &self,
            detail: &'static str,
            f: impl FnOnce() -> R,
        ) -> Result<R, ConformanceError> {
            (self.set)(ERR_SENTINEL);
            let out = f();
            require(
                (self.get)() == ERR_SENTINEL,
                "check_error_preserved",
                detail,
            )?;
            Ok(out)
        }
    }
    impl Drop for ErrProbe {
        fn drop(&mut self) {
            (self.set)(self.saved);
        }
    }

    let probe = ErrProbe {
        saved: get_err(),
        set: set_err,
        get: get_err,
    };

    let saved_slots = read_all_slots::<P::Tls>();
    let _ = probe.check("Tls::thread_id modified errno/LastError", P::Tls::thread_id)?;
    let _ = probe.check(
        "Tls::get modified errno/LastError",
        read_all_slots::<P::Tls>,
    )?;
    let mut marker = 0u8;
    for (slot, &saved) in saved_slots.iter().enumerate() {
        let set_res = probe.check("Tls::set modified errno/LastError", || {
            write_slot::<P::Tls>(slot, ptr::from_mut(&mut marker));
        });
        let restore_res = probe.check("Tls::set modified errno/LastError", || {
            write_slot::<P::Tls>(slot, saved);
        });
        set_res?;
        restore_res?;
    }

    let word = LockWord::new();
    let locked = probe.check("RawLock::try_lock modified errno/LastError", || {
        P::Lock::try_lock(&word)
    })?;
    require(
        locked,
        "check_error_preserved",
        "RawLock::try_lock failed on fresh LockWord",
    )?;
    probe.check("RawLock::unlock modified errno/LastError", || {
        // SAFETY: acquired above.
        unsafe { P::Lock::unlock(&word) };
    })?;
    probe.check("RawLock::lock modified errno/LastError", || {
        P::Lock::lock(&word);
    })?;
    probe.check("RawLock::unlock modified errno/LastError", || {
        // SAFETY: acquired above.
        unsafe { P::Lock::unlock(&word) };
    })?;

    let _ = probe.check(
        "Services::clock_now_ms modified errno/LastError",
        P::Services::clock_now_ms,
    )?;
    probe.check("Services::write_stderr modified errno/LastError", || {
        P::Services::write_stderr(b"");
    })?;
    let _ = probe.check(
        "Services::NUMA.current_node modified errno/LastError",
        P::Services::NUMA.current_node,
    )?;
    let nodes = probe.check(
        "Services::NUMA.nodes modified errno/LastError",
        P::Services::NUMA.nodes,
    )?;
    let _ = probe.check(
        "Services::NUMA.cpu_nodes modified errno/LastError",
        P::Services::NUMA.cpu_nodes,
    )?;
    let _ = probe.check(
        "Services::NUMA.nearest_node modified errno/LastError",
        || (P::Services::NUMA.nearest_node)(0, nodes.intersect(NumaNodeMask::SINGLE_ZERO)),
    )?;

    if P::Memory::SOURCE.has_os_alloc() {
        let cfg = P::Memory::mem_config();
        let gran = cfg.alloc_granularity();
        let size = NonZeroUsize::new(gran).ok_or_else(|| {
            ConformanceError::new(
                "check_error_preserved",
                "alloc_granularity was unexpectedly zero",
            )
        })?;
        let req = commit_request(cfg, size, size);
        // SAFETY: `size` is a valid non-zero multiple of `alloc_granularity`.
        let alloc = unsafe { P::Memory::alloc(req) }
            .map_err(|_| ConformanceError::new("check_error_preserved", "Memory::alloc failed"))?;
        let p = alloc.ptr;

        let check = (|| -> Result<(), ConformanceError> {
            let _ = probe.check("Memory::reset modified errno/LastError", || {
                // SAFETY: `p..p + gran` is a live committed range from `alloc`.
                unsafe { P::Memory::reset(p, gran) }
            })?;

            if cfg.can_decommit() {
                let decommit = probe.check("Memory::decommit modified errno/LastError", || {
                    // SAFETY: `p..p + gran` is a live committed range from `alloc`.
                    unsafe { P::Memory::decommit(p, gran) }
                })?;
                if let Ok(outcome) = decommit
                    && outcome.needs_recommit
                {
                    // SAFETY: recommitting before protect/free.
                    let _ = unsafe { P::Memory::commit(p, gran) };
                }
            }

            let protected =
                probe.check("Memory::protect(NoAccess) modified errno/LastError", || {
                    // SAFETY: `p..p + gran` is a live range from `alloc`.
                    unsafe { P::Memory::protect(p, gran, PageAccess::NoAccess) }
                })?;
            if protected.is_ok() {
                let _ = probe.check(
                    "Memory::protect(ReadWrite) modified errno/LastError",
                    || {
                        // SAFETY: restoring ReadWrite on range protected above.
                        unsafe { P::Memory::protect(p, gran, PageAccess::ReadWrite) }
                    },
                )?;
            }
            Ok(())
        })();

        let free_err = probe.check("Memory::free modified errno/LastError", || {
            // SAFETY: `p..p + gran` was returned by `alloc` above.
            unsafe { P::Memory::free(p, gran) }
        });
        check?;
        let _ = free_err?;
    }

    Ok(())
}
