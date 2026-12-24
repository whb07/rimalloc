//! The composed contract between the allocator core and a platform backend.
//!
//! Each capability (`Tls`, `Memory`, `RawLock`, `Threads`, `Services`) is a
//! trait implemented on a zero-sized type; [`Pal`] bundles five parts into one
//! statically dispatched platform. Correctness-critical constants carry no
//! defaults so a backend missing an operation or capability choice fails to
//! compile instead of silently falling back.
//!
//! What a platform may lack is one constant with a default, never a flag next
//! to the functions it governs: [`Memory::TRANSPARENT_HUGE_PAGES`],
//! [`Services::NUMA`], and `Pal::HOSTED` for what only the backends of the
//! hosted `rimalloc` crate need. A platform that leaves them alone has nothing
//! more to implement.
//!
//! `errno` access (`get_errno` / `set_errno`) never enters the contract; it
//! lives in the hosted crate's `src/raw/` C interposition shims.

use core::cell::UnsafeCell;
use core::ffi::{CStr, c_int, c_void};
use core::fmt;
use core::num::NonZeroUsize;
use core::ptr::NonNull;
use core::sync::atomic::AtomicU32;

/// Process-level timing and memory counters filled by hosted platform backends.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcessInfo {
    pub elapsed: i64,
    pub utime: i64,
    pub stime: i64,
    pub current_rss: usize,
    pub peak_rss: usize,
    pub current_commit: usize,
    pub peak_commit: usize,
    pub page_faults: usize,
}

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
pub struct OsError(c_int);

impl OsError {
    /// Out-of-memory error code (`ENOMEM`).
    pub const ENOMEM: Self = Self(12);
    /// Unsupported operation error code (`ENOSYS`).
    pub const ENOSYS: Self = Self(38);

    /// Wraps a raw platform error code.
    #[inline(always)]
    pub const fn new(code: c_int) -> Self {
        Self(code)
    }

    /// Returns the raw platform error code.
    #[inline(always)]
    pub const fn code(self) -> c_int {
        self.0
    }
}

impl fmt::Display for OsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (0x{:x})", self.0, self.0)
    }
}

/// Fixed 8-byte, 8-byte-aligned, zero-initialized storage backing allocator
/// locks.
///
/// Keeping lock storage a fixed concrete type lets `Subproc`, `HeapMeta`,
/// `Tld`, and `ReentrantOnce` remain non-generic while supporting both 32-bit
/// atomic locks (futex, `os_unfair_lock`, `WaitLock`, `SpinLock`) and
/// pointer-sized native OS locks (`SRWLOCK`).
#[repr(C, align(8))]
pub struct LockWord(UnsafeCell<[u32; 2]>);

// SAFETY: mutual exclusion is enforced by the `RawLock` implementation that
// operates on this word.
unsafe impl Send for LockWord {}
// SAFETY: concurrent access to `LockWord` is synchronized by `RawLock`.
unsafe impl Sync for LockWord {}

impl LockWord {
    /// Zero-initialized unlocked state, valid for statics and moving before
    /// first use.
    #[inline(always)]
    pub const fn new() -> Self {
        Self(UnsafeCell::new([0, 0]))
    }

    /// Views the leading 32 bits as an [`AtomicU32`].
    ///
    /// # Safety
    /// The caller's [`RawLock`] implementation must access this `LockWord`
    /// exclusively through `AtomicU32` operations on these 4 bytes.
    #[inline(always)]
    pub unsafe fn as_atomic_u32(&self) -> &AtomicU32 {
        // SAFETY: `self.0` is 8-byte aligned (>= 4), initialized to `[0, 0]`,
        // and the caller guarantees exclusive `AtomicU32` access discipline.
        unsafe { AtomicU32::from_ptr(self.0.get().cast::<u32>()) }
    }

    /// Raw pointer to the 8-byte, 8-aligned lock storage (for native OS lock
    /// primitives such as Windows `SRWLOCK`).
    #[inline(always)]
    pub fn as_mut_ptr(&self) -> *mut c_void {
        self.0.get().cast::<c_void>()
    }
}

impl Default for LockWord {
    #[inline(always)]
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for LockWord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LockWord").finish_non_exhaustive()
    }
}

/// Where the allocator's memory comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemorySource {
    /// Only from regions donated via `add_region`: [`Memory::alloc`] can never
    /// succeed.
    Donated,
    /// From [`Memory::alloc`], which always returns committed memory.
    Committed,
    /// From [`Memory::alloc`], which can also reserve address space
    /// ([`CommitMode::ReserveOnly`]) for [`Memory::commit`] to back later.
    Reservable,
}

impl MemorySource {
    /// Whether [`Memory::alloc`] can succeed.
    #[inline(always)]
    pub const fn has_os_alloc(self) -> bool {
        !matches!(self, Self::Donated)
    }

    /// Whether address space can be reserved separately from committing it.
    #[inline(always)]
    pub const fn can_reserve(self) -> bool {
        matches!(self, Self::Reservable)
    }
}

