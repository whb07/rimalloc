//! The contract between the allocator core and a platform backend
//! (PAL_SPEC.md section 7).
//!
//! Each capability is a trait that a backend implements on a zero-sized type.
//! Dispatch is static; the traits exist so that a backend missing an operation
//! fails to compile instead of falling through to a default.

use core::ffi::{c_char, c_int, c_void};

use crate::types::{mi_msecs_t, mi_process_info_t, mi_theap_t, mi_threadid_t};

/// What a backend reports about its memory system; upstream's
/// `mi_os_mem_config_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct mi_os_mem_config_t {
    pub page_size: usize,
    pub large_page_size: usize,
    pub alloc_granularity: usize,
    pub physical_memory_in_kib: usize,
    pub virtual_address_bits: usize,
    pub has_overcommit: bool,
    pub has_partial_free: bool,
    pub has_virtual_reserve: bool,
    pub has_transparent_huge_pages: bool,
}

/// The words of per-thread allocator state, as `Tls` slot indices.
pub(crate) struct ThreadSlot;

impl ThreadSlot {
    /// Default thread heap. Starts as the empty-heap sentinel unless
    /// [`Tls::INIT_AS_NULL`].
    pub(crate) const THEAP_DEFAULT: usize = 0;
    /// Most recently used thread heap. Starts like `THEAP_DEFAULT`.
    pub(crate) const THEAP_CACHED: usize = 1;
    /// This thread's heap in the main heap. Starts null.
    pub(crate) const THEAP_MAIN: usize = 2;
    /// Dynamic thread-local table. Starts as the empty table unless
    /// [`Tls::INIT_AS_NULL`].
    pub(crate) const THREAD_LOCALS: usize = 3;
    /// Diagnostic output recursion flag. Starts zero.
    pub(crate) const RECURSE: usize = 4;
    /// Not every backend sizes a block from this.
    #[allow(dead_code)]
    pub(crate) const COUNT: usize = 5;
}

/// Per-thread state and thread identity.
///
/// `get` and `set` move raw words: they never map null to a sentinel, never
/// allocate, never take a lock and never re-enter the allocator, including on
/// a thread's first access and during its teardown. `SLOT` is a [`ThreadSlot`]
/// index.
pub(crate) trait Tls {
    /// True if every slot starts null. When false, `THEAP_DEFAULT`,
    /// `THEAP_CACHED` and `THREAD_LOCALS` start as their sentinels and the
    /// core never stores null in them.
    const INIT_AS_NULL: bool;

    /// True if a cold slot (`THEAP_MAIN`, `THREAD_LOCALS`, `RECURSE`) is
    /// backed by a key the backend creates on the first non-null `set`. The
    /// core then avoids touching cold slots it can derive another way.
    const LAZY_COLD_SLOTS: bool = false;

    fn get<const SLOT: usize>() -> *mut c_void;
    fn set<const SLOT: usize>(value: *mut c_void);

    /// False only while a lazy cold slot has never been set on any thread.
    fn slot_exists<const SLOT: usize>() -> bool {
        true
    }

    /// Returns what the slots took from the process, at process exit.
    fn process_done() {}

    /// Unique among live threads, stable for the thread's life, greater than
    /// one, with its low two bits clear, and never
    /// `MI_THREADID_ABANDONED_MAPPED`.
    fn thread_id() -> mi_threadid_t;
}

/// Page-level memory: upstream's `_mi_prim_*` memory set, with its signatures.
/// Each call returns zero or an error number. The calls a `free` can reach
/// (`free`, `decommit`, `reset`, `protect`) leave `errno` as they found it;
/// an allocation may change it, as `malloc` may.
pub(crate) trait Memory {
    /// True if [`Memory::thp_enable`] can do anything, so the core keeps the
    /// accounting that decides when to call it.
    const TRANSPARENT_HUGE_PAGES: bool = false;

    /// True if pointers this allocator did not allocate can reach it, as on
    /// systems that route every allocator's frees through one entry point.
    /// Pointer-to-page lookups then check the page map instead of trusting it.
    const FOREIGN_POINTERS: bool = false;

    /// True if the page map covers `[address_base, address_base +
    /// address_span)` instead of the low addresses up to the platform's
    /// virtual address width.
    const ADDRESS_BASE: bool = false;

    /// False if `decommit` and `reset` cannot give memory back, so the core
    /// schedules no purges.
    #[inline(always)]
    fn can_decommit() -> bool {
        true
    }

    /// Minimum size of an arena managed by this backend. Hosted OS backends
    /// keep the 32 MiB chunk-aligned arena floor; freestanding `hooks`
    /// embedders can configure smaller arenas down to 2 MiB.
    #[inline(always)]
    fn arena_min_size() -> usize {
        crate::allocator::arena::MI_ARENA_MIN_SIZE
    }

    /// Default of the `arena_reserve` option, in KiB: how much address space
    /// an arena reserves at a time.
    const ARENA_RESERVE_KIB_BY_DEFAULT: usize = 1024 * 1024;

    /// Default of the `allow_thp` option.
    const ALLOW_THP_BY_DEFAULT: bool = true;

    /// Default of the `pagemap_commit` option: true where committing the page
    /// map on demand costs more than committing it up front.
    const PAGEMAP_COMMIT_BY_DEFAULT: bool = false;

    unsafe fn mem_init(config: *mut mi_os_mem_config_t);

    /// False if `alloc` can never succeed, so the core serves only from
    /// memory it has been given.
    fn os_alloc_available() -> bool {
        true
    }

    /// The lowest address the page map covers when [`Memory::ADDRESS_BASE`].
    fn address_base() -> usize {
        0
    }

