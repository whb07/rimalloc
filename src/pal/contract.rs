//! The contract between the allocator core and a platform backend.
//!
//! Each capability is a trait that a backend implements on a zero-sized type.
//! Dispatch is static; the traits exist so that a backend missing an operation
//! fails to compile instead of falling through to a default.

use core::ffi::{CStr, c_int};
use core::fmt;
use core::num::NonZeroUsize;
use core::ptr::NonNull;
#[cfg(all(rimalloc_os_process, any(windows, all(target_os = "linux", not(miri)))))]
use core::sync::atomic::{AtomicU8, Ordering};

use crate::allocator::page::ThreadId;
use crate::allocator::thread_heap::ThreadHeap;

/// Process-level timing and memory counters filled by the platform backend.
#[cfg(rimalloc_os_process)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ProcessInfo {
    pub elapsed: i64,
    pub utime: i64,
    pub stime: i64,
    pub current_rss: usize,
    pub peak_rss: usize,
    pub current_commit: usize,
    pub peak_commit: usize,
    pub page_faults: usize,
}

#[cfg(rimalloc_os_process)]
impl ProcessInfo {
    #[inline]
    fn clamp_msecs(value: i64) -> usize {
        if value <= 0 {
            0
        } else {
            value.min(isize::MAX as i64) as usize
        }
    }

    #[inline]
    pub(crate) fn elapsed_msecs(&self) -> usize {
        Self::clamp_msecs(self.elapsed)
    }

    #[inline]
    pub(crate) fn user_msecs(&self) -> usize {
        Self::clamp_msecs(self.utime)
    }

    #[inline]
    pub(crate) fn system_msecs(&self) -> usize {
        Self::clamp_msecs(self.stime)
    }
}

/// An OS/platform error code returned by a failed PAL memory operation.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OsError(c_int);

impl OsError {
    #[inline(always)]
    pub(crate) const fn new(code: c_int) -> Self {
        Self(code)
    }

    #[cfg(not(any(rimalloc_pal = "hooks", target_os = "none", miri)))]
    #[inline(always)]
    pub(crate) const fn code(self) -> c_int {
        self.0
    }
}

impl fmt::Display for OsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (0x{:x})", self.0, self.0)
    }
}

/// What a backend reports about its memory system.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OsMemConfig {
    pub(crate) page_size: usize,
    pub(crate) large_page_size: usize,
    pub(crate) alloc_granularity: usize,
    pub(crate) virtual_address_bits: usize,
    pub(crate) has_overcommit: bool,
    pub(crate) has_partial_free: bool,
    pub(crate) has_transparent_huge_pages: bool,
}

impl OsMemConfig {
    pub(crate) const DEFAULT: Self = Self {
        page_size: 4096,
        large_page_size: 0,
        alloc_granularity: 4096,
        virtual_address_bits: crate::allocator::config::MAX_VA_BITS,
        has_overcommit: true,
        has_partial_free: false,
        has_transparent_huge_pages: false,
    };
}

/// Whether a memory allocation request commits pages immediately.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CommitMode {
    ReserveOnly,
    Commit,
}

/// Large-page hints pre-filtered by alignment, size, commit mode, and options.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LargePageRequest {
    pub(crate) explicit_hugetlb: bool,
    pub(crate) transparent_huge_pages: bool,
}

/// Bitmask of up to 256 OS NUMA memory nodes (`0..=255`).
///
/// Tracks the memory nodes available to this process (honoring cgroup
/// `cpuset.mems`, OS memory-policy restrictions, and sparse node IDs)
/// without heap allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NumaNodeMask {
    bits: [u64; 4],
}

impl NumaNodeMask {
    /// Empty mask (no nodes set).
    pub(crate) const EMPTY: Self = Self { bits: [0; 4] };
    /// Single-node mask containing only node `0`.
    pub(crate) const SINGLE_ZERO: Self = Self { bits: [1, 0, 0, 0] };

    #[cfg(all(target_os = "linux", rimalloc_os_process, not(miri)))]
    #[inline(always)]
    pub(crate) const fn from_words(bits: [u64; 4]) -> Self {
        Self { bits }
    }