/// Platform defaults of the options whose best value depends on the platform.
/// An environment variable or a `Config` setter still overrides them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OptionDefaults {
    arena_reserve: usize,
    arena_max_object_size: usize,
    allow_thp: bool,
    page_map_commit: bool,
}

impl OptionDefaults {
    /// Defaults for a hosted process: 1 GiB arenas, objects of up to 2 GiB in
    /// them, no transparent huge pages, and a page map committed on demand.
    pub const DEFAULT: Self = Self {
        arena_reserve: 1024 * 1024 * 1024,
        arena_max_object_size: 2 * 1024 * 1024 * 1024,
        allow_thp: false,
        page_map_commit: false,
    };

    /// Sets how much address space an arena reserves at a time, in bytes (`0`
    /// never reserves an arena).
    #[must_use]
    pub const fn with_arena_reserve(mut self, bytes: usize) -> Self {
        self.arena_reserve = bytes;
        self
    }

    /// Sets the largest object served from an arena, in bytes. A larger one is
    /// mapped directly and goes back through [`Memory::free`] when it is freed.
    #[must_use]
    pub const fn with_arena_max_object_size(mut self, bytes: usize) -> Self {
        self.arena_max_object_size = bytes;
        self
    }

    /// Sets whether transparent huge pages are used where the platform has them.
    #[must_use]
    pub const fn with_allow_thp(mut self, allow: bool) -> Self {
        self.allow_thp = allow;
        self
    }

    /// Sets whether the whole page map is committed at start-up.
    #[must_use]
    pub const fn with_page_map_commit(mut self, commit: bool) -> Self {
        self.page_map_commit = commit;
        self
    }

    /// Returns how much address space an arena reserves at a time, in bytes.
    #[inline(always)]
    pub const fn arena_reserve(self) -> usize {
        self.arena_reserve
    }

    /// Returns the largest object served from an arena, in bytes.
    #[inline(always)]
    pub const fn arena_max_object_size(self) -> usize {
        self.arena_max_object_size
    }

    /// Returns `true` if transparent huge pages are used where available.
    #[inline(always)]
    pub const fn allow_thp(self) -> bool {
        self.allow_thp
    }

    /// Returns `true` if the whole page map is committed at start-up.
    #[inline(always)]
    pub const fn page_map_commit(self) -> bool {
        self.page_map_commit
    }
}

/// Transparent huge page requests, all best effort. Both take a range of memory
/// this allocator manages.
#[derive(Clone, Copy, Debug)]
pub struct HugePageOps {
    /// Asks for huge pages on an existing mapping.
    pub enable: unsafe fn(NonNull<u8>, usize),
    /// Turns the resident memory of a range into huge pages now. The caller
    /// waits while the kernel copies it, so the range should be small.
    pub collapse: unsafe fn(NonNull<u8>, usize),
}

/// What a platform knows about NUMA nodes.
///
/// Every function must preserve `errno` / `LastError`: abandoned-page reclaim
/// and lazy initialization reach them from `free()`.
#[derive(Clone, Copy, Debug)]
pub struct NumaOps {
    /// The calling thread's current node.
    pub current_node: fn() -> usize,
    /// The nodes this process may allocate memory on. One node, or none, means
    /// that memory is not split by node.
    pub nodes: fn() -> NumaNodeMask,
    /// The nodes that have CPUs, or `None` when the platform cannot tell; every
    /// allowed memory node is then taken to have some.
    pub cpu_nodes: fn() -> Option<NumaNodeMask>,
    /// The node of the mask nearest to the given node, or `None` when the
    /// platform has no distances for it.
    pub nearest_node: fn(u8, NumaNodeMask) -> Option<u8>,
}

impl NumaOps {
    /// A machine whose memory is not split by node.
    pub const SINGLE_NODE: Self = Self {
        current_node: || 0,
        nodes: || NumaNodeMask::SINGLE_ZERO,
        cpu_nodes: || None,
        nearest_node: |_, _| None,
    };
}

/// What only the backends of the hosted `rimalloc` crate need from the core, or
/// tell it. Not for embedders: [`Self::NONE`] is right for them.
#[doc(hidden)]
#[derive(Clone, Copy, Debug)]
pub struct HostHooks {
    /// True when the cold thread slots (`THREAD_LOCALS`, `RECURSE`) are keys
    /// created on first non-null write (Darwin, Windows, Android) and must not
    /// be touched while the process is still preloading.
    pub lazy_cold_slots: bool,
    /// Releases the OS keys behind the thread slots, at destructive teardown.
    pub release_thread_slots: fn(),
    /// Removes the thread exit hook, at destructive teardown.
    pub remove_exit_hook: fn(),
    /// True if [`Services::random_buf`] cannot run while a thread heap is
    /// being initialized (macOS): it is seeded weakly, and the main thread's
    /// heap is reseeded afterwards.
    pub random_after_init: bool,
    /// A message naming an instruction-set extension this build requires that
    /// the CPU lacks, or `None`. Asked before the first atomic operation.
    pub missing_cpu_feature: fn() -> Option<&'static str>,
    /// Fills in the resident-set and CPU-time counters the OS reports.
    pub process_info: fn(ProcessInfo) -> ProcessInfo,
    /// Registers `pthread_atfork`-style `prepare`, `parent` and `child`
    /// handlers.
    pub register_fork_handlers: fn(extern "C" fn(), extern "C" fn(), extern "C" fn()),
}

