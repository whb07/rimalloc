//! No operating system: the embedder supplies a per-thread context, thread
//! exit notice, optional IRQ/preemption lock hooks, and memory, and gets the
//! same allocator.

#[path = "../tls/context.rs"]
mod tls;

use core::ffi::{CStr, c_char, c_int, c_void};
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

use crate::allocator::arena::{MI_ARENA_MIN_SIZE, MI_ARENA_SLICE_ALIGN};
use crate::pal::contract::{self, RawLock as _, mi_os_mem_config_t};
use crate::types::{mi_msecs_t, mi_theap_t};

pub(crate) use lock::Lock;
pub(crate) use tls::Tls;

/// Smallest arena size supported on the freestanding `hooks` backend (2 MiB).
pub(crate) const HOOKS_MIN_ARENA_FLOOR: usize = 2 * 1024 * 1024;

// The allocator reports its own errors with these numbers; there is no C
// library `errno` to match.
pub(crate) const EAGAIN: c_int = 11;
pub(crate) const ENOMEM: c_int = 12;
pub(crate) const EFAULT: c_int = 14;
pub(crate) const EINVAL: c_int = 22;
pub(crate) const EOVERFLOW: c_int = 75;

/// IRQ- and preemption-aware test-and-test-and-set spinlock for freestanding
/// targets. Calls [`Platform::lock_enter`] before attempting acquisition and
/// releases the saved state via [`Platform::lock_exit`] both when spinning on
/// contention (so timer/scheduler IRQs are not starved) and on unlock.
mod lock {
    use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

    use crate::pal::contract::RawLock;

    #[derive(Debug)]
    pub(crate) struct Lock {
        locked: AtomicU32,
        saved_state: AtomicUsize,
    }

    impl Lock {
        #[inline]
        fn try_acquire(&self) -> bool {
            let state = super::lock_enter();
            if self
                .locked
                .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                self.saved_state.store(state, Ordering::Relaxed);
                true
            } else {
                // Release IRQ/preemption mask before returning or spinning again
                // so interrupts and the lock holder can make progress.
                // SAFETY: `state` came directly from `lock_enter` above.
                unsafe { super::lock_exit(state) };
                false
            }
        }
    }

    // SAFETY: `locked == 1` grants exclusive ownership of the lock and its
    // `saved_state` slot until `unlock` stores `0` with Release ordering.
    unsafe impl RawLock for Lock {
        const INIT: Self = Self {
            locked: AtomicU32::new(0),
            saved_state: AtomicUsize::new(0),
        };

        #[inline]
        fn lock(&self) {
            loop {
                // Read-only TTAS spin before masking IRQs or issuing an RMW CAS
                // so contended waiters do not bounce the lock cache line or
                // repeatedly toggle local interrupts.
                while self.locked.load(Ordering::Relaxed) != 0 {
                    super::relax();
                }
                if self.try_acquire() {
                    return;
                }
            }
        }

        #[inline]
        fn try_lock(&self) -> bool {
            self.locked.load(Ordering::Relaxed) == 0 && self.try_acquire()
        }

        #[inline]
        unsafe fn unlock(&self) {
            let state = self.saved_state.load(Ordering::Relaxed);
            self.locked.store(0, Ordering::Release);
            // SAFETY: `state` was saved by the matching `lock_enter` on this
            // CPU/thread when the lock was acquired.
            unsafe { super::lock_exit(state) };
        }
    }
}

/// The embedder's side of the contract, linked through the symbols
/// `set_platform!` defines.
mod platform {
    use core::ptr::NonNull;

    use super::api::{OsAllocation, PlatformConfig, ThreadContext};

    unsafe extern "Rust" {
        pub(in crate::pal) static __rimalloc_hooks_v1_config: PlatformConfig;
        pub(in crate::pal) fn __rimalloc_hooks_v1_thread_context() -> NonNull<ThreadContext>;
        pub(in crate::pal) fn __rimalloc_hooks_v1_os_alloc(
            size: usize,
            align: usize,
        ) -> Option<OsAllocation>;
        pub(in crate::pal) fn __rimalloc_hooks_v1_os_free(ptr: NonNull<u8>, size: usize);
        pub(in crate::pal) fn __rimalloc_hooks_v1_os_decommit(ptr: NonNull<u8>, size: usize)
        -> bool;
        pub(in crate::pal) fn __rimalloc_hooks_v1_os_commit(
            ptr: NonNull<u8>,
            size: usize,
        ) -> Option<bool>;
        pub(in crate::pal) fn __rimalloc_hooks_v1_lock_enter() -> usize;
        pub(in crate::pal) fn __rimalloc_hooks_v1_lock_exit(state: usize);
        pub(in crate::pal) fn __rimalloc_hooks_v1_relax();
        pub(in crate::pal) fn __rimalloc_hooks_v1_clock_ms() -> Option<u64>;
        pub(in crate::pal) fn __rimalloc_hooks_v1_entropy(buf: &mut [u8]) -> bool;
        pub(in crate::pal) fn __rimalloc_hooks_v1_diagnostic(msg: &[u8]);
        pub(in crate::pal) fn __rimalloc_hooks_v1_abort() -> !;
    }
}

#[inline(always)]
fn config() -> &'static api::PlatformConfig {
    // SAFETY: `set_platform!` defines this immutable static.
    unsafe { &platform::__rimalloc_hooks_v1_config }
}

/// Enters an allocator lock critical section (e.g., save and mask local IRQs).
#[inline(always)]
fn lock_enter() -> usize {
    // SAFETY: `set_platform!` defines this symbol from `Platform::lock_enter`.
    let state = unsafe { platform::__rimalloc_hooks_v1_lock_enter() };
    core::sync::atomic::compiler_fence(Ordering::SeqCst);
    state
}

