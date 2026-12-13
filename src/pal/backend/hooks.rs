//! No operating system: the embedder supplies a per-thread context, thread
//! exit notice and memory, and gets the same allocator (PAL_SPEC.md section
//! 7.5).

#[path = "../lock/spin.rs"]
mod lock;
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

// The allocator reports its own errors with these numbers; there is no C
// library `errno` to match.
pub(crate) const EAGAIN: c_int = 11;
pub(crate) const ENOMEM: c_int = 12;
pub(crate) const EFAULT: c_int = 14;
pub(crate) const EINVAL: c_int = 22;
pub(crate) const EOVERFLOW: c_int = 75;

/// C `wchar_t` for the raw facade's wide-string helpers.
#[allow(non_camel_case_types)]
pub type c_wchar = i32;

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

/// True if the embedder implements `Platform::os_alloc`. Found by asking it
/// for one page, once; without a page allocator the allocator serves only
/// from donated regions.
fn has_os_alloc() -> bool {
    match OS_ALLOC.load(Ordering::Acquire) {
        OS_ALLOC_PRESENT => true,
        OS_ALLOC_ABSENT => false,
        _ => {
            let page = config().page_size;
            // SAFETY: `set_platform!` defines these symbols; the probe page is
            // returned unused.
            let present = unsafe {
                match platform::__rimalloc_hooks_v1_os_alloc(page, page) {
                    Some(allocation) => {
                        platform::__rimalloc_hooks_v1_os_free(allocation.ptr, page);
                        true
                    }
                    None => false,
                }
            };
            OS_ALLOC.store(
                if present {
                    OS_ALLOC_PRESENT
                } else {
                    OS_ALLOC_ABSENT
                },
                Ordering::Release,
            );
            present
        }
    }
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
    let start = cursor.checked_next_multiple_of(align.max(1))?;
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
    /// A page allocator with no OS hands out committed memory, so an arena
    /// asks for the smallest amount that holds one.
    const ARENA_RESERVE_KIB_BY_DEFAULT: usize = MI_ARENA_MIN_SIZE / 1024;
    const CAN_DECOMMIT: bool = false;
    /// The null pointer and anything else outside the configured span reach
    /// page lookups, which must therefore check.
    const FOREIGN_POINTERS: bool = true;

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
        _hint_addr: *mut c_void,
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
            match unsafe { platform::__rimalloc_hooks_v1_os_alloc(size, try_alignment.max(1)) } {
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

    // The embedder's memory is always committed and accessible.

    unsafe fn commit(_start: *mut c_void, _size: usize, is_zero: *mut bool) -> c_int {
        if !is_zero.is_null() {
            // SAFETY: the caller keeps the nonnull `is_zero` writable.
            unsafe { *is_zero = false };
        }
        0
    }

    unsafe fn decommit(_start: *mut c_void, _size: usize, needs_recommit: *mut bool) -> c_int {
        if !needs_recommit.is_null() {
            // SAFETY: the caller keeps the nonnull `needs_recommit` writable.
            unsafe { *needs_recommit = false };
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

    unsafe fn alloc_huge_os_pages(
        _hint_addr: *mut c_void,
        _size: usize,
        _numa_node: c_int,
        is_zero: *mut bool,
        addr: *mut *mut c_void,
    ) -> c_int {
        // SAFETY: the caller keeps the nonnull out-pointers writable.
        unsafe {
            if !is_zero.is_null() {
                *is_zero = false;
            }
            if !addr.is_null() {
                *addr = ptr::null_mut();
            }
        }
        ENOMEM
    }
}

impl contract::Threads for Os {
    const MAIN_THREAD: bool = false;

    // The embedder calls `hooks::thread_exit`; there is nothing to install.

    unsafe fn exit_hook_install() {}

    unsafe fn exit_hook_remove() {}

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
        unsafe { platform::__rimalloc_hooks_v1_clock_ms() }.map(|ms| ms as mi_msecs_t)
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
    use core::ptr::NonNull;

    use super::{
        CARVE_CURSOR, CARVE_END, CARVE_IS_ZERO, CARVE_OWNER, MI_ARENA_MIN_SIZE,
        MI_ARENA_SLICE_ALIGN, Ordering,
        REGION_LOCK, address_base, address_span, has_os_alloc, tls,
    };
    use crate::pal::contract::{RawLock as _, Tls as _};

    pub use super::tls::ThreadContext;

    /// The widest span [`Platform::VIRTUAL_ADDRESS_BITS`] may name on this
    /// architecture.
    pub const MAX_VIRTUAL_ADDRESS_BITS: usize = crate::pal::MAX_VABITS;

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
    /// 3. [`thread_exit`] is called on a thread that has allocated before its
    ///    context is freed or reused. The context's address is the thread id:
    ///    reusing it without `thread_exit` makes a new thread impersonate the
    ///    old one's page ownership, which is memory-unsafe, not just a leak.
    /// 4. The allocator is not re-entrant. An interrupt handler that can
    ///    interrupt allocator code must not allocate on the same context.
    /// 5. Every range returned by [`os_alloc`](Platform::os_alloc) or passed
    ///    to [`add_region`] is committed, writable, owned exclusively by the
    ///    allocator until it is passed to [`os_free`](Platform::os_free) (or,
    ///    for a donated region, forever), reports `is_zero` truthfully, and
    ///    lies within `[ADDRESS_BASE, ADDRESS_BASE + 2^VIRTUAL_ADDRESS_BITS)`.
    /// 6. No method allocates from this allocator.
    pub unsafe trait Platform {
        /// The calling thread's context.
        fn thread_context() -> NonNull<ThreadContext>;

        /// Allocates `size` bytes of pages, ideally aligned to `align` (a
        /// power of two); the allocator copes with a less aligned range by
        /// asking for a larger one. Returning `None` always, as the default
        /// does, selects fixed-region mode: the allocator then serves only
        /// from memory donated with [`add_region`].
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

        /// The size of a page. A power of two, at least 4096.
        const PAGE_SIZE: usize = 4096;

        /// The lowest address the allocator manages: for example
        /// `0xffff_8000_0000_0000` for a higher-half kernel heap, or zero for
        /// lower-half or identity-mapped memory. A multiple of 64 KiB.
        const ADDRESS_BASE: usize = 0;

        /// Every managed address lies in `[ADDRESS_BASE, ADDRESS_BASE +
        /// 2^VIRTUAL_ADDRESS_BITS)`. Between 16 and
        /// [`MAX_VIRTUAL_ADDRESS_BITS`]; a smaller span makes a smaller page
        /// map.
        const VIRTUAL_ADDRESS_BITS: usize = MAX_VIRTUAL_ADDRESS_BITS;

        /// Called by a thread waiting for an allocator lock. A preemptive
        /// kernel can yield here.
        fn relax() {
            core::hint::spin_loop();
        }

        /// Milliseconds on a monotonic clock, or `None` without one.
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
        pub page_size: usize,
        pub address_base: usize,
        pub address_span: usize,
    }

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
                P::PAGE_SIZE.is_power_of_two() && P::PAGE_SIZE >= 4096,
                "Platform::PAGE_SIZE must be a power of two of at least 4096"
            );
            assert!(
                P::VIRTUAL_ADDRESS_BITS >= 16 && P::VIRTUAL_ADDRESS_BITS <= MAX_VIRTUAL_ADDRESS_BITS,
                "Platform::VIRTUAL_ADDRESS_BITS must be between 16 and MAX_VIRTUAL_ADDRESS_BITS"
            );
            assert!(
                P::ADDRESS_BASE % (64 * 1024) == 0,
                "Platform::ADDRESS_BASE must be a multiple of 64 KiB"
            );
            assert!(
                P::ADDRESS_BASE.checked_add((1 << P::VIRTUAL_ADDRESS_BITS) - 1).is_some(),
                "Platform::ADDRESS_BASE + 2^VIRTUAL_ADDRESS_BITS must not wrap"
            );
            Self {
                page_size: P::PAGE_SIZE,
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
    /// fixed-region mode, donate a region with [`add_region`] first.
    pub fn init() {
        // SAFETY: process initialization runs once and is safe to request
        // from any thread.
        unsafe { crate::allocator::init::mi_process_init() };
    }

    /// Donates `len` bytes at `start` to the allocator, forever. Returns
    /// false, leaving the region untouched by later allocation, if it is
    /// outside the platform's address span or too small to hold an arena.
    ///
    /// In fixed-region mode the first donation must come before the first
    /// allocation and before [`init`]; this call initializes the allocator.
    /// Part of each region there holds the page map that covers it.
    ///
    /// # Safety
    ///
    /// `start..start + len` must satisfy obligation 5 of [`Platform`], and
    /// `is_zero` must be true only if every byte of it is zero.
    pub unsafe fn add_region(start: NonNull<u8>, len: usize, is_zero: bool) -> bool {
        let begin = start.as_ptr() as usize;
        let Some(end) = begin.checked_add(len) else {
            return false;
        };
        let base = address_base();
        if begin < base || end - base > address_span() {
            return false;
        }

        REGION_LOCK.lock();
        let fixed_region = !has_os_alloc();
        if fixed_region {
            // The allocator's own requests come out of this region until it is
            // set up: first the page map itself, then the submaps covering it.
            CARVE_CURSOR.store(begin, Ordering::Relaxed);
            CARVE_END.store(end, Ordering::Relaxed);
            CARVE_IS_ZERO.store(u8::from(is_zero), Ordering::Relaxed);
            CARVE_OWNER.store(super::Tls::thread_id(), Ordering::Release);
        }
        init();
        // SAFETY: the page map is initialized and the caller owns the range.
        let mapped = unsafe {
            crate::allocator::page_map::_mi_page_map_ensure_range(start.as_ptr().cast(), len)
        };
        let arena_begin = if fixed_region {
            CARVE_OWNER.store(0, Ordering::Release);
            CARVE_CURSOR.load(Ordering::Relaxed)
        } else {
            begin
        };

        let arena_begin = arena_begin.next_multiple_of(MI_ARENA_SLICE_ALIGN);
        let arena_end = end & !(MI_ARENA_SLICE_ALIGN - 1);
        let managed = mapped
            && arena_end > arena_begin
            && arena_end - arena_begin >= MI_ARENA_MIN_SIZE
            // SAFETY: the caller donates this committed, exclusively owned
            // range, which the page map now covers. It is pinned: the
            // allocator never decommits or returns it.
            && unsafe {
                crate::allocator::arena::mi_manage_os_memory_ex(
                    core::ptr::with_exposed_provenance_mut(arena_begin),
                    arena_end - arena_begin,
                    true,
                    true,
                    is_zero,
                    -1,
                    false,
                    core::ptr::null_mut(),
                )
            };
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
            use ::core::option::Option;
            use ::core::ptr::NonNull;
            use $crate::hooks::{OsAllocation, Platform, PlatformConfig, ThreadContext};

            #[unsafe(no_mangle)]
            static __rimalloc_hooks_v1_config: PlatformConfig =
                PlatformConfig::of::<$platform>();

            #[unsafe(no_mangle)]
            fn __rimalloc_hooks_v1_thread_context() -> NonNull<ThreadContext> {
                <$platform as Platform>::thread_context()
            }

            #[unsafe(no_mangle)]
            fn __rimalloc_hooks_v1_os_alloc(size: usize, align: usize) -> Option<OsAllocation> {
                // SAFETY: only the allocator calls this symbol.
                unsafe { <$platform as Platform>::os_alloc(size, align) }
            }

            #[unsafe(no_mangle)]
            fn __rimalloc_hooks_v1_os_free(ptr: NonNull<u8>, size: usize) {
                // SAFETY: only the allocator calls this symbol, with a range
                // `os_alloc` returned.
                unsafe { <$platform as Platform>::os_free(ptr, size) }
            }

            #[unsafe(no_mangle)]
            fn __rimalloc_hooks_v1_relax() {
                <$platform as Platform>::relax()
            }

            #[unsafe(no_mangle)]
            fn __rimalloc_hooks_v1_clock_ms() -> Option<u64> {
                <$platform as Platform>::clock_ms()
            }

            #[unsafe(no_mangle)]
            fn __rimalloc_hooks_v1_entropy(buf: &mut [u8]) -> bool {
                <$platform as Platform>::entropy(buf)
            }

            #[unsafe(no_mangle)]
            fn __rimalloc_hooks_v1_diagnostic(msg: &[u8]) {
                <$platform as Platform>::diagnostic(msg)
            }

            #[unsafe(no_mangle)]
            fn __rimalloc_hooks_v1_abort() -> ! {
                <$platform as Platform>::abort()
            }
        };
    };
}

// `crate::set_platform!` cannot name an exported macro from inside the crate
// that defines it, so the crate's own tests use this alias.
#[cfg(test)]
pub(crate) use set_platform as set_platform_in_crate;