impl HostHooks {
    /// No hook, and nothing to work around.
    pub const NONE: Self = Self {
        lazy_cold_slots: false,
        release_thread_slots: || {},
        remove_exit_hook: || {},
        random_after_init: false,
        missing_cpu_feature: || None,
        process_info: |pinfo| pinfo,
        register_fork_handlers: |_, _, _| {},
    };
}

/// Runtime memory geometry and virtual-memory capabilities reported by
/// [`Memory::mem_config`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemConfig {
    page_size: usize,
    large_page_size: usize,
    alloc_granularity: usize,
    virtual_address_bits: usize,
    address_base: usize,
    address_span: usize,
    min_arena_size: usize,
    flags: u8,
}

impl MemConfig {
    const FLAG_CAN_DECOMMIT: u8 = 1 << 0;
    const FLAG_OVERCOMMIT: u8 = 1 << 1;
    const FLAG_PARTIAL_FREE: u8 = 1 << 2;
    const FLAG_THP: u8 = 1 << 3;

    #[inline(always)]
    const fn set_flag(mut self, mask: u8, enabled: bool) -> Self {
        if enabled {
            self.flags |= mask;
        } else {
            self.flags &= !mask;
        }
        self
    }

    /// Default hosted 4 KiB-page memory configuration.
    pub const DEFAULT: Self = Self::new(4096, 4096, crate::allocator::config::MAX_VA_BITS)
        .with_can_decommit(true)
        .with_overcommit(true);

    /// Creates a new configuration with explicit page size, allocation
    /// granularity, and virtual address width (with conservative defaults for
    /// optional capabilities).
    #[must_use]
    pub const fn new(
        page_size: usize,
        alloc_granularity: usize,
        virtual_address_bits: usize,
    ) -> Self {
        let address_span = if virtual_address_bits < usize::BITS as usize {
            1usize << virtual_address_bits
        } else {
            usize::MAX
        };
        Self {
            page_size,
            large_page_size: 0,
            alloc_granularity,
            virtual_address_bits,
            address_base: 0,
            address_span,
            min_arena_size: crate::allocator::arena::ARENA_MIN_SIZE,
            flags: 0,
        }
    }

    /// Sets the explicit OS large page size in bytes (`0` disables large pages).
    #[must_use]
    pub const fn with_large_page_size(mut self, large_page_size: usize) -> Self {
        self.large_page_size = large_page_size;
        self
    }

    /// Sets the addressable memory range `[address_base, address_base + address_span)`.
    #[must_use]
    pub const fn with_address_range(mut self, address_base: usize, address_span: usize) -> Self {
        self.address_base = address_base;
        self.address_span = address_span;
        self
    }

    /// Sets the minimum arena size in bytes.
    #[must_use]
    pub const fn with_min_arena_size(mut self, min_arena_size: usize) -> Self {
        self.min_arena_size = min_arena_size;
        self
    }

    /// Sets whether the platform supports decommitting pages.
    #[must_use]
    pub const fn with_can_decommit(self, can_decommit: bool) -> Self {
        self.set_flag(Self::FLAG_CAN_DECOMMIT, can_decommit)
    }

    /// Sets whether the platform overcommits virtual memory by default.
    #[must_use]
    pub const fn with_overcommit(self, has_overcommit: bool) -> Self {
        self.set_flag(Self::FLAG_OVERCOMMIT, has_overcommit)
    }

    /// Sets whether the platform can unmap/free sub-ranges of an allocation.
    #[must_use]
    pub const fn with_partial_free(self, has_partial_free: bool) -> Self {
        self.set_flag(Self::FLAG_PARTIAL_FREE, has_partial_free)
    }

    /// Sets whether the platform supports transparent huge pages.
    #[must_use]
    pub const fn with_transparent_huge_pages(self, has_transparent_huge_pages: bool) -> Self {
        self.set_flag(Self::FLAG_THP, has_transparent_huge_pages)
    }

    /// Checks the geometry the allocator relies on, returning the rule that
    /// fails:
    ///
    /// - `page_size` is a power of two from 4 KiB to 64 KiB (the arena slice
    ///   size, the unit in which commit state is tracked);
    /// - `alloc_granularity` is a power of two, at least `page_size`;
    /// - `large_page_size` is zero or a power of two, at least `page_size`;
    /// - `virtual_address_bits` is from 16 to the architecture's maximum (47 on
    ///   x86-64, otherwise 48);
    /// - `address_base` is a multiple of 64 KiB and `address_span` is from `1`
    ///   to `2^virtual_address_bits`;
    /// - `min_arena_size` is a multiple of 64 KiB, at least 128 KiB, and above
    ///   32 MiB a multiple of 32 MiB.
    ///
    /// The allocator checks the value [`Memory::mem_config`] returns once, when
    /// it first reads it, and aborts with this message if it is invalid. A
    /// platform with constant geometry can check at compile time:
    /// `const _: () = assert!(CONFIG.validate().is_ok());`.
    pub const fn validate(&self) -> Result<(), &'static str> {
        use crate::allocator::config::{ARENA_MIN_SIZE, ARENA_SLICE_SIZE, MAX_VA_BITS};

