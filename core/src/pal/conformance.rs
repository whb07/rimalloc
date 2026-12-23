//! Conformance checks for platform implementations of [`Tls`], [`RawLock`],
//! and [`Memory`].
//!
//! Platform authors can invoke [`check_tls`], [`check_lock`], and
//! [`check_memory`] from unit tests or bring-up harnesses (including
//! `#![no_std]` environments) to validate single-threaded contract invariants
//! before deploying a [`Pal`](crate::Pal).

use core::fmt;
use core::num::NonZeroUsize;
use core::ptr;

use super::contract::{
    CommitMode, LargePageRequest, LockWord, Memory, OsAllocRequest, PageAccess, RawLock,
    ThreadSlot, Tls,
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
        T::get::<{ ThreadSlot::THEAP_MAIN }>(),
        T::get::<{ ThreadSlot::THREAD_LOCALS }>(),
        T::get::<{ ThreadSlot::RECURSE }>(),
    ]
}

#[inline]
fn write_slot<T: Tls>(slot: usize, value: *mut u8) {
    match slot {
        ThreadSlot::THEAP_DEFAULT => T::set::<{ ThreadSlot::THEAP_DEFAULT }>(value),
        ThreadSlot::THEAP_CACHED => T::set::<{ ThreadSlot::THEAP_CACHED }>(value),
        ThreadSlot::THEAP_MAIN => T::set::<{ ThreadSlot::THEAP_MAIN }>(value),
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
    require(
        L::try_lock(&word),
        "check_lock",
        "try_lock failed on a freshly initialized LockWord",
    )?;
    {
        let _guard = Held::<L>(&word, core::marker::PhantomData);
        require(
            !L::try_lock(&word),
            "check_lock",
            "try_lock succeeded while the lock was already held",
        )?;
    }

    require(
        L::try_lock(&word),
        "check_lock",
        "try_lock failed immediately after unlock",
    )?;
    // SAFETY: the calling thread acquired `word` via `try_lock` above.
    unsafe { L::unlock(&word) };

    L::lock(&word);
    {
        let _guard = Held::<L>(&word, core::marker::PhantomData);
        require(
            !L::try_lock(&word),
            "check_lock",
            "try_lock succeeded while the lock was held via lock()",
        )?;
    }

    require(
        L::try_lock(&word),
        "check_lock",
        "try_lock failed after lock/unlock round-trip",
    )?;
    // SAFETY: the calling thread acquired `word` via `try_lock` above.
    unsafe { L::unlock(&word) };
    Ok(())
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

    let size = NonZeroUsize::new(gran).ok_or_else(|| {
        ConformanceError::new("check_memory", "alloc_granularity was unexpectedly zero")
    })?;
    let req = OsAllocRequest {
        size,
        try_alignment: size,
        commit: CommitMode::Commit,
        hint: None,
        overcommit: cfg.has_overcommit(),
        large_pages: LargePageRequest::default(),
        os_tag: 0,
        numa_node: None,
    };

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

    // SAFETY: `req.size` is a non-zero multiple of `alloc_granularity`.
    let alloc = unsafe { M::alloc(req) }
        .map_err(|_| ConformanceError::new("check_memory", "Memory::alloc failed"))?;
    let ptr = alloc.ptr;

    let check_result = (|| -> Result<(), ConformanceError> {
        let (base, span) = if M::ADDRESS_BASE {
            (cfg.address_base(), cfg.address_span())
        } else {
            (0, 1usize << cfg.virtual_address_bits())
        };
        require(
            ptr.addr()
                .get()
                .checked_sub(base)
                .and_then(|offset| offset.checked_add(gran))
                .is_some_and(|end| end <= span),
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
    })();

    // Always free the mapping even if a check failed.
    // SAFETY: `ptr..ptr + gran` was returned by `M::alloc` above.
    let free_res = unsafe { M::free(ptr, gran) };
    check_result?;
    free_res.map_err(|_| ConformanceError::new("check_memory", "Memory::free failed"))?;

    if M::SOURCE.can_reserve() {
        let reserve_req = OsAllocRequest {
            commit: CommitMode::ReserveOnly,
            ..req
        };
        // SAFETY: `reserve_req.size` is a non-zero multiple of `alloc_granularity`.
        let reserved = unsafe { M::alloc(reserve_req) }.map_err(|_| {
            ConformanceError::new("check_memory", "Memory::alloc(ReserveOnly) failed")
        })?;
        let rptr = reserved.ptr;
        let rcheck = (|| -> Result<(), ConformanceError> {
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
            )?;
            Ok(())
        })();
        // SAFETY: `rptr..rptr + gran` was returned by `M::alloc(ReserveOnly)` above.
        let rfree = unsafe { M::free(rptr, gran) };
        rcheck?;
        rfree.map_err(|_| {
            ConformanceError::new("check_memory", "Memory::free failed on ReserveOnly range")
        })?;
    }

    Ok(())
}