/// Exits an allocator lock critical section with the token from `lock_enter`.
#[inline(always)]
unsafe fn lock_exit(state: usize) {
    core::sync::atomic::compiler_fence(Ordering::SeqCst);
    // SAFETY: `set_platform!` defines this symbol from `Platform::lock_exit`;
    // the caller supplies the exact token returned by `lock_enter`.
    unsafe { platform::__rimalloc_hooks_v1_lock_exit(state) };
}

/// What a spinlock waiter does between attempts.
#[inline]
fn relax() {
    // SAFETY: `set_platform!` defines this symbol from `Platform::relax`.
    unsafe { platform::__rimalloc_hooks_v1_relax() };
}

/// The lowest address the page map covers; see [`api::Platform::ADDRESS_BASE`].
#[inline(always)]
fn address_base() -> usize {
    config().address_base
}

/// The number of bytes above [`address_base`] the page map covers.
#[inline(always)]
fn address_span() -> usize {
    config().address_span
}

const OS_ALLOC_UNKNOWN: u8 = 0;
const OS_ALLOC_PRESENT: u8 = 1;
const OS_ALLOC_ABSENT: u8 = 2;

static OS_ALLOC: AtomicU8 = AtomicU8::new(OS_ALLOC_UNKNOWN);
static OS_ALLOC_LOCK: Lock = Lock::INIT;

/// True if the embedder implements `Platform::os_alloc`. Found by asking it
/// for one page, once; without a page allocator the allocator serves only
/// from donated regions. Guarded by `OS_ALLOC_LOCK` (`lock_enter`/`lock_exit`)
/// so an interrupt on the same CPU can never preempt the one-time probe and
/// spin-deadlock.
fn has_os_alloc() -> bool {
    match OS_ALLOC.load(Ordering::Acquire) {
        OS_ALLOC_PRESENT => return true,
        OS_ALLOC_ABSENT => return false,
        _ => {}
    }
    OS_ALLOC_LOCK.lock();
    let state = OS_ALLOC.load(Ordering::Relaxed);
    let present = if state == OS_ALLOC_UNKNOWN {
        let page = config().page_size;
        // SAFETY: `set_platform!` defines these symbols; the probe page is
        // returned unused before publishing the result.
        let ok = unsafe {
            match platform::__rimalloc_hooks_v1_os_alloc(page, page) {
                Some(allocation) => {
                    platform::__rimalloc_hooks_v1_os_free(allocation.ptr, page);
                    true
                }
                None => false,
            }
        };
        OS_ALLOC.store(
            if ok {
                OS_ALLOC_PRESENT
            } else {
                OS_ALLOC_ABSENT
            },
            Ordering::Release,
        );
        ok
    } else {
        state == OS_ALLOC_PRESENT
    };
    // SAFETY: `OS_ALLOC_LOCK` was acquired immediately above on this CPU/thread.
    unsafe { OS_ALLOC_LOCK.unlock() };
    present
}

/// Serializes `add_region` and guards the carve below.
static REGION_LOCK: Lock = Lock::INIT;

/// While `add_region` sets up a donated region in fixed-region mode, the
/// allocator's own operating-system requests (the page map and its submaps)
/// are carved from the front of that region. Guarded by `REGION_LOCK`; only
/// the donating thread (`CARVE_OWNER`) allocates from it.
static CARVE_CURSOR: AtomicUsize = AtomicUsize::new(0);
static CARVE_END: AtomicUsize = AtomicUsize::new(0);
static CARVE_IS_ZERO: AtomicU8 = AtomicU8::new(0);
static CARVE_OWNER: AtomicUsize = AtomicUsize::new(0);

fn carve(size: usize, align: usize) -> Option<(*mut c_void, bool)> {
    use contract::Tls as _;
    if CARVE_OWNER.load(Ordering::Acquire) != Tls::thread_id() {
        return None;
    }
    let cursor = CARVE_CURSOR.load(Ordering::Relaxed);
    // Page-aligned, as a page allocator's memory is: a donated region may
    // start at any address.
    let start = cursor.checked_next_multiple_of(align.max(config().page_size))?;
    let end = start.checked_add(size)?;
    if end > CARVE_END.load(Ordering::Relaxed) {
        return None;
    }
    CARVE_CURSOR.store(end, Ordering::Relaxed);
    Some((
        ptr::with_exposed_provenance_mut(start),
        CARVE_IS_ZERO.load(Ordering::Relaxed) != 0,
    ))
}

pub(crate) struct Os;

impl contract::Memory for Os {
    const ADDRESS_BASE: bool = true;
    /// A freestanding page allocator hands out committed memory, so default
    /// arena reservation starts at the 2 MiB floor (clamped up to
    /// `Platform::MIN_ARENA_SIZE` when reserving).
    const ARENA_RESERVE_KIB_BY_DEFAULT: usize = HOOKS_MIN_ARENA_FLOOR / 1024;
    /// The null pointer and anything else outside the configured span reach
    /// page lookups, which must therefore check.
    const FOREIGN_POINTERS: bool = true;

    #[inline(always)]
    fn can_decommit() -> bool {
        config().can_decommit
    }

    #[inline(always)]
    fn arena_min_size() -> usize {
        config().min_arena_size
    }

    unsafe fn mem_init(config_out: *mut mi_os_mem_config_t) {
        if config_out.is_null() {
            return;
        }
        let config = config();
        // SAFETY: the caller keeps the nonnull `config_out` writable.
        unsafe {
            (*config_out).page_size = config.page_size;
            (*config_out).alloc_granularity = config.page_size;
            (*config_out).large_page_size = 0;
            (*config_out).virtual_address_bits = config.address_span.trailing_zeros() as usize;
            (*config_out).has_overcommit = false;
            (*config_out).has_partial_free = false;
            (*config_out).has_virtual_reserve = false;
            (*config_out).has_transparent_huge_pages = false;
        }
    }

    fn os_alloc_available() -> bool {
        has_os_alloc()
    }

    fn address_base() -> usize {
        address_base()
    }

    fn address_span() -> usize {
        address_span()
    }