        if !self.page_size.is_power_of_two()
            || self.page_size < 4096
            || self.page_size > ARENA_SLICE_SIZE
        {
            return Err("page_size must be a power of two from 4 KiB to 64 KiB");
        }
        if !self.alloc_granularity.is_power_of_two() || self.alloc_granularity < self.page_size {
            return Err("alloc_granularity must be a power of two, at least page_size");
        }
        if self.large_page_size != 0
            && (!self.large_page_size.is_power_of_two() || self.large_page_size < self.page_size)
        {
            return Err("large_page_size must be zero or a power of two, at least page_size");
        }
        if self.virtual_address_bits < 16 || self.virtual_address_bits > MAX_VA_BITS {
            return Err("virtual_address_bits must be from 16 to the architecture's maximum");
        }
        if !self.address_base.is_multiple_of(ARENA_SLICE_SIZE) {
            return Err("address_base must be a multiple of 64 KiB");
        }
        let max_span = 1usize << self.virtual_address_bits;
        if self.address_span == 0 || self.address_span > max_span {
            return Err("address_span must be from 1 to 2^virtual_address_bits");
        }
        if self.min_arena_size < 2 * ARENA_SLICE_SIZE
            || !self.min_arena_size.is_multiple_of(ARENA_SLICE_SIZE)
            || (self.min_arena_size > ARENA_MIN_SIZE
                && !self.min_arena_size.is_multiple_of(ARENA_MIN_SIZE))
        {
            return Err(
                "min_arena_size must be a multiple of 64 KiB, at least 128 KiB, and above 32 MiB a multiple of 32 MiB",
            );
        }
        Ok(())
    }

    /// Returns the OS page size in bytes.
    #[inline(always)]
    pub const fn page_size(self) -> usize {
        self.page_size
    }

    /// Returns the explicit OS large page size in bytes (`0` if unsupported).
    #[inline(always)]
    pub const fn large_page_size(self) -> usize {
        self.large_page_size
    }

    /// Returns the OS allocation granularity in bytes.
    #[inline(always)]
    pub const fn alloc_granularity(self) -> usize {
        self.alloc_granularity
    }

    /// Returns the number of addressable virtual address bits.
    #[inline(always)]
    pub const fn virtual_address_bits(self) -> usize {
        self.virtual_address_bits
    }

    /// Returns the lowest addressable byte covered by the page map.
    #[inline(always)]
    pub const fn address_base(self) -> usize {
        self.address_base
    }

    /// Returns the addressable span in bytes starting at [`Self::address_base`].
    #[inline(always)]
    pub const fn address_span(self) -> usize {
        self.address_span
    }

    /// Returns the minimum arena size in bytes.
    #[inline(always)]
    pub const fn min_arena_size(self) -> usize {
        self.min_arena_size
    }

    /// Returns `true` if the platform supports decommitting pages.
    #[inline(always)]
    pub const fn can_decommit(self) -> bool {
        (self.flags & Self::FLAG_CAN_DECOMMIT) != 0
    }

    /// Returns `true` if the platform overcommits virtual memory.
    #[inline(always)]
    pub const fn has_overcommit(self) -> bool {
        (self.flags & Self::FLAG_OVERCOMMIT) != 0
    }

    /// Returns `true` if the platform supports unmapping sub-ranges of a mapping.
    #[inline(always)]
    pub const fn has_partial_free(self) -> bool {
        (self.flags & Self::FLAG_PARTIAL_FREE) != 0
    }

    /// Returns `true` if the platform supports transparent huge pages.
    #[inline(always)]
    pub const fn has_transparent_huge_pages(self) -> bool {
        (self.flags & Self::FLAG_THP) != 0
    }
}

/// Whether a memory allocation request commits pages immediately.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitMode {
    /// Reserve virtual address space without committing backing storage.
    ReserveOnly,
    /// Reserve and commit readable/writable backing storage immediately.
    Commit,
}

/// Large-page hints pre-filtered by alignment, size, commit mode, and options.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LargePageRequest {
    /// Request explicit OS large pages (e.g. `MAP_HUGETLB`).
    pub explicit_hugetlb: bool,
    /// Request transparent huge pages on the new mapping. Set only once the
    /// allocator has started to use [`HugePageOps::enable`].
    pub transparent_huge_pages: bool,
}

/// Bitmask of up to 256 OS NUMA memory nodes (`0..=255`).
///
/// Tracks the memory nodes available to this process (honoring cgroup
/// `cpuset.mems`, OS memory-policy restrictions, and sparse node IDs)
/// without heap allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NumaNodeMask {
    bits: [u64; 4],
}

impl NumaNodeMask {
    /// Empty mask (no nodes set).
    pub const EMPTY: Self = Self { bits: [0; 4] };
    /// Single-node mask containing only node `0`.
    pub const SINGLE_ZERO: Self = Self { bits: [1, 0, 0, 0] };