    #[cfg(all(target_os = "linux", rimalloc_os_process, not(miri)))]
    #[inline(always)]
    pub(crate) const fn intersect(self, other: Self) -> Self {
        Self {
            bits: [
                self.bits[0] & other.bits[0],
                self.bits[1] & other.bits[1],
                self.bits[2] & other.bits[2],
                self.bits[3] & other.bits[3],
            ],
        }
    }

    #[inline(always)]
    pub(crate) fn set(&mut self, node: u8) {
        let idx = usize::from(node);
        self.bits[idx / 64] |= 1u64 << (idx % 64);
    }

    #[inline(always)]
    pub(crate) const fn contains(self, node: u8) -> bool {
        let idx = node as usize;
        (self.bits[idx / 64] & (1u64 << (idx % 64))) != 0
    }

    #[inline(always)]
    pub(crate) const fn is_empty(self) -> bool {
        (self.bits[0] | self.bits[1] | self.bits[2] | self.bits[3]) == 0
    }

    #[inline(always)]
    pub(crate) const fn count(self) -> usize {
        self.bits[0].count_ones() as usize
            + self.bits[1].count_ones() as usize
            + self.bits[2].count_ones() as usize
            + self.bits[3].count_ones() as usize
    }

    /// The set node IDs in ascending order.
    #[inline]
    pub(crate) fn iter(self) -> impl Iterator<Item = u8> {
        (0..=u8::MAX).filter(move |&node| self.contains(node))
    }

    /// Returns the `index`-th set node ID in ascending order, if any.
    #[inline]
    pub(crate) fn nth(self, index: usize) -> Option<u8> {
        self.iter().nth(index)
    }

    /// Returns a mask containing at most the first `max_nodes` set bits in
    /// ascending node-ID order.
    #[inline]
    pub(crate) fn truncate_to(self, max_nodes: usize) -> Self {
        let mut out = Self::EMPTY;
        for node in self.iter().take(max_nodes) {
            out.set(node);
        }
        out
    }
}

/// Lazily filled `CPU index -> NUMA node` table, which spares the kernel trap of
/// asking for the node each time.
#[cfg(all(rimalloc_os_process, any(windows, all(target_os = "linux", not(miri)))))]
pub(crate) struct CpuNodeCache([AtomicU8; 1024]);

#[cfg(all(rimalloc_os_process, any(windows, all(target_os = "linux", not(miri)))))]
impl CpuNodeCache {
    const UNSET: u8 = u8::MAX;

    pub(crate) const fn new() -> Self {
        Self([const { AtomicU8::new(Self::UNSET) }; 1024])
    }

    #[inline(always)]
    pub(crate) fn get(&self, cpu: usize) -> Option<usize> {
        let node = self.0.get(cpu)?.load(Ordering::Relaxed);
        (node != Self::UNSET).then_some(usize::from(node))
    }

    /// Records the node of `cpu`, unless either is out of the table's range.
    pub(crate) fn set(&self, cpu: usize, node: usize) {
        if let Some(entry) = self.0.get(cpu)
            && node < usize::from(Self::UNSET)
        {
            entry.store(node as u8, Ordering::Relaxed);
        }
    }
}

/// Parameters for a platform memory mapping request.
///
/// Policy flags and optional placement hints are passed down from the allocator
/// so OS backends remain pure leaf modules with no upward dependency on
/// `allocator::os` or `allocator::options`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OsAllocRequest {
    pub(crate) size: NonZeroUsize,
    pub(crate) try_alignment: NonZeroUsize,
    pub(crate) commit: CommitMode,
    pub(crate) hint: Option<NonNull<u8>>,
    pub(crate) overcommit: bool,
    pub(crate) large_pages: LargePageRequest,
    pub(crate) os_tag: i64,
    /// OS NUMA node this mapping gets a preferred-placement policy for, or
    /// `None` to leave placement to the OS default (first touch).
    pub(crate) numa_node: Option<u8>,
}

/// A successful platform memory allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OsAlloc {
    pub(crate) ptr: NonNull<u8>,
    pub(crate) is_large: bool,
    pub(crate) is_zero: bool,
}

/// Outcome of a successful platform `commit` call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CommitOutcome {
    pub(crate) is_zero: bool,
}