    unsafe fn alloc(
        size: usize,
        try_alignment: usize,
        _commit: bool,
        _allow_large: bool,
        is_large: *mut bool,
        is_zero: *mut bool,
        addr: *mut *mut c_void,
    ) -> c_int {
        let (p, zero) = if let Some(carved) = carve(size, try_alignment) {
            carved
        } else if has_os_alloc() {
            // SAFETY: `set_platform!` defines this symbol from `Platform::os_alloc`.
            match unsafe {
                platform::__rimalloc_hooks_v1_os_alloc(size, try_alignment.max(config().page_size))
            } {
                Some(allocation) => (allocation.ptr.as_ptr().cast::<c_void>(), allocation.is_zero),
                None => (ptr::null_mut(), false),
            }
        } else {
            (ptr::null_mut(), false)
        };
        // SAFETY: the caller keeps the nonnull out-pointers writable.
        unsafe {
            if !is_large.is_null() {
                *is_large = false;
            }
            if !is_zero.is_null() {
                *is_zero = zero;
            }
            if !addr.is_null() {
                *addr = p;
            }
        }
        if p.is_null() { ENOMEM } else { 0 }
    }

    /// Memory carved from a donated region belongs to the allocator until the
    /// process ends, so only a page allocator's memory is returned.
    unsafe fn free(addr: *mut c_void, size: usize) -> c_int {
        if size != 0
            && has_os_alloc()
            && let Some(addr) = NonNull::new(addr.cast::<u8>())
        {
            // SAFETY: `addr..addr + size` is a range `os_alloc` returned.
            unsafe { platform::__rimalloc_hooks_v1_os_free(addr, size) };
        }
        0
    }

    unsafe fn commit(start: *mut c_void, size: usize, is_zero: *mut bool) -> c_int {
        let (zero, err) = if !config().can_decommit || size == 0 {
            (false, 0)
        } else if let Some(ptr) = NonNull::new(start.cast::<u8>()) {
            // SAFETY: `start..start + size` is a previously decommitted sub-range
            // of an `os_alloc` allocation.
            match unsafe { platform::__rimalloc_hooks_v1_os_commit(ptr, size) } {
                Some(zero) => (zero, 0),
                None => (false, ENOMEM),
            }
        } else {
            (false, ENOMEM)
        };
        if !is_zero.is_null() {
            // SAFETY: the caller keeps the nonnull `is_zero` writable.
            unsafe { *is_zero = zero };
        }
        err
    }

    unsafe fn decommit(start: *mut c_void, size: usize, needs_recommit: *mut bool) -> c_int {
        let decommitted = if config().can_decommit
            && size != 0
            && let Some(ptr) = NonNull::new(start.cast::<u8>())
        {
            // SAFETY: `start..start + size` is a page-aligned sub-range of an
            // active `os_alloc` allocation.
            unsafe { platform::__rimalloc_hooks_v1_os_decommit(ptr, size) }
        } else {
            false
        };
        if !needs_recommit.is_null() {
            // SAFETY: the caller keeps the nonnull `needs_recommit` writable.
            unsafe { *needs_recommit = decommitted };
        }
        0
    }

    unsafe fn reset(_start: *mut c_void, _size: usize) -> c_int {
        0
    }

    unsafe fn reuse(_start: *mut c_void, _size: usize) -> c_int {
        0
    }

    unsafe fn protect(_start: *mut c_void, _size: usize, _protect: bool) -> c_int {
        0
    }
}

impl contract::Threads for Os {
    // The embedder calls `hooks::thread_exit`; there is nothing to install.

    unsafe fn exit_hook_install() {}

    unsafe fn exit_hook_arm(theap: *mut mi_theap_t) {
        tls::set_word(tls::EXIT_HEAP, theap as usize);
    }

    fn yield_now() {
        relax();
    }
}

impl contract::Services for Os {
    fn abort() -> ! {
        // SAFETY: `set_platform!` defines this symbol from `Platform::abort`.
        unsafe { platform::__rimalloc_hooks_v1_abort() }
    }

    fn clock_now_ms() -> Option<mi_msecs_t> {
        // SAFETY: `set_platform!` defines this symbol from `Platform::clock_ms`.
        unsafe { platform::__rimalloc_hooks_v1_clock_ms() }
            .map(|ms| ms.min(i64::MAX as u64) as mi_msecs_t)
    }

    #[inline(always)]
    fn irq_enter() -> usize {
        lock_enter()
    }

    #[inline(always)]
    unsafe fn irq_exit(state: usize) {
        // SAFETY: forwarded from `Services::irq_exit` contract.
        unsafe { lock_exit(state) };
    }

    unsafe fn random_buf(buf: *mut c_void, buf_len: usize) -> bool {
        if buf_len == 0 {
            return true;
        }
        // SAFETY: the caller keeps `buf` writable for `buf_len` bytes;
        // `set_platform!` defines the symbol from `Platform::entropy`.
        unsafe {
            platform::__rimalloc_hooks_v1_entropy(core::slice::from_raw_parts_mut(
                buf.cast::<u8>(),
                buf_len,
            ))
        }
    }

    unsafe fn out_stderr(msg: *const c_char) {
        if msg.is_null() {
            return;
        }
        // SAFETY: the caller passes a nul-terminated string; `set_platform!`
        // defines the symbol from `Platform::diagnostic`.
        unsafe { platform::__rimalloc_hooks_v1_diagnostic(CStr::from_ptr(msg).to_bytes()) };
    }
}

/// The public face of this backend: `rimalloc::hooks`.
pub mod api {
    use core::alloc::Layout;
    use core::ptr::NonNull;

    use super::{
        CARVE_CURSOR, CARVE_END, CARVE_IS_ZERO, CARVE_OWNER, HOOKS_MIN_ARENA_FLOOR,
        MI_ARENA_MIN_SIZE, MI_ARENA_SLICE_ALIGN, Ordering, REGION_LOCK, address_base, address_span,
        config, has_os_alloc, tls,
    };
    use crate::pal::contract::{RawLock as _, Tls as _};