    /// The bytes above `address_base` the page map covers when
    /// [`Memory::ADDRESS_BASE`].
    fn address_span() -> usize {
        usize::MAX
    }
    #[allow(clippy::too_many_arguments)]
    unsafe fn alloc(
        hint_addr: *mut c_void,
        size: usize,
        try_alignment: usize,
        commit: bool,
        allow_large: bool,
        is_large: *mut bool,
        is_zero: *mut bool,
        addr: *mut *mut c_void,
    ) -> c_int;
    unsafe fn free(addr: *mut c_void, size: usize) -> c_int;
    unsafe fn commit(start: *mut c_void, size: usize, is_zero: *mut bool) -> c_int;
    unsafe fn decommit(start: *mut c_void, size: usize, needs_recommit: *mut bool) -> c_int;
    unsafe fn reset(start: *mut c_void, size: usize) -> c_int;
    unsafe fn reuse(start: *mut c_void, size: usize) -> c_int;
    unsafe fn protect(start: *mut c_void, size: usize, protect: bool) -> c_int;
    unsafe fn alloc_huge_os_pages(
        hint_addr: *mut c_void,
        size: usize,
        numa_node: c_int,
        is_zero: *mut bool,
        addr: *mut *mut c_void,
    ) -> c_int;

    /// Asks for transparent huge pages on an existing mapping, and on every
    /// mapping made from now on. Best effort.
    unsafe fn thp_enable(_addr: *mut c_void, _size: usize) {}
}

/// Thread lifecycle. A thread's heap is created lazily on its first
/// allocation, so only its exit needs the platform.
pub(crate) trait Threads {
    /// Arranges for `_mi_thread_done` to run when a thread that has a heap
    /// exits.
    unsafe fn exit_hook_install();
    unsafe fn exit_hook_remove();
    /// Called when a thread first gets a heap, and with null when it gives the
    /// heap up.
    unsafe fn exit_hook_arm(theap: *mut mi_theap_t);
    fn yield_now();
    fn is_in_threadpool() -> bool {
        false
    }
}

/// `abort` and the optional services. A backend that lacks a service keeps the
/// default, and the core behaves correctly with it (PAL_SPEC.md section 7.3).
pub(crate) trait Services {
    /// False if [`Services::random_buf`] may allocate or take C library
    /// locks, so a thread heap being initialized must seed itself weakly and
    /// reseed once it is usable.
    const RANDOM_BUF_DURING_HEAP_INIT: bool = true;

    fn abort() -> !;

    /// Milliseconds on a monotonic clock, or `None` without one.
    fn clock_now_ms() -> Option<mi_msecs_t> {
        None
    }

    /// False while a system loader lock makes [`Services::random_buf`] unsafe
    /// to call yet, so process init defers one-time reseeding until after
    /// loader attach finishes.
    fn random_buf_ready() -> bool {
        true
    }

    /// Fills `buf` with entropy. On `false` the core uses its weak seed.
    unsafe fn random_buf(_buf: *mut c_void, _buf_len: usize) -> bool {
        false
    }

    /// Writes a nul-terminated diagnostic message.
    unsafe fn out_stderr(_msg: *const c_char) {}

    /// True if `stream` is the C library's `stdout` or `stderr`.
    fn is_stdio_stream(_stream: *mut c_void) -> bool {
        false
    }

    /// False if [`Services::getenv`] must not be called while the process is
    /// still loading.
    const GETENV_DURING_PRELOAD: bool = true;

    /// Copies the value of environment variable `name` into `result`.
    unsafe fn getenv(_name: *const c_char, _result: *mut c_char, _result_size: usize) -> bool {
        false
    }

    /// C `getenv`: the value of `name` in the process environment, or null.
    /// The allocator's own options use [`Services::getenv`] instead.
    unsafe fn c_getenv(_name: *const c_char) -> *const c_char {
        core::ptr::null()
    }

    fn numa_node() -> usize {
        0
    }

    fn numa_node_count() -> usize {
        1
    }

    /// Fills in what the platform knows; the core has set its own counters.
    unsafe fn process_info(_pinfo: *mut mi_process_info_t) {}

    fn set_errno(_err: c_int) {}

    /// C `realpath`: resolves `name` into `resolved`, which the caller sizes
    /// from [`Services::path_max`]. Null on failure.
    unsafe fn realpath(_name: *const c_char, _resolved: *mut c_char) -> *mut c_char {
        core::ptr::null_mut()
    }

    /// The longest path `realpath` produces, or a value below one if unknown.
    fn path_max() -> isize {
        0
    }

    /// The address of C++ `std::get_new_handler`, or null.
    fn cxx_get_new_handler() -> *mut c_void {
        core::ptr::null_mut()
    }

    /// Registers the allocator's `fork` handlers.
    fn register_fork_handlers(
        _prepare: extern "C" fn(),
        _parent: extern "C" fn(),
        _child: extern "C" fn(),
    ) {
    }
}

/// The allocator's mutual-exclusion lock. Locks live in statics and inside
/// allocator metadata, so `INIT` must be a valid unlocked lock that is safe to
/// move before first use.
///
/// # Safety
///
/// `lock` and a successful `try_lock` must grant exclusive ownership until the
/// owner calls `unlock`. No operation may modify the calling thread's `errno`
/// or re-enter the allocator: `free` takes these locks.
pub(crate) unsafe trait RawLock: Sized {
    const INIT: Self;

    fn lock(&self);
    fn try_lock(&self) -> bool;

    /// # Safety
    ///
    /// The calling thread must hold the lock.
    unsafe fn unlock(&self);
}