/// Outcome of a successful platform `decommit` call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DecommitOutcome {
    pub(crate) needs_recommit: bool,
}

/// Page protection mode for [`Memory::protect`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PageAccess {
    NoAccess,
    ReadWrite,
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
    /// Total number of thread-local slots.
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

    fn get<const SLOT: usize>() -> *mut u8;
    fn set<const SLOT: usize>(value: *mut u8);

    /// False only while a lazy cold slot has never been set on any thread.
    fn slot_exists<const SLOT: usize>() -> bool {
        true
    }

    /// Performs any one-time TLS slot setup during process initialization.
    fn process_init() {}

    /// Returns what the slots took from the process, at process exit.
    #[cfg(rimalloc_os_process)]
    fn process_done() {}

    /// Unique among live threads, stable for the thread's life, greater than
    /// one, with its low two bits clear, and never
    /// `THREADID_ABANDONED_MAPPED`.
    fn thread_id() -> ThreadId;
}

/// Page-level memory operations.
///
/// The calls a `free` can reach (`free`, `decommit`, `reset`, `protect`) leave
/// `errno` / `LastError` as they found it; an allocation may change it.
pub(crate) trait Memory {
    /// True if the backend honors virtual address placement hints passed to
    /// [`Memory::alloc`].
    const SUPPORTS_ALIGNED_HINT: bool = true;

    /// True if [`Memory::thp_enable`] can do anything, so the core keeps the
    /// accounting that decides when to call it.
    const TRANSPARENT_HUGE_PAGES: bool = false;

    /// True if [`Memory::alloc`] can request explicit OS large pages (e.g.
    /// Linux/Android `MAP_HUGETLB`).
    const EXPLICIT_LARGE_OS_PAGES: bool = false;

    /// True if the backend can reserve uncommitted virtual address space
    /// separately from committing it.
    const HAS_VIRTUAL_RESERVE: bool = true;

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
        crate::allocator::arena::ARENA_MIN_SIZE
    }

    /// Default of the `arena_reserve` option, in bytes: how much address space
    /// an arena reserves at a time.
    const ARENA_RESERVE_BYTES_BY_DEFAULT: usize = 1024 * 1024 * 1024;

    /// Default of the `allow_thp` option: false except on backends that support
    /// transparent huge pages.
    const ALLOW_THP_BY_DEFAULT: bool = false;

    /// Default of the `pagemap_commit` option: true where committing the page
    /// map on demand costs more than committing it up front.
    const PAGEMAP_COMMIT_BY_DEFAULT: bool = false;

    /// Queries host memory geometry and capabilities.
    fn mem_init() -> OsMemConfig;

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

    unsafe fn alloc(req: OsAllocRequest) -> Result<OsAlloc, OsError>;
    unsafe fn free(addr: NonNull<u8>, size: usize) -> Result<(), OsError>;
    unsafe fn commit(start: NonNull<u8>, size: usize) -> Result<CommitOutcome, OsError>;
    unsafe fn decommit(start: NonNull<u8>, size: usize) -> Result<DecommitOutcome, OsError>;
    unsafe fn reset(start: NonNull<u8>, size: usize) -> Result<(), OsError>;

    unsafe fn reuse(_start: NonNull<u8>, _size: usize) -> Result<(), OsError> {
        Ok(())
    }

    unsafe fn protect(start: NonNull<u8>, size: usize, access: PageAccess) -> Result<(), OsError>;

    /// Asks for transparent huge pages on an existing mapping, and on every
    /// mapping made from now on. Best effort.
    unsafe fn thp_enable(_addr: NonNull<u8>, _size: usize) {}

    /// Turns the resident memory of a range into huge pages now. The caller
    /// waits while the kernel copies it, so the range should be small. Best effort.
    unsafe fn thp_collapse(_addr: NonNull<u8>, _size: usize) {}
}

/// Thread lifecycle. A thread's heap is created lazily on its first
/// allocation, so only its exit needs the platform.
pub(crate) trait Threads {
    /// Arranges for `thread_done` to run when a thread that has a heap
    /// exits.
    unsafe fn exit_hook_install();
    #[cfg(rimalloc_os_process)]
    unsafe fn exit_hook_remove();
    /// Called when a thread first gets a heap, and with `None` when it gives
    /// the heap up.
    unsafe fn exit_hook_arm(theap: Option<NonNull<ThreadHeap>>);
    fn yield_now();
    fn is_in_threadpool() -> bool {
        false
    }
}