    pub use super::tls::ThreadContext;

    /// The widest span [`Platform::VIRTUAL_ADDRESS_BITS`] may name on this
    /// architecture.
    pub const MAX_VIRTUAL_ADDRESS_BITS: usize = crate::pal::MAX_VABITS;

    /// Minimum supported value of [`Platform::MIN_ARENA_SIZE`] (2 MiB).
    pub const MIN_ARENA_SIZE_FLOOR: usize = HOOKS_MIN_ARENA_FLOOR;

    /// Maximum supported value of [`Platform::MIN_ARENA_SIZE`] (32 MiB).
    pub const MAX_ARENA_SIZE_FLOOR: usize = MI_ARENA_MIN_SIZE;

    /// A page range returned by [`Platform::os_alloc`].
    #[derive(Clone, Copy, Debug)]
    pub struct OsAllocation {
        /// The start of the range.
        pub ptr: NonNull<u8>,
        /// True if every byte of the range is zero.
        pub is_zero: bool,
    }

    /// What an embedder provides so the allocator can run with no operating
    /// system. Register an implementation once per binary with
    /// [`set_platform!`](crate::set_platform).
    ///
    /// # Safety
    ///
    /// An implementation must uphold all of the following.
    ///
    /// 1. [`thread_context`](Platform::thread_context) returns an address
    ///    that is constant for the life of a thread and distinct for each live
    ///    thread, and the context is all-zero before that thread's first
    ///    allocation.
    /// 2. The returned address does not change during a single allocator call.
    ///    A kernel that uses per-CPU contexts must not migrate, or preempt onto
    ///    the same context, in the middle of a call.
    /// 3. [`thread_exit`] is called on any thread that has invoked an allocator
    ///    or `hooks` function (including [`init`] and [`add_region`], which
    ///    may attach the static thread heap) before its context is freed or
    ///    reused. The context's address is the thread id: reusing it without
    ///    `thread_exit` makes a new thread impersonate the old one's page
    ///    ownership, which is memory-unsafe, not just a leak.
    /// 4. The allocator is not re-entrant on the same [`ThreadContext`]: no
    ///    allocator operation (`allocate`, `deallocate`, `grow`, `shrink`,
    ///    `collect`, or `try_alloc_atomic`) may interrupt another in-progress
    ///    allocator call on that **same** [`ThreadContext`]. If interrupt
    ///    handlers invoke the allocator, give IRQ context its own dedicated
    ///    per-CPU [`ThreadContext`] (distinct from interrupted task contexts)
    ///    and override [`lock_enter`](Platform::lock_enter) and
    ///    [`lock_exit`](Platform::lock_exit) to mask local interrupts across
    ///    internal allocator locks and bitmap claim windows.
    /// 5. Every range returned by [`os_alloc`](Platform::os_alloc) or passed
    ///    to [`add_region`] is committed, writable, owned exclusively by the
    ///    allocator until it is passed to [`os_free`](Platform::os_free) (or,
    ///    for a donated region, forever), reports `is_zero` truthfully, and
    ///    lies within `[ADDRESS_BASE, ADDRESS_BASE + 2^VIRTUAL_ADDRESS_BITS)`.
    ///    Every range returned by [`os_alloc`](Platform::os_alloc) must also
    ///    be aligned to at least [`PAGE_SIZE`](Platform::PAGE_SIZE) (returning
    ///    a less aligned range than requested is only valid when
    ///    `align > PAGE_SIZE`).
    /// 6. No method allocates from this allocator, and no method unwinds.
    /// 7. A thread waiting in [`relax`](Platform::relax) lets the thread that
    ///    holds the lock run. The default only spins, which is enough when
    ///    threads are preempted or run on separate processors. A cooperative
    ///    or strict-priority scheduler must yield to the holder, which may be
    ///    inside [`os_alloc`](Platform::os_alloc).
    pub unsafe trait Platform {
        /// The calling thread's context.
        fn thread_context() -> NonNull<ThreadContext>;

        /// Allocates `size` bytes of pages, aligned to at least
        /// [`PAGE_SIZE`](Platform::PAGE_SIZE) and ideally to `align` (a power
        /// of two, always at least `PAGE_SIZE`); when `align > PAGE_SIZE`, the
        /// allocator copes with a less aligned (still page-aligned) range by
        /// asking for a larger one. Returning `None` always, as the default
        /// does, selects fixed-region mode: the allocator then serves only
        /// from memory donated with [`add_region`]. The allocator decides
        /// this once, from the first call (a request for one page): a page
        /// allocator must be able to serve that call.
        ///
        /// # Safety
        ///
        /// Called only by the allocator.
        unsafe fn os_alloc(_size: usize, _align: usize) -> Option<OsAllocation> {
            None
        }

        /// Releases a range [`os_alloc`](Platform::os_alloc) returned.
        ///
        /// # Safety
        ///
        /// Called only by the allocator, once per range, with the range's
        /// start and size.
        unsafe fn os_free(_ptr: NonNull<u8>, _size: usize) {}

        /// Set to `true` when [`os_decommit`](Platform::os_decommit) and
        /// [`os_commit`](Platform::os_commit) can reclaim and recommit physical
        /// backing for sub-ranges of [`os_alloc`](Platform::os_alloc) arenas.
        ///
        /// When [`clock_ms`](Platform::clock_ms) returns `Some(ms)`, idle arena
        /// slices purge automatically after `Config::purge_delay_ms()`. When
        /// `clock_ms` returns `None`, idle slices remain cached during normal
        /// execution (avoiding synchronous `os_decommit`/`os_commit` thrashing)
        /// and are purged on `Rimalloc.collect(true)` or when
        /// `Config::set_purge_delay_ms(0)` is configured.
        const CAN_DECOMMIT: bool = false;