    /// The mask whose word `i` holds nodes `64 * i..64 * i + 64`, lowest bit first.
    #[inline(always)]
    pub const fn from_words(bits: [u64; 4]) -> Self {
        Self { bits }
    }

    /// The nodes in both masks.
    #[must_use]
    #[inline(always)]
    pub const fn intersect(self, other: Self) -> Self {
        Self {
            bits: [
                self.bits[0] & other.bits[0],
                self.bits[1] & other.bits[1],
                self.bits[2] & other.bits[2],
                self.bits[3] & other.bits[3],
            ],
        }
    }

    /// Adds `node`.
    #[inline(always)]
    pub fn set(&mut self, node: u8) {
        let idx = usize::from(node);
        self.bits[idx / 64] |= 1u64 << (idx % 64);
    }

    /// Whether `node` is in the mask.
    #[inline(always)]
    pub const fn contains(self, node: u8) -> bool {
        let idx = node as usize;
        (self.bits[idx / 64] & (1u64 << (idx % 64))) != 0
    }

    /// Whether the mask has no nodes.
    #[inline(always)]
    pub const fn is_empty(self) -> bool {
        (self.bits[0] | self.bits[1] | self.bits[2] | self.bits[3]) == 0
    }

    /// The number of nodes in the mask.
    #[inline(always)]
    pub const fn count(self) -> usize {
        self.bits[0].count_ones() as usize
            + self.bits[1].count_ones() as usize
            + self.bits[2].count_ones() as usize
            + self.bits[3].count_ones() as usize
    }

    /// The set node IDs in ascending order.
    #[inline]
    pub fn iter(self) -> impl Iterator<Item = u8> {
        (0..=u8::MAX).filter(move |&node| self.contains(node))
    }

    /// Returns the `index`-th set node ID in ascending order, if any.
    #[inline]
    pub fn nth(self, index: usize) -> Option<u8> {
        self.iter().nth(index)
    }

    /// Returns a mask containing at most the first `max_nodes` set bits in
    /// ascending node-ID order.
    #[must_use]
    #[inline]
    pub fn truncate_to(self, max_nodes: usize) -> Self {
        let mut out = Self::EMPTY;
        for node in self.iter().take(max_nodes) {
            out.set(node);
        }
        out
    }
}

/// Parameters for a platform memory mapping request.
///
/// Policy flags and optional placement hints are passed down from the allocator
/// so OS backends remain pure leaf modules with no upward dependency on
/// `allocator::os` or `allocator::options`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OsAllocRequest {
    /// Requested mapping length in bytes: a multiple of the page size, not
    /// necessarily of the allocation granularity.
    pub size: NonZeroUsize,
    /// Desired alignment hint in bytes (power of two).
    pub try_alignment: NonZeroUsize,
    /// Whether pages should be committed immediately or reserved only.
    pub commit: CommitMode,
    /// Optional preferred virtual address hint.
    pub hint: Option<NonNull<u8>>,
    /// Whether the platform overcommits virtual memory.
    pub overcommit: bool,
    /// Large-page hints for this mapping.
    pub large_pages: LargePageRequest,
    /// Platform-specific memory tag (e.g. Darwin `VM_MAKE_TAG`).
    pub os_tag: i64,
    /// OS NUMA node this mapping gets a preferred-placement policy for, or
    /// `None` to leave placement to the OS default (first touch).
    pub numa_node: Option<u8>,
}

/// A successful platform memory allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OsAlloc {
    /// Base pointer of the newly mapped range.
    pub ptr: NonNull<u8>,
    /// True if backed by explicit OS large pages.
    pub is_large: bool,
    /// True if every byte of the range is guaranteed zero-initialized. For a
    /// [`CommitMode::ReserveOnly`] range this promises that every byte reads
    /// zero once it is first committed, whatever that `commit` reports; a
    /// platform that commits recycled memory must say `false`.
    pub is_zero: bool,
}

/// Outcome of a successful platform `commit` call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommitOutcome {
    /// True if the committed range is guaranteed zero-initialized.
    pub is_zero: bool,
}

/// Outcome of a successful platform `decommit` call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecommitOutcome {
    /// True if a subsequent [`Memory::commit`] is required before accessing the range.
    pub needs_recommit: bool,
}

/// Page protection mode for [`Memory::protect`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageAccess {
    /// Neither readable nor writable (`PROT_NONE` / `PAGE_NOACCESS`).
    NoAccess,
    /// Readable and writable (`PROT_READ | PROT_WRITE` / `PAGE_READWRITE`).
    ReadWrite,
}

/// The words of per-thread allocator state, as [`Tls`] slot indices.
#[derive(Debug)]
pub struct ThreadSlot;