/// `abort` and the optional services. A backend that lacks a service keeps the
/// default, and the core behaves correctly with it.
pub(crate) trait Services {
    /// False if [`Services::random_buf`] may allocate or take C library
    /// locks, so a thread heap being initialized must seed itself weakly and
    /// reseed once it is usable.
    const RANDOM_BUF_DURING_HEAP_INIT: bool = true;

    fn abort() -> !;

    /// Milliseconds on a monotonic clock, or `None` without one.
    fn clock_now_ms() -> Option<i64> {
        None
    }

    /// Fills `buf` with entropy. On `false` the core uses its weak seed.
    fn random_buf(_buf: &mut [u8]) -> bool {
        false
    }

    /// Writes a diagnostic message slice to the platform diagnostic sink.
    fn write_stderr(_msg: &[u8]) {}

    /// A message naming an instruction-set extension this build was compiled
    /// to use and this CPU lacks, or `None`. The core asks before its first
    /// atomic read-modify-write and stops the process with the message.
    fn missing_cpu_feature() -> Option<&'static str> {
        None
    }

    /// False if [`Services::getenv`] must not be called while the process is
    /// still loading.
    const GETENV_DURING_PRELOAD: bool = true;

    /// Looks up environment variable `name` and copies its value into `result`
    /// without a trailing NUL.
    ///
    /// - `Ok(None)`: the variable is unset (or unavailable).
    /// - `Ok(Some(len))`: the full value was copied into `result[..len]`.
    /// - `Err(())`: the variable is set, but its value does not fit in `result`.
    fn getenv(_name: &CStr, _result: &mut [u8]) -> Result<Option<usize>, ()> {
        Ok(None)
    }

    /// Current executing thread's NUMA node. Must preserve `errno` / `LastError`
    /// because abandoned-page reclaim reaches it from `free()`.
    fn numa_node() -> usize {
        0
    }

    /// Allowed NUMA memory nodes for this process; one node, or none, means that
    /// memory is not split by node. Must preserve `errno` /
    /// `LastError` because lazy initialization can be reached from `free()`.
    fn numa_node_mask() -> NumaNodeMask {
        NumaNodeMask::SINGLE_ZERO
    }

    /// NUMA nodes that have CPUs, or `None` when the platform cannot tell;
    /// every allowed memory node is then taken to have some. Must preserve
    /// `errno` / `LastError`, as for [`Self::numa_node_mask`].
    fn numa_cpu_node_mask() -> Option<NumaNodeMask> {
        None
    }

    /// The node of `candidates` nearest to `node`, or `None` when the platform
    /// has no distances for it. Must preserve `errno` / `LastError`, as for
    /// [`Self::numa_node_mask`].
    fn numa_nearest_node(_node: u8, _candidates: NumaNodeMask) -> Option<u8> {
        None
    }

    /// Fills in what the platform knows on top of the core's counters.
    #[cfg(rimalloc_os_process)]
    fn process_info(pinfo: ProcessInfo) -> ProcessInfo {
        pinfo
    }

    #[cfg(any(test, rimalloc_errno_get))]
    fn get_errno() -> c_int {
        0
    }

    #[cfg(any(test, rimalloc_errno))]
    fn set_errno(_err: c_int) {}

    /// Whether a process here can `fork`. If not, nothing enters the fork gate.
    const HAS_FORK: bool = false;

    /// Registers the allocator's `fork` handlers.
    fn register_fork_handlers(
        _prepare: extern "C" fn(),
        _parent: extern "C" fn(),
        _child: extern "C" fn(),
    ) {
    }

    /// Masks local interrupts/preemption across short two-step atomic bitmap
    /// handoffs where an interrupting handler on the same CPU could otherwise
    /// spin-wait on the cleared bit. A no-op on hosted OSes.
    #[inline(always)]
    fn irq_enter() -> usize {
        0
    }

    /// Restores the state returned by [`Services::irq_enter`].
    #[inline(always)]
    unsafe fn irq_exit(_state: usize) {}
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