        /// Reclaims physical backing for the page-aligned sub-range
        /// `ptr..ptr + size` while keeping its virtual address range reserved.
        /// Return `true` if the range is now decommitted (requiring
        /// [`os_commit`](Platform::os_commit) before reuse), or `false` if it
        /// remains committed.
        ///
        /// # Safety
        ///
        /// Called only by the allocator when [`CAN_DECOMMIT`](Platform::CAN_DECOMMIT)
        /// is `true`, on an idle page-aligned sub-range of an active `os_alloc`
        /// arena.
        unsafe fn os_decommit(_ptr: NonNull<u8>, _size: usize) -> bool {
            false
        }

        /// Recommits physical backing for a previously decommitted range
        /// `ptr..ptr + size`. Return `Some(is_zero)` on success (where
        /// `is_zero` is `true` only if every byte in the range is guaranteed
        /// zero), or `None` on out-of-memory.
        ///
        /// # Safety
        ///
        /// Called only by the allocator when [`CAN_DECOMMIT`](Platform::CAN_DECOMMIT)
        /// is `true`, on a previously decommitted page-aligned sub-range.
        unsafe fn os_commit(_ptr: NonNull<u8>, _size: usize) -> Option<bool> {
            Some(false)
        }

        /// The size of a page. A power of two between 4 KiB and 64 KiB (at
        /// most 16 KiB when the `secure` feature is enabled).
        const PAGE_SIZE: usize = 4096;

        /// Minimum arena size in bytes. A multiple of 64 KiB between
        /// [`MIN_ARENA_SIZE_FLOOR`] (2 MiB) and [`MAX_ARENA_SIZE_FLOOR`]
        /// (32 MiB). Smaller values let kernels donate smaller heaps (e.g.
        /// 2–4 MiB) and avoid large contiguous `os_alloc` requests.
        const MIN_ARENA_SIZE: usize = MIN_ARENA_SIZE_FLOOR;

        /// The lowest address the allocator manages: for example
        /// `0xffff_8000_0000_0000` for a higher-half kernel heap, or zero for
        /// lower-half or identity-mapped memory. A multiple of 64 KiB.
        const ADDRESS_BASE: usize = 0;

        /// Every managed address lies in `[ADDRESS_BASE, ADDRESS_BASE +
        /// 2^VIRTUAL_ADDRESS_BITS)`. Between 16 and
        /// [`MAX_VIRTUAL_ADDRESS_BITS`]; a smaller span makes a smaller page
        /// map.
        const VIRTUAL_ADDRESS_BITS: usize = MAX_VIRTUAL_ADDRESS_BITS;

        /// Called immediately before acquiring an internal allocator spinlock
        /// or entering a short IRQ-critical bitmap handoff. Kernels override
        /// this to save and mask local interrupts/preemption (e.g., saving
        /// `DAIF` on AArch64 or `RFLAGS` on x86-64 and disabling IRQs) and
        /// return the saved state token. Inline assembly masking interrupts
        /// should not omit memory ordering (`options(nomem)`), though `rimalloc`
        /// also brackets calls with compiler fences defensively.
        fn lock_enter() -> usize {
            0
        }

        /// Restores the interrupt/preemption state returned by the matching
        /// [`lock_enter`](Platform::lock_enter) after releasing an allocator
        /// spinlock or IRQ-critical guard (always in LIFO order when nested).
        ///
        /// # Safety
        ///
        /// Called only by the allocator on the same CPU/thread with the exact
        /// token returned by [`lock_enter`](Platform::lock_enter).
        unsafe fn lock_exit(_state: usize) {}

        /// Called by a thread waiting for an allocator lock; see obligation
        /// 7.
        ///
        /// The contended lock's own [`lock_enter`](Platform::lock_enter) guard
        /// is always released before calling `relax()`, though an outer lock's
        /// `lock_enter` mask may still be active during nested-lock contention.
        fn relax() {
            core::hint::spin_loop();
        }

        /// Milliseconds on a monotonic clock, or `None` without one. When
        /// `None` and [`CAN_DECOMMIT`](Platform::CAN_DECOMMIT) is `true`,
        /// delayed purges wait for `Rimalloc.collect(true)` unless
        /// `Config::set_purge_delay_ms(0)` is configured.
        fn clock_ms() -> Option<u64> {
            None
        }

        /// Fills `buf` with entropy and returns true, or returns false to
        /// leave the allocator with its weak seed.
        fn entropy(_buf: &mut [u8]) -> bool {
            false
        }

        /// Receives the allocator's warnings and errors.
        fn diagnostic(_msg: &[u8]) {}

        /// Ends execution after an unrecoverable allocator error.
        fn abort() -> ! {
            loop {
                core::hint::spin_loop();
            }
        }
    }

    /// The constants of the registered [`Platform`], as `set_platform!`
    /// records them. Not for direct use.
    #[doc(hidden)]
    #[derive(Debug)]
    pub struct PlatformConfig {
        pub(crate) page_size: usize,
        pub(crate) min_arena_size: usize,
        pub(crate) can_decommit: bool,
        pub(crate) address_base: usize,
        pub(crate) address_span: usize,
    }

    /// Largest `Platform::PAGE_SIZE` the allocator core supports.
    const MAX_PAGE_SIZE: usize = if cfg!(feature = "secure") {
        16 * 1024
    } else {
        MI_ARENA_SLICE_ALIGN
    };