impl ThreadSlot {
    /// Default thread heap (this thread's heap in the main heap). Starts as
    /// the empty-heap sentinel unless [`Tls::INIT_AS_NULL`].
    pub const THEAP_DEFAULT: usize = 0;
    /// Most recently used thread heap. Starts like `THEAP_DEFAULT`.
    pub const THEAP_CACHED: usize = 1;
    /// Dynamic thread-local table. Starts as the empty table unless
    /// [`Tls::INIT_AS_NULL`].
    pub const THREAD_LOCALS: usize = 2;
    /// Diagnostic output recursion flag. Starts zero.
    pub const RECURSE: usize = 3;
    /// Total number of thread-local slots.
    pub const COUNT: usize = 4;
}

/// Per-thread state and thread identity.
///
/// # Safety
///
/// Implementations must uphold [`Pal`] obligations 1, 2, 5, and 6:
/// - `get` and `set` move raw words without allocating, locking, re-entering
///   the allocator (including on first access and during thread teardown), or
///   modifying `errno` / `LastError`.
/// - `thread_id` is unique among live threads, stable for the thread's life,
///   greater than one, with its low two bits clear, and never equal to
///   `4` (`THREADID_ABANDONED_MAPPED`).
/// - After a multi-threaded `fork(2)`, a child thread that reuses a vanished
///   parent thread's ID will alias surviving pages stamped with that ID (see
///   [`Allocator::fork_child`](crate::Allocator::fork_child)).
pub unsafe trait Tls: 'static {
    /// True if every slot starts null. When false, `THEAP_DEFAULT`,
    /// `THEAP_CACHED` and `THREAD_LOCALS` start as their sentinels and the
    /// core never stores null in them. The sentinels are not public, so only
    /// the hosted crate can choose false.
    #[doc(hidden)]
    const INIT_AS_NULL: bool = true;

    /// Reads word `SLOT` of the calling thread's TLS state.
    ///
    /// The allocator calls this and [`Self::thread_id`] before anything of the
    /// platform is initialized (the first allocation reads the thread's heap
    /// slot to find that nothing is). A slot that needs setup, for example in
    /// [`Threads::exit_hook_install`], reads as null until then.
    fn get<const SLOT: usize>() -> *mut u8;
    /// Writes word `SLOT` of the calling thread's TLS state. A warning about an
    /// invalid option writes [`ThreadSlot::RECURSE`] before that setup.
    fn set<const SLOT: usize>(value: *mut u8);

    /// Unique among live threads, stable for the thread's life, greater than
    /// one, with its low two bits clear, and never `4`.
    ///
    /// Must preserve `errno` / `LastError`.
    fn thread_id() -> NonZeroUsize;
}

/// Page-level memory operations.
///
/// # Safety
///
/// Implementations must uphold [`Pal`] obligations 4, 5, 6, and 8:
/// - `mem_config` returns the same value on every call, and that value passes
///   [`MemConfig::validate`].
/// - Every range from `alloc` (or donated via `add_region`) is exclusively the
///   allocator's until freed, aligned to at least `mem_config().page_size()`,
///   and reports `is_zero` truthfully.
/// - Every range from `alloc` lies in the addresses the page map covers: below
///   `2^virtual_address_bits`, or in the address range of a platform with
///   [`Self::ADDRESS_BASE`]. Memory outside it cannot be used.
/// - Operations reachable from `free` (`free`, `decommit`, `reset`, `protect`)
///   leave `errno` / `LastError` unchanged.
/// - No method allocates from this allocator or unwinds.
pub unsafe trait Memory: 'static {
    /// Whether memory comes from [`Self::alloc`] or only from donated regions,
    /// and whether it can be reserved before it is committed.
    const SOURCE: MemorySource;

    /// True if pointers this allocator did not allocate can reach it.
    /// Pointer-to-page lookups then validate against the page map.
    const FOREIGN_POINTERS: bool;

    /// True if the page map covers `[mem_config().address_base(),
    /// address_base + address_span)` instead of `[0, 2^va_bits)`.
    const ADDRESS_BASE: bool;

    /// How to ask for transparent huge pages, if the platform has them.
    /// [`MemConfig::has_transparent_huge_pages`] tells whether this host does.
    const TRANSPARENT_HUGE_PAGES: Option<HugePageOps> = None;

    /// Platform defaults of the allocator's options.
    const OPTION_DEFAULTS: OptionDefaults = OptionDefaults::DEFAULT;

    /// Queries host/embedder memory geometry and capabilities.
    fn mem_config() -> MemConfig;

    /// Maps `req.size` bytes. The hint, the alignment and the large-page and
    /// NUMA requests are wishes a platform may ignore.
    ///
    /// # Safety
    /// Called only by the allocator core according to [`Pal`] obligations.
    unsafe fn alloc(req: OsAllocRequest) -> Result<OsAlloc, OsError>;

    /// Releases a range [`Self::alloc`] returned. Never called when
    /// [`Self::SOURCE`] is [`MemorySource::Donated`]: donated regions are not
    /// freed.
    ///
    /// # Safety
    /// `addr..addr + size` must be a live range returned by [`Self::alloc`].
    unsafe fn free(addr: NonNull<u8>, size: usize) -> Result<(), OsError>;

    /// Makes a reserved or decommitted range readable and writable. It is not
    /// called on a page that is already committed.
    ///
    /// # Safety
    /// `start..start + size` must lie inside a range returned by [`Self::alloc`].
    unsafe fn commit(start: NonNull<u8>, size: usize) -> Result<CommitOutcome, OsError>;

    /// # Safety
    /// `start..start + size` must lie inside a range returned by [`Self::alloc`].
    unsafe fn decommit(start: NonNull<u8>, size: usize) -> Result<DecommitOutcome, OsError>;

    /// # Safety
    /// `start..start + size` must lie inside a range returned by [`Self::alloc`].
    unsafe fn reset(start: NonNull<u8>, size: usize) -> Result<(), OsError>;

    /// # Safety
    /// `start..start + size` must lie inside a range returned by [`Self::alloc`].
    unsafe fn reuse(_start: NonNull<u8>, _size: usize) -> Result<(), OsError> {
        Ok(())
    }

    /// Changes the access to a committed range. Refusing `NoAccess` only leaves
    /// a guard page out; restoring `ReadWrite` afterwards should succeed, and
    /// if it fails the allocator quarantines the affected block or arena slices
    /// rather than recycling still-protected memory.
    ///
    /// # Safety
    /// `start..start + size` must lie inside a range returned by [`Self::alloc`].
    unsafe fn protect(start: NonNull<u8>, size: usize, access: PageAccess) -> Result<(), OsError>;
}