    impl PlatformConfig {
        /// Checks the constants of `P` at compile time.
        ///
        /// # Panics
        ///
        /// In constant evaluation, which fails the build, if a constant is out
        /// of range.
        #[must_use]
        pub const fn of<P: Platform>() -> Self {
            assert!(
                P::PAGE_SIZE.is_power_of_two()
                    && P::PAGE_SIZE >= 4096
                    && P::PAGE_SIZE <= MAX_PAGE_SIZE,
                "Platform::PAGE_SIZE must be a power of two between 4096 and 65536 (at most 16384 with `secure`)"
            );
            assert!(
                P::MIN_ARENA_SIZE >= MIN_ARENA_SIZE_FLOOR
                    && P::MIN_ARENA_SIZE <= MAX_ARENA_SIZE_FLOOR
                    && P::MIN_ARENA_SIZE.is_multiple_of(MI_ARENA_SLICE_ALIGN),
                "Platform::MIN_ARENA_SIZE must be a 64 KiB multiple between 2 MiB and 32 MiB"
            );
            assert!(
                P::VIRTUAL_ADDRESS_BITS >= 16
                    && P::VIRTUAL_ADDRESS_BITS <= MAX_VIRTUAL_ADDRESS_BITS,
                "Platform::VIRTUAL_ADDRESS_BITS must be between 16 and MAX_VIRTUAL_ADDRESS_BITS"
            );
            assert!(
                P::ADDRESS_BASE.is_multiple_of(64 * 1024),
                "Platform::ADDRESS_BASE must be a multiple of 64 KiB"
            );
            assert!(
                P::ADDRESS_BASE
                    .checked_add((1 << P::VIRTUAL_ADDRESS_BITS) - 1)
                    .is_some(),
                "Platform::ADDRESS_BASE + 2^VIRTUAL_ADDRESS_BITS must not wrap"
            );
            Self {
                page_size: P::PAGE_SIZE,
                min_arena_size: P::MIN_ARENA_SIZE,
                can_decommit: P::CAN_DECOMMIT,
                address_base: P::ADDRESS_BASE,
                address_span: 1 << P::VIRTUAL_ADDRESS_BITS,
            }
        }
    }

    /// The thread context of a system with exactly one thread of execution.
    #[derive(Debug)]
    pub struct SingleThreaded;

    impl SingleThreaded {
        /// The one context, for [`Platform::thread_context`] to return.
        ///
        /// # Safety
        ///
        /// Only one thread of execution may ever call the allocator, and
        /// nothing that can interrupt it may allocate.
        #[must_use]
        pub unsafe fn thread_context() -> NonNull<ThreadContext> {
            static CONTEXT: ThreadContext = ThreadContext::new();
            NonNull::from(&CONTEXT)
        }
    }

    /// Initializes the allocator now instead of on the first allocation. In
    /// fixed-region mode allocation fails until a region has been donated
    /// with [`add_region`], before or after this call.
    pub fn init() {
        // SAFETY: process initialization runs once and is safe to request
        // from any thread.
        unsafe { crate::allocator::init::mi_process_init() };
    }

    /// Attempts a lock-free, non-blocking allocation strictly from the calling
    /// thread/CPU's already-populated local small-page free list (`GFP_ATOMIC`
    /// style).
    ///
    /// Never acquires a spinlock, never calls [`Platform::os_alloc`], and never
    /// initializes a thread heap. Returns `None` if `layout.size() == 0`, if
    /// the calling context's heap is uninitialized, if `max(size, align)`
    /// exceeds the fast-path small bound (1024 bytes), if the local page free
    /// list for that size class is currently empty, or if the head block does
    /// not satisfy `layout.align()`.
    ///
    /// # Safety
    ///
    /// The caller must hold exclusive access to its [`ThreadContext`] — this
    /// function must not interrupt any in-progress allocator operation
    /// (`allocate`, `deallocate`, `grow`, `shrink`, `collect`, or
    /// `try_alloc_atomic`) on that same [`ThreadContext`]. In IRQ handlers,
    /// ensure [`Platform::thread_context`] returns a dedicated per-CPU IRQ
    /// [`ThreadContext`] pre-warmed outside interrupt context, and release any
    /// returned pointer through this allocator.
    #[inline]
    #[must_use]
    pub unsafe fn try_alloc_atomic(layout: Layout) -> Option<NonNull<u8>> {
        // SAFETY: caller upholds exclusive access to the calling context.
        unsafe { crate::allocator::alloc::try_alloc_local_fast(layout, false) }
    }

    /// Zero-initialized variant of [`try_alloc_atomic`].
    ///
    /// # Safety
    ///
    /// Same safety contract as [`try_alloc_atomic`].
    #[inline]
    #[must_use]
    pub unsafe fn try_alloc_zeroed_atomic(layout: Layout) -> Option<NonNull<u8>> {
        // SAFETY: caller upholds exclusive access to the calling context.
        unsafe { crate::allocator::alloc::try_alloc_local_fast(layout, true) }
    }

    /// Donates `len` bytes at `start` to the allocator, forever.
    ///
    /// Returns false, leaving the region untouched, if it is outside the
    /// platform's address span or too small. A region must hold at least
    /// [`Platform::MIN_ARENA_SIZE`] bytes (default 2 MiB) after its start is
    /// rounded up and its end rounded down to 64 KiB.
    ///
    /// In fixed-region mode each region must also hold the part of the page
    /// map that covers it: 64 KiB for every 512 MiB it spans, and, in the
    /// first region, 8 bytes for every 512 MiB of the platform's address
    /// span (4 MiB at 48 address bits), so a small
    /// [`VIRTUAL_ADDRESS_BITS`](Platform::VIRTUAL_ADDRESS_BITS) leaves more
    /// of the first region usable. If the allocator has no room for another
    /// arena (it holds 160 arenas, and a donated region larger than the
    /// largest arena, about 15 GiB, takes more than one) the call also
    /// returns false, and in that one case the region may already hold page
    /// map entries or arenas and must not be reused.
    ///
    /// # Safety
    ///
    /// `start..start + len` must satisfy obligation 5 of [`Platform`], and
    /// `is_zero` must be true only if every byte of it is zero.
    pub unsafe fn add_region(start: NonNull<u8>, len: usize, is_zero: bool) -> bool {
        let Some((begin, end)) =
            super::region_bounds(start.as_ptr() as usize, len, address_base(), address_span())
        else {
            return false;
        };
        // Needs no memory: without a page allocator the page map waits for
        // the first region.
        init();

        let min_arena = config().min_arena_size;
        // Probe `os_alloc` mode before acquiring `REGION_LOCK` so probing never
        // invokes `Platform::os_alloc` or spins in `relax()` while holding the
        // region lock and its IRQ mask.
        let fixed_region = !has_os_alloc();
        REGION_LOCK.lock();
        let arena_end = end & !(MI_ARENA_SLICE_ALIGN - 1);
        let aligned_arena_begin = |from: usize| {
            from.checked_next_multiple_of(MI_ARENA_SLICE_ALIGN)
                .filter(|&b| arena_end > b && arena_end - b >= min_arena)
        };
        // Refuse a region that is too small before anything is put in it.
        let reserve = if fixed_region {
            // SAFETY: `init` set up the platform's memory configuration.
            unsafe { crate::allocator::page_map::_mi_page_map_reserve_bound(end - begin) }
        } else {
            0
        };
        if begin
            .checked_add(reserve)
            .and_then(aligned_arena_begin)
            .is_none()
        {
            // SAFETY: this thread took the lock above.
            unsafe { REGION_LOCK.unlock() };
            return false;
        }

        if fixed_region {
            // The page map's own requests come out of the front of this
            // region: the map itself for the first region, then the submaps
            // covering the region.
            CARVE_CURSOR.store(begin, Ordering::Relaxed);
            CARVE_END.store(end, Ordering::Relaxed);
            CARVE_IS_ZERO.store(u8::from(is_zero), Ordering::Relaxed);
            CARVE_OWNER.store(super::Tls::thread_id(), Ordering::Release);
        }
        // SAFETY: the process is initialized, the caller owns the range, and
        // the lock keeps other threads from creating the page map.
        let mapped = unsafe {
            crate::allocator::page_map::_mi_page_map_ensure_range(start.as_ptr().cast(), end - begin)
        };
        let arena_begin = if fixed_region {
            CARVE_OWNER.store(0, Ordering::Release);
            CARVE_CURSOR.load(Ordering::Relaxed)
        } else {
            begin
        };

        // One arena has a largest size, so a larger region becomes several. A
        // tail too small to be an arena is left unused.
        let managed = mapped
            && aligned_arena_begin(arena_begin).is_some_and(|mut arena_begin| {
                // SAFETY: `init` has initialized the memory configuration.
                let max_arena = unsafe { crate::allocator::arena::mi_arena_max_slice_count() }
                    * crate::allocator::arena::MI_ARENA_SLICE_SIZE;
                loop {
                    let len = (arena_end - arena_begin).min(max_arena);
                    // SAFETY: the caller donates this committed, exclusively owned
                    // range, which the page map now covers. It is pinned: the
                    // allocator never decommits or returns it.
                    if !unsafe {
                        crate::allocator::arena::mi_manage_os_memory(
                            core::ptr::with_exposed_provenance_mut(arena_begin),
                            len,
                            is_zero,
                        )
                    } {
                        return false;
                    }
                    arena_begin += len;
                    if arena_end - arena_begin < min_arena {
                        return true;
                    }
                }
            });
        // SAFETY: this thread took the lock above.
        unsafe { REGION_LOCK.unlock() };
        managed
    }

    /// Releases the calling thread's allocator state. Blocks the thread still
    /// holds stay valid and can be freed by any thread.
    ///
    /// # Safety
    ///
    /// Must be called on the exiting thread, after its last allocator call
    /// and before its context is freed or reused.
    pub unsafe fn thread_exit() {
        let theap = tls::word(tls::EXIT_HEAP) as *mut crate::types::mi_theap_t;
        if !theap.is_null() {
            // SAFETY: `theap` is the heap this thread armed, still live.
            unsafe { crate::internal::_mi_thread_done(theap) };
        }
        tls::clear();
    }
}