/// Stateless mutual-exclusion lock operating on [`LockWord`].
///
/// # Safety
///
/// Implementations must uphold [`Pal`] obligations 5, 6, and 10:
/// - `lock` and a successful `try_lock` grant exclusive ownership of `word`
///   until the owner calls `unlock`.
/// - No operation modifies `errno` / `LastError`, allocates, or unwinds.
/// - A waiter in `lock` lets the lock holder make progress.
pub unsafe trait RawLock: 'static {
    /// Acquires `word`, blocking or yielding until exclusive ownership is held.
    fn lock(word: &LockWord);
    /// Attempts to acquire `word` without blocking; returns `true` if acquired.
    fn try_lock(word: &LockWord) -> bool;

    /// Releases `word`.
    ///
    /// # Safety
    /// The calling thread must currently hold `word`.
    unsafe fn unlock(word: &LockWord);
}

/// Thread teardown lifecycle and scheduling yield.
///
/// The exit hook methods default to no-ops for platforms whose embedder calls
/// [`Allocator::thread_exit`](crate::Allocator::thread_exit) explicitly on
/// thread teardown.
///
/// # Safety
///
/// Implementations must uphold [`Pal`] obligations 3, 6, and 10:
/// - The exit callback installed via `exit_hook_install` (or explicit
///   `thread_exit` for manual-exit platforms) runs on every thread that has
///   called the allocator, before its TLS storage is freed or reused.
/// - No method allocates from this allocator or unwinds.
pub unsafe trait Threads: 'static {
    /// Installs `on_exit` to be invoked with the opaque armed token when an
    /// initialized thread exits. A platform whose thread slots need setup does
    /// it here too.
    ///
    /// # Safety
    /// Called once during process initialization.
    unsafe fn exit_hook_install(_on_exit: unsafe extern "C" fn(*mut c_void)) {}

    /// Arms (`Some(token)`) or disarms (`None`) the calling thread's exit hook.
    ///
    /// # Safety
    /// `token`, when `Some`, remains valid until the calling thread exits or
    /// re-arms/disarms the hook.
    unsafe fn exit_hook_arm(_token: Option<NonNull<c_void>>) {}

    /// Hints the scheduler to let another runnable thread proceed.
    fn yield_now();

    /// Whether the calling thread is a managed thread-pool worker (for example,
    /// a Windows thread-pool thread), selecting tighter full-page retention and
    /// abandoned-page reclaim heuristics.
    #[inline(always)]
    fn is_in_threadpool() -> bool {
        false
    }
}

/// Process abort and optional platform services.
///
/// # Safety
///
/// Implementations must uphold [`Pal`] obligations 5, 6, 7, and 8:
/// - No method allocates from this allocator or unwinds.
/// - `clock_now_ms`, `write_stderr`, and `NUMA` leave `errno` / `LastError`
///   unchanged.
/// - `getenv` returns `Ok(None)` when the process runs with elevated privilege
///   (`AT_SECURE`, `issetugid`).
pub unsafe trait Services: 'static {
    /// What the platform knows about NUMA nodes; by default, that there is one.
    const NUMA: NumaOps = NumaOps::SINGLE_NODE;

    /// Whether a process here can `fork`. If not, nothing enters the fork gate,
    /// and [`Allocator::fork_prepare`](crate::Allocator::fork_prepare) does not
    /// compile.
    const HAS_FORK: bool = false;

    /// Aborts execution abnormally without unwinding.
    fn abort() -> !;

    /// Monotonic clock reading in milliseconds, or `None` without one.
    ///
    /// Must preserve `errno` / `LastError`: arena purge scheduling calls it
    /// from `free()`.
    fn clock_now_ms() -> Option<u64> {
        None
    }

    /// Fills `buf` with entropy and returns `true`, or `false` to keep the
    /// allocator's weak seed.
    fn random_buf(_buf: &mut [u8]) -> bool {
        false
    }

    /// Writes a diagnostic message slice to the platform diagnostic sink.
    ///
    /// Must preserve `errno` / `LastError`.
    fn write_stderr(_msg: &[u8]) {}

    /// Looks up environment variable `name` and copies its value into `result`
    /// without a trailing NUL. The allocator passes option names in lower case
    /// (`rimalloc_purge_delay`), so the lookup must ignore ASCII case to find
    /// `RIMALLOC_PURGE_DELAY`.
    ///
    /// - `Ok(None)`: the variable is unset, unavailable or suppressed.
    /// - `Ok(Some(len))`: the full value was copied into `result[..len]`.
    /// - `Err(())`: the variable is set, but its value does not fit in `result`.
    ///
    /// **Security obligation (Pal obligation 7):** must return `Ok(None)` when
    /// the process runs in secure-execution mode (`AT_SECURE`, `issetugid`).
    #[allow(clippy::result_unit_err)]
    fn getenv(_name: &CStr, _result: &mut [u8]) -> Result<Option<usize>, ()> {
        Ok(None)
    }
}

/// Complete statically dispatched platform contract bundling the five parts.
///
/// # Safety
///
/// An implementation must uphold all eleven platform obligations:
///
/// 1. [`Tls::get`] and [`Tls::set`] move raw words. They never allocate, lock,
///    or re-enter the allocator, including on a thread's first access and
///    during its teardown.
/// 2. [`Tls::thread_id`] is unique among live threads, stable for the thread's
///    life, greater than one, with its low two bits clear, and never equal to
///    `4` (`THREADID_ABANDONED_MAPPED`).
/// 3. The thread exit hook (or explicit `thread_exit`) runs on any thread that
///    has called the allocator, before its TLS storage is freed or reused.
/// 4. Every range returned by [`Memory::alloc`] or donated via `add_region` is
///    exclusively the allocator's until freed, is aligned to at least
///    `mem_config().page_size()`, and reports `is_zero` truthfully.
/// 5. The calls a `free` can reach ([`Memory::free`], [`Memory::decommit`],
///    [`Memory::reset`], [`Memory::protect`], every [`RawLock`] and [`Tls`]
///    operation, [`Services::clock_now_ms`], [`Services::write_stderr`], and
///    [`Services::NUMA`]) leave `errno` / `LastError` as found.
/// 6. No part allocates from this allocator, and no part unwinds.
/// 7. [`Services::getenv`] returns `Ok(None)` when the process runs with elevated
///    privilege (`AT_SECURE`, `issetugid`).
/// 8. The allocator holds its own locks while calling [`Memory`] and
///    [`Services`]. Code that holds a lock those callbacks take must not call
///    the allocator.
/// 9. A context that can interrupt a task and cannot yield back to it (hard
///    IRQ, softirq, NMI) calls only the `try_*_atomic` entry points, on a
///    context no interrupted call is using.
/// 10. A waiter in [`RawLock::lock`] lets the holder run.
/// 11. At most one `Pal` type is used in a process.
pub unsafe trait Pal: Sized + 'static {
    /// Per-thread state and thread-ID provider.
    type Tls: Tls;
    /// Page-level memory provider.
    type Memory: Memory;
    /// Stateless mutual-exclusion lock provider over [`LockWord`].
    type Lock: RawLock;
    /// Thread teardown hook and yield provider.
    type Threads: Threads;
    /// Process abort and optional platform services provider.
    type Services: Services;

    /// May zero-fill kernels use vector/SIMD registers, unaligned stores and
    /// `DC ZVA` on `aarch64`. That needs FP/SIMD enabled, alignment checking
    /// off, and heap memory that is normal and cacheable (plus `DCZID_EL0.DZP
    /// == 0` for `DC ZVA` on `aarch64`). `false` selects the compiler's
    /// `memset` on every architecture.
    ///
    /// **Kernel warning:** OS kernels and interrupt handlers must leave this
    /// `false` unless kernel/IRQ entry saves and restores vector registers
    /// (`xmm`/`ymm` on `x86_64`, `v0` on `aarch64`); enabling it when FP/SIMD
    /// is live for user tasks silently corrupts user-space register state.
    const SIMD_ZERO: bool = false;

    /// Hosted-only: what the backends of the `rimalloc` crate need besides.
    #[doc(hidden)]
    const HOSTED: HostHooks = HostHooks::NONE;

    /// Copies `n` bytes from `src` to `dst`, for a reallocation that moves.
    ///
    /// The default is the compiler's `memcpy`. A platform overrides it to use
    /// its own copy routine; the override must not allocate from this
    /// allocator or unwind.
    ///
    /// # Safety
    /// `src` must point to `n` initialized readable bytes and `dst` to `n`
    /// writable bytes; the regions must be disjoint. No alignment is required.
    #[inline(always)]
    unsafe fn copy(dst: *mut u8, src: *const u8, n: usize) {
        // SAFETY: forwarded from this function's contract.
        unsafe { core::ptr::copy_nonoverlapping(src, dst, n) };
    }
}