/// Registers `$platform`, a type implementing
/// [`hooks::Platform`](crate::hooks::Platform), as the platform of this
/// binary. Invoke it exactly once, in any crate of the final link.
///
/// A binary that selects this backend and does not invoke the macro fails to
/// link on the `__rimalloc_hooks_v1_*` symbols it defines.
#[macro_export]
macro_rules! set_platform {
    ($platform:ty) => {
        const _: () = {
            #[unsafe(no_mangle)]
            static __rimalloc_hooks_v1_config: $crate::hooks::PlatformConfig =
                $crate::hooks::PlatformConfig::of::<$platform>();

            #[unsafe(no_mangle)]
            fn __rimalloc_hooks_v1_thread_context()
            -> ::core::ptr::NonNull<$crate::hooks::ThreadContext> {
                <$platform as $crate::hooks::Platform>::thread_context()
            }

            #[unsafe(no_mangle)]
            fn __rimalloc_hooks_v1_os_alloc(
                size: ::core::primitive::usize,
                align: ::core::primitive::usize,
            ) -> ::core::option::Option<$crate::hooks::OsAllocation> {
                // SAFETY: only the allocator calls this symbol.
                unsafe { <$platform as $crate::hooks::Platform>::os_alloc(size, align) }
            }

            #[unsafe(no_mangle)]
            fn __rimalloc_hooks_v1_os_free(
                ptr: ::core::ptr::NonNull<::core::primitive::u8>,
                size: ::core::primitive::usize,
            ) {
                // SAFETY: only the allocator calls this symbol, with a range
                // `os_alloc` returned.
                unsafe { <$platform as $crate::hooks::Platform>::os_free(ptr, size) }
            }

            #[unsafe(no_mangle)]
            fn __rimalloc_hooks_v1_os_decommit(
                ptr: ::core::ptr::NonNull<::core::primitive::u8>,
                size: ::core::primitive::usize,
            ) -> ::core::primitive::bool {
                // SAFETY: only the allocator calls this symbol on an idle
                // page-aligned sub-range of an active `os_alloc` arena.
                unsafe { <$platform as $crate::hooks::Platform>::os_decommit(ptr, size) }
            }

            #[unsafe(no_mangle)]
            fn __rimalloc_hooks_v1_os_commit(
                ptr: ::core::ptr::NonNull<::core::primitive::u8>,
                size: ::core::primitive::usize,
            ) -> ::core::option::Option<::core::primitive::bool> {
                // SAFETY: only the allocator calls this symbol on a previously
                // decommitted sub-range.
                unsafe { <$platform as $crate::hooks::Platform>::os_commit(ptr, size) }
            }

            #[unsafe(no_mangle)]
            fn __rimalloc_hooks_v1_lock_enter() -> ::core::primitive::usize {
                <$platform as $crate::hooks::Platform>::lock_enter()
            }

            #[unsafe(no_mangle)]
            fn __rimalloc_hooks_v1_lock_exit(state: ::core::primitive::usize) {
                // SAFETY: only the allocator calls this symbol with the token
                // returned by the matching `lock_enter`.
                unsafe { <$platform as $crate::hooks::Platform>::lock_exit(state) }
            }

            #[unsafe(no_mangle)]
            fn __rimalloc_hooks_v1_relax() {
                <$platform as $crate::hooks::Platform>::relax()
            }

            #[unsafe(no_mangle)]
            fn __rimalloc_hooks_v1_clock_ms() -> ::core::option::Option<::core::primitive::u64> {
                <$platform as $crate::hooks::Platform>::clock_ms()
            }

            #[unsafe(no_mangle)]
            fn __rimalloc_hooks_v1_entropy(
                buf: &mut [::core::primitive::u8],
            ) -> ::core::primitive::bool {
                <$platform as $crate::hooks::Platform>::entropy(buf)
            }

            #[unsafe(no_mangle)]
            fn __rimalloc_hooks_v1_diagnostic(msg: &[::core::primitive::u8]) {
                <$platform as $crate::hooks::Platform>::diagnostic(msg)
            }

            #[unsafe(no_mangle)]
            fn __rimalloc_hooks_v1_abort() -> ! {
                <$platform as $crate::hooks::Platform>::abort()
            }
        };
    };
}

/// Validates `[begin, begin + len)` against `[base, base + span)`, trimming
/// any trailing sub-slice when a region ends at `2^64`. Returns `None` if the
/// range wraps, is empty after trimming (`end <= begin`), or leaves the span.
pub(crate) const fn region_bounds(
    begin: usize,
    len: usize,
    base: usize,
    span: usize,
) -> Option<(usize, usize)> {
    if len == 0 {
        return None;
    }
    let end = match begin.checked_add(len) {
        Some(end) => end,
        // The region ends at the top of the address space: its last, partial
        // slice is left unused.
        None if begin.checked_add(len - 1).is_some() => usize::MAX & !(MI_ARENA_SLICE_ALIGN - 1),
        None => return None,
    };
    if end <= begin || begin < base || end - base > span {
        return None;
    }
    Some((begin, end))
}

// `crate::set_platform!` cannot name an exported macro from inside the crate
// that defines it, so the crate's own tests use this alias.
#[cfg(test)]
pub(crate) use set_platform as set_platform_in_crate;

#[cfg(test)]
mod tests {
    use super::{MI_ARENA_SLICE_ALIGN, region_bounds};

    #[test]
    fn region_bounds_rejects_top_of_space_sub_slice_without_underflow() {
        const BASE: usize = 0xffff_8000_0000_0000;
        const SPAN: usize = 1usize << 47;
        // Ends at 2^64 with `begin` inside the final 64 KiB slice.
        assert_eq!(region_bounds(0xffff_ffff_ffff_1000, 0xf000, BASE, SPAN), None);
        assert_eq!(region_bounds(usize::MAX, 1, BASE, SPAN), None);
        // Starts before the final 64 KiB slice and reaches 2^64: accepted,
        // with `end` trimmed to the last whole 64 KiB slice boundary.
        let top_slice = usize::MAX & !(MI_ARENA_SLICE_ALIGN - 1);
        assert_eq!(
            region_bounds(top_slice - MI_ARENA_SLICE_ALIGN, 2 * MI_ARENA_SLICE_ALIGN, BASE, SPAN),
            Some((top_slice - MI_ARENA_SLICE_ALIGN, top_slice))
        );
    }

    #[test]
    fn prop_region_bounds_invariants() {
        use rand::rngs::StdRng;
        use rand::{Rng, SeedableRng};

        let mut rng = StdRng::seed_from_u64(0x400E_5001);
        let spans = [
            (0usize, 1usize << 47),
            (0x4000_0000usize, 1usize << 30),
            (0xffff_8000_0000_0000usize, 1usize << 47),
        ];
        for &(base, span) in &spans {
            for _ in 0..256 {
                let begin = match rng.gen_range(0..5) {
                    0 => usize::MAX.wrapping_sub(rng.gen_range(0..=(2 * MI_ARENA_SLICE_ALIGN))),
                    1 => base.wrapping_add(rng.gen_range(0..=span.min(1 << 32))),
                    2 => base.wrapping_sub(rng.gen_range(0..=4096)),
                    _ => rng.r#gen::<usize>(),
                };
                let len = match rng.gen_range(0..5) {
                    0 => 0,
                    1 => (usize::MAX - begin).wrapping_add(1), // exact wrap to 2^64 if begin > 0
                    2 => rng.gen_range(1..=(4 * MI_ARENA_SLICE_ALIGN)),
                    3 => usize::MAX,
                    _ => rng.r#gen::<usize>(),
                };
                if let Some((b, e)) = region_bounds(begin, len, base, span) {
                    assert_eq!(b, begin);
                    assert!(e > b, "empty or inverted bounds: {b:#x}..{e:#x}");
                    assert!(b >= base);
                    assert!(e - base <= span);
                    assert!(e - b <= len);
                }
            }
        }
    }
}
