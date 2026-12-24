//! Primitive OS / platform layer

mod geometry;
#[cfg(test)]
mod tests;

use core::num::NonZeroUsize;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

use crate::allocator::arena::ARENA_SLICE_SIZE;
use crate::allocator::config::{GIB, KIB, MAX_VA_BITS, MIB};
use crate::allocator::heap::Subproc;
use crate::allocator::init::{default_theap, is_preloading, subproc_stats};
use crate::allocator::memid::{
    CommittedBytes, InitiallyCommitted, InitiallyZero, MemId, Pinned, ReservedBytes,
};
use crate::allocator::options::{self, verbose_message, warning_message};
use crate::allocator::ptr::{OsMemPtr, ptr_align_up, ptr_is_aligned};
use crate::allocator::scalar::{NumaNode, OsPageSize, PurgeDelay, ThpPolicy};
use crate::allocator::thread_heap::{ThreadHeapLocal, ThreadScope};
use crate::internal::atomic::{AllocLock, AllocLockGuard, SyncCell};
use crate::internal::{DEBUG_MODE, SECURE_MODE, TRACK_ENABLED, align_up, alloc_debug_assert};
use crate::pal::{
    self, CommitMode, LargePageRequest, MemConfig, Memory as _, NumaNodeMask, OsAllocRequest,
    PageAccess, Pal, Services as _, Tls as _,
};

use geometry::{OsAlignment, OsCommitChargeMode, OsFreeBackingRange, OsPageRange};

/// Fast-path cached effective NUMA node count (`0` = uninitialized, `1` = single-node fast path).
static NUMA_NODE_COUNT: AtomicU8 = AtomicU8::new(0);

/// Resolved process-wide NUMA topology: the nodes that arenas are split
/// across, and the one of them that each OS node's threads use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct NumaTopology {
    /// How many nodes arenas are split across.
    count: u8,
    /// `home[n]` is the one of those nodes used by threads running on OS node `n`.
    home: [u8; 256],
}

impl NumaTopology {
    const SINGLE_ZERO: Self = Self {
        count: 1,
        home: [0; 256],
    };

    /// Resolves the topology from the nodes the OS allows memory on, an
    /// optional `use_numa_nodes` upper bound, and what the platform knows
    /// about CPUs and distances (asked only when more than one node is allowed).
    ///
    /// Arenas are split across the nodes that threads call home, so:
    /// - a node with CPUs but no allowed memory sends its threads to the
    ///   `nearest` allowed node, where the kernel places their pages anyway;
    /// - a node with memory but no CPUs is nobody's home and gets no arenas.
    ///
    /// Never invents nodes: `cap` can only narrow the set (`Some(1)` turns
    /// NUMA partitioning off on a multi-socket host). A node left without a
    /// known nearest home folds onto the active nodes by its number.
    pub(super) fn resolve(
        allowed: NumaNodeMask,
        cap: Option<u8>,
        cpu_nodes: impl FnOnce() -> Option<NumaNodeMask>,
        nearest: impl Fn(u8, NumaNodeMask) -> Option<u8>,
    ) -> Self {
        if allowed.count() <= 1 {
            return Self::SINGLE_ZERO;
        }
        let nearest_in = |node: u8, among: NumaNodeMask| {
            nearest(node, among).filter(|&home| among.contains(home))
        };

        let cpus = cpu_nodes().unwrap_or(NumaNodeMask::EMPTY);
        let mut mask = NumaNodeMask::EMPTY;
        for node in cpus.iter() {
            if allowed.contains(node) {
                mask.set(node);
            } else if let Some(home) = nearest_in(node, allowed) {
                mask.set(home);
            }
        }
        if mask.is_empty() {
            mask = allowed;
        }
        if let Some(limit) = cap {
            mask = mask.truncate_to(usize::from(limit));
        }
        let count = mask.count().min(usize::from(u8::MAX));
        if count <= 1 {
            return Self::SINGLE_ZERO;
        }

        let mut home = [0u8; 256];
        for node in 0..=u8::MAX {
            home[usize::from(node)] = if mask.contains(node) {
                node
            } else if cpus.contains(node)
                && let Some(nearest_home) = nearest_in(node, mask)
            {
                nearest_home
            } else {
                mask.nth(usize::from(node) % count).unwrap_or(0)
            };
        }
        Self {
            count: count as u8,
            home,
        }
    }

    #[inline(always)]
    pub(super) const fn count(&self) -> u8 {
        self.count
    }

    /// Maps an OS-reported NUMA node ID to the node its threads allocate from.
    ///
    /// A topology with one active node (including a multi-socket host confined
    /// to one node by `cpuset.mems`, or with CPUs on one node only) resolves
    /// to `NumaNode::Any`, so arena placement pays no NUMA overhead.
    #[inline]
    pub(super) fn resolve_raw_node(&self, raw_node: usize) -> NumaNode {
        if self.count <= 1 {
            return NumaNode::Any;
        }
        // An ID past the table (no platform reports one) shares an entry of it.
        NumaNode::Node(self.home[raw_node % self.home.len()])
    }
}

const ONCE_UNINIT: usize = 0;
const ONCE_DONE: usize = 1;

/// Process-global non-reentrant once cell: `value` is written once inside
/// `init_slow`, before `state` transitions to `ONCE_DONE`, and is read-only
/// thereafter. Same-thread reentrancy violates `Pal` obligation 6 and aborts
/// rather than silently returning an uninitialized default.
struct OnceCell<T> {
    state: AtomicUsize,
    lock: AllocLock,
    value: SyncCell<T>,
}

impl<T> OnceCell<T> {
    const fn new(default: T) -> Self {
        Self {
            state: AtomicUsize::new(ONCE_UNINIT),
            lock: AllocLock::new(),
            value: SyncCell::new(default),
        }
    }

    #[inline]
    fn get<P: Pal>(&self, init: impl FnOnce() -> T) -> &T {
        if self.state.load(Ordering::Acquire) != ONCE_DONE {
            self.init_slow::<P>(init);
        }
        // SAFETY: `init_slow` published `ONCE_DONE` with Release after writing
        // `self.value`, and never mutates it again.
        unsafe { &*self.value.as_ptr() }
    }

    /// The value, if it has been written.
    #[inline]
    fn peek(&self) -> Option<&T> {
        // SAFETY: once `ONCE_DONE` is observed with Acquire, `value` is immutable.
        (self.state.load(Ordering::Acquire) == ONCE_DONE).then(|| unsafe { &*self.value.as_ptr() })
    }

    #[cold]
    #[inline(never)]
    fn init_slow<P: Pal>(&self, init: impl FnOnce() -> T) {
        let current_tid = P::Tls::thread_id().get();
        let state = self.state.load(Ordering::Acquire);
        if state == ONCE_DONE {
            return;
        }
        if state == current_tid {
            P::Services::abort();
        }
        let guard = self.lock.lock::<P>();
        if self.state.load(Ordering::Acquire) == ONCE_DONE {
            return;
        }
        self.state.store(current_tid, Ordering::Release);

        struct FinishOnDrop<'a, P: Pal> {
            state: &'a AtomicUsize,
            completed: bool,
            _guard: AllocLockGuard<'a, P>,
        }
        impl<P: Pal> Drop for FinishOnDrop<'_, P> {
            fn drop(&mut self) {
                self.state.store(
                    if self.completed {
                        ONCE_DONE
                    } else {
                        ONCE_UNINIT
                    },
                    Ordering::Release,
                );
            }
        }

        let mut finish = FinishOnDrop {
            state: &self.state,
            completed: false,
            _guard: guard,
        };
        let value = init();
        // SAFETY: `_guard` serializes initialization and readers wait for `ONCE_DONE`.
        unsafe {
            *self.value.as_ptr() = value;
        }
        finish.completed = true;
    }
}

/// Resolves the topology and publishes its node count for the fast paths. A
/// thread that reads a count above one goes on to the cell, and waits there
/// until this has returned.
fn init_numa_topology<P: Pal>() -> NumaTopology {
    let topology = NumaTopology::resolve(
        (P::Services::NUMA.nodes)(),
        options::numa_node_override(),
        P::Services::NUMA.cpu_nodes,
        P::Services::NUMA.nearest_node,
    );
    NUMA_NODE_COUNT.store(topology.count(), Ordering::Release);
    if topology.count() > 1 {
        verbose_message::<P>(format_args!(
            "using {} numa regions\n",
            usize::from(topology.count())
        ));
    }
    topology
}

static NUMA_TOPOLOGY: OnceCell<NumaTopology> = OnceCell::new(NumaTopology::SINGLE_ZERO);

#[inline]
fn numa_topology<P: Pal>() -> &'static NumaTopology {
    NUMA_TOPOLOGY.get::<P>(init_numa_topology::<P>)
}

/// A successful primitive OS allocation result.
///
/// This records the returned base and flags only; it does not own the mapping
/// or provide automatic release.
struct PrimitiveOsAllocation {
    base: OsMemPtr,
    initially_zero: InitiallyZero,
    pinned: Pinned,
}

/// An allocated OS or metadata memory block paired with its provenance [`MemId`].
#[derive(Clone, Copy, Debug)]
pub struct OsAllocation {
    pub ptr: NonNull<u8>,
    pub memid: MemId,
}

impl OsAllocation {
    #[inline(always)]
    pub const fn as_ptr(self) -> *mut u8 {
        self.ptr.as_ptr()
    }
}

static OS_MEM_CONFIG: OnceCell<MemConfig> = OnceCell::new(MemConfig::DEFAULT);

/// The platform's memory configuration, loaded now if it was not yet. For what
/// can come before process initialization: `valloc`, `pvalloc`, the rounded
/// size of a request, an aligned allocation, an ownership check. They too must
/// see the platform's own page size (16 KiB on Apple Silicon).
#[inline]
pub fn load_mem_config<P: Pal>() -> &'static MemConfig {
    OS_MEM_CONFIG.get::<P>(valid_mem_config::<P>)
}

/// The platform's memory configuration, for everything that comes after process
/// initialization, which has loaded it.
#[inline]
fn mem_config() -> &'static MemConfig {
    let config = OS_MEM_CONFIG.peek();
    alloc_debug_assert!(
        config.is_some(),
        "the memory configuration is read before it is loaded"
    );
    config.unwrap_or(&MemConfig::DEFAULT)
}

/// The platform's configuration. Everything downstream trusts this geometry (a
/// zero page size is a division by zero or worse), so an invalid one stops here.
fn valid_mem_config<P: Pal>() -> MemConfig {
    let cfg = P::Memory::mem_config();
    let rule = match cfg.validate() {
        Ok(()) if !P::Memory::ADDRESS_BASE && cfg.address_base() != 0 => {
            Some("address_base must be zero when Memory::ADDRESS_BASE is false")
        }
        Ok(()) => None,
        Err(rule) => Some(rule),
    };
    if let Some(rule) = rule {
        P::Services::write_stderr(b"rimalloc: invalid Memory::mem_config: ");
        P::Services::write_stderr(rule.as_bytes());
        P::Services::write_stderr(b"\n");
        P::Services::abort();
    }
    if P::Memory::SOURCE.has_os_alloc() {
        cfg
    } else {
        // Memory carved from a donated region has no large pages to align to, and
        // `page_map::reserve_bound` counts on requests staying as they are.
        cfg.with_large_page_size(0)
    }
}

#[inline]
pub fn has_overcommit() -> bool {
    mem_config().has_overcommit()
}

/// Whether slices of an arena backed by `memid` are charged to
/// `stats.committed` when first used, not when the arena is reserved: the
/// platform overcommits, so committed memory costs nothing until it is touched.
/// Only an arena that starts zeroed keeps the dirty bits that tell a first use
/// from a reuse, and pinned memory is resident from the start.
#[inline]
pub(crate) fn charged_on_first_use(memid: MemId) -> bool {
    has_overcommit() && memid.initially_committed() && memid.initially_zero() && !memid.is_pinned()
}

#[inline]
pub fn can_decommit() -> bool {
    mem_config().can_decommit()
}

/// Whether memory is committed whatever is asked: the platform cannot decommit
/// it, or cannot reserve it uncommitted.
#[inline]
pub(crate) fn always_commits<P: Pal>() -> bool {
    !can_decommit() || !P::Memory::SOURCE.can_reserve()
}

/// Whether the OS has explicit large pages. A donated region has none.
#[inline]
pub(crate) fn has_large_pages() -> bool {
    mem_config().large_page_size() != 0
}

#[inline]
pub(crate) fn arena_min_size() -> usize {
    mem_config().min_arena_size()
}

/// The lowest address the page map covers, and how many bytes from there.
#[inline]
pub(crate) fn address_range<P: Pal>() -> (usize, usize) {
    let config = load_mem_config::<P>();
    if P::Memory::ADDRESS_BASE {
        (config.address_base(), config.address_span())
    } else {
        (0, config.address_span())
    }
}

#[inline]
pub fn page_size() -> usize {
    let size = mem_config().page_size();
    alloc_debug_assert!(size > 0);
    size
}

#[inline]
pub(crate) fn page_size_typed() -> OsPageSize {
    // SAFETY: primitive initialization and `page_size()` establish nonzero size.
    unsafe { OsPageSize::new_unchecked(page_size()) }
}

#[inline]
pub(crate) fn minimal_purge_size() -> usize {
    let cfg = mem_config();
    if let Some(minsize) = options::minimal_purge_size() {
        align_up(minsize, cfg.page_size())
    } else if cfg.has_transparent_huge_pages()
        && options::thp_policy() == ThpPolicy::OnWithHugePagePurge
    {
        if cfg.large_page_size() != 0 {
            cfg.large_page_size()
        } else {
            cfg.page_size()
        }
    } else {
        cfg.page_size()
    }
}

#[inline]
pub(crate) fn virtual_address_bits() -> usize {
    let vbits = mem_config().virtual_address_bits();
    alloc_debug_assert!(vbits <= MAX_VA_BITS);
    vbits
}

#[inline]
pub fn can_use_large_page(size: usize, alignment: usize) -> bool {
    let large_page_size = mem_config().large_page_size();
    large_page_size != 0
        && size.is_multiple_of(large_page_size)
        && alignment.is_multiple_of(large_page_size)
}

#[inline]
fn good_alloc_size_for_page_size(size: usize, os_page_size: usize) -> usize {
    let tier = if size < 512 * KIB {
        os_page_size
    } else if size < 2 * MIB {
        64 * KIB
    } else if size < 8 * MIB {
        256 * KIB
    } else if size < 32 * MIB {
        MIB
    } else {
        4 * MIB
    };
    let align_size = tier.max(os_page_size);
    if size >= usize::MAX - align_size {
        size
    } else {
        align_up(size, align_size)
    }
}

#[inline]
pub(crate) fn round_up_alloc_size(size: usize) -> usize {
    good_alloc_size_for_page_size(size, page_size())
}

#[inline]
pub fn init<P: Pal>() {
    // Read the NUMA topology now, from the process's own memory policy (what
    // `numactl` set before `exec`). At the first allocation it could instead be
    // one that a thread has set for itself for a while.
    let _ = numa_topology::<P>();
}

/// # Safety
/// OS configuration must be initialized and stable. In secure or release
/// builds, the current thread's default heap must remain live and initialized
/// while its random state is advanced.
#[inline(never)]
unsafe fn aligned_hint<P: Pal>(try_alignment: usize, size: usize) -> Option<NonNull<u8>> {
    let scope = ThreadScope::new();
    const HINT_ALIGN: usize = 4usize << 20;
    const HINT_BASE: usize = 2usize << 40;
    const HINT_AREA: usize = 4usize << 40;
    const HINT_MAX: usize = 30usize << 40;
    static ALIGNED_BASE: AtomicUsize = AtomicUsize::new(0);

    // The hints lie between 2 and 30 TiB, where only a user address space is.
    if P::Memory::ADDRESS_BASE || try_alignment <= mem_config().alloc_granularity() {
        return None;
    }
    let virtual_address_bits = mem_config().virtual_address_bits();
    if try_alignment > HINT_ALIGN || virtual_address_bits < 46 {
        return None;
    }
    let size = align_up(size, HINT_ALIGN);
    if size > 16 * GIB {
        return None;
    }
    let size = size.saturating_add(HINT_ALIGN);

    let mut hint = ALIGNED_BASE.fetch_add(size, Ordering::AcqRel);
    if hint == 0 || hint > HINT_MAX {
        let mut init = HINT_BASE;
        if cfg!(feature = "secure") || cfg!(not(debug_assertions)) {
            // SAFETY: the caller keeps the current thread's default heap live
            // for this non-initializing lookup.
            let theap = unsafe { default_theap::<P>() };
            // SAFETY: the lookup returned the current default-heap slot, whose
            // initialized-state field remains readable during this operation.
            if !unsafe { theap.as_ref().is_initialized() } {
                return None;
            }
            // SAFETY: the initialized default heap is current-thread owned and
            // remains live while its random state is advanced.
            let local = unsafe { ThreadHeapLocal::new_unchecked(&scope, theap) };
            let r = local.random_next();
            init += (HINT_ALIGN * ((r >> 17) & 0xFFFFF)) % HINT_AREA;
        }
        let _ = ALIGNED_BASE.compare_exchange(
            hint.saturating_add(size),
            init,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        hint = ALIGNED_BASE.fetch_add(size, Ordering::AcqRel);
    }
    if !hint.is_multiple_of(HINT_ALIGN) || !hint.is_multiple_of(try_alignment) {
        return None;
    }
    NonNull::new(core::ptr::without_provenance_mut(hint))
}

#[inline]
pub fn secure_guard_page_size() -> usize {
    if !SECURE_MODE {
        return 0;
    }
    let gsize = page_size();
    // Two guard pages plus metadata must fit inside one 64 KiB `META_PAGE_SIZE`
    // slice; skip guard pages when the host kernel uses > 16 KiB pages (e.g. 64 KiB aarch64).
    if gsize <= (ARENA_SLICE_SIZE / 4) {
        gsize
    } else {
        0
    }
}

/// # Safety
/// `addr`, when non-null, must designate the live guard page associated with
/// `memid`, and OS page configuration and subprocess statistics must remain live.
#[inline(never)]
#[must_use = "a guard page that stays committed no longer catches overruns"]
pub unsafe fn set_secure_guard_at<P: Pal>(addr: *mut u8, memid: MemId) -> bool {
    if addr.is_null() {
        return true;
    }
    let guard_size = secure_guard_page_size();
    if guard_size != 0 && !memid.is_pinned() {
        return unsafe { decommit_effective::<P>(addr, guard_size) };
    }
    true
}

/// # Safety
/// A nonempty `addr..addr+size` must remain a live caller-controlled range
/// suitable for the active primitive commit operation. OS configuration and
/// current subprocess statistics must remain live and initialized. Null or
/// empty input is accepted as a successful no-op.
#[inline(never)]
pub unsafe fn commit<P: Pal>(addr: *mut u8, size: usize) -> Result<InitiallyZero, pal::OsError> {
    subproc_stats().commit_calls.increase(1);

    let Some(range) = OsPageRange::covering(addr, ReservedBytes::new(size), page_size_typed())
    else {
        return Ok(InitiallyZero(false));
    };
    let start = range.start();
    let csize = range.size().get();

    // SAFETY: the caller keeps the configuration and nonempty primitive range
    // valid for this coherent commit/accounting epoch.
    match unsafe { P::Memory::commit(start, csize) } {
        Ok(outcome) => {
            subproc_stats().committed.increase(size);
            Ok(InitiallyZero(outcome.is_zero))
        }
        Err(err) => {
            warning_message::<P>(format_args!(
                "cannot commit OS memory (error: {err}, address: {start:p}, size: 0x{csize:x} bytes)\n",
            ));
            Err(err)
        }
    }
}

/// # Safety
///
/// `addr..addr+size` must remain a live caller-controlled range suitable for
/// the active primitive decommit operation. OS configuration and current
/// subprocess statistics must remain live.
#[inline(never)]
unsafe fn decommit_range<P: Pal>(
    addr: *mut u8,
    size: usize,
    charge_stats: bool,
) -> Result<pal::DecommitOutcome, pal::OsError> {
    // SAFETY: the caller supplies the live primitive range.
    unsafe {
        let Some(range) = OsPageRange::contained(addr, ReservedBytes::new(size), page_size_typed())
        else {
            return Ok(pal::DecommitOutcome {
                needs_recommit: true,
            });
        };
        if !can_decommit() {
            return Ok(pal::DecommitOutcome {
                needs_recommit: false,
            });
        }
        let start = range.start();
        let csize = range.size().get();

        match P::Memory::decommit(start, csize) {
            Ok(outcome) => {
                if charge_stats && outcome.needs_recommit {
                    subproc_stats().committed.decrease(size);
                }
                Ok(outcome)
            }
            Err(err) => {
                // A platform may refuse (`Memory::decommit` returns a status):
                // the range then stays committed and charged.
                warning_message::<P>(format_args!(
                    "cannot decommit OS memory (error: {err}, address: {start:p}, size: 0x{csize:x} bytes)\n",
                ));
                Err(err)
            }
        }
    }
}

/// Decommits `addr..addr+size` and reports whether the OS actually transitioned
/// the range to an uncommitted state requiring recommit (and deducted its
/// committed-byte accounting).
///
/// # Safety
/// `addr..addr+size` must designate a live committed virtual memory range for
/// the active OS primitive layer.
#[inline]
pub(crate) unsafe fn decommit_effective<P: Pal>(addr: *mut u8, size: usize) -> bool {
    // SAFETY: the caller keeps the committed range live.
    unsafe { decommit_range::<P>(addr, size, true) }.is_ok_and(|outcome| outcome.needs_recommit)
}

/// Decommits `addr..addr+size` without modifying `stats.committed` (used when
/// the range's initial commit charge was already pre-adjusted away on overcommit OSes).
///
/// # Safety
/// `addr..addr+size` must designate a live committed virtual memory range for
/// the active OS primitive layer.
#[inline]
pub(crate) unsafe fn decommit_unaccounted<P: Pal>(addr: *mut u8, size: usize) {
    // SAFETY: the caller keeps the committed range live.
    let _ = unsafe { decommit_range::<P>(addr, size, false) };
}

/// A failure is reported as a warning; the memory stays committed either way.
///
/// # Safety
/// A nonempty contained portion of `addr..addr+size` must remain a live
/// caller-controlled range suitable for primitive reset. In high-debug builds
/// it must also be writable. OS configuration, current subprocess statistics,
/// and primitive dispatch must remain initialized and stable. Null or empty
/// or subpage input is accepted as a no-op.
pub unsafe fn reset<P: Pal>(addr: *mut u8, size: usize) {
    // SAFETY: the caller keeps initialized OS page configuration stable while
    // the contained reset geometry is derived.
    let page_size = page_size_typed();
    let Some(range) = OsPageRange::contained(addr, ReservedBytes::new(size), page_size) else {
        return;
    };
    let start = range.start();
    let csize = range.size().get();

    let stats = subproc_stats();
    stats.reset.increase(csize);
    stats.reset_calls.increase(1);

    if DEBUG_MODE && !SECURE_MODE && !TRACK_ENABLED {
        // SAFETY: the caller keeps the contained reset range writable in the
        // configuration where debug reset poisoning is enabled.
        unsafe { core::ptr::write_bytes(start.as_ptr(), 0, csize) };
    }

    // SAFETY: the validated contained range remains live and suitable for the
    // initialized primitive reset operation.
    if let Err(err) = unsafe { P::Memory::reset(start, csize) } {
        warning_message::<P>(format_args!(
            "cannot reset OS memory (error: {err}, address: {start:p}, size: 0x{csize:x} bytes)\n",
        ));
    }
}

/// # Safety
/// A nonempty contained portion of `addr..addr+size` must remain a live
/// caller-controlled range suitable for primitive reuse. OS configuration and
/// primitive dispatch must remain initialized and stable. Null, empty, or
/// subpage input is accepted as a no-op.
#[inline(never)]
pub(crate) unsafe fn reuse<P: Pal>(addr: *mut u8, size: usize) {
    // SAFETY: the caller keeps initialized page configuration stable while the
    // contained reuse geometry is derived.
    let Some(range) = OsPageRange::contained(addr, ReservedBytes::new(size), page_size_typed())
    else {
        return;
    };
    let start = range.start();
    let csize = range.size().get();
    // SAFETY: the validated contained range remains live and suitable for the
    // initialized primitive reuse operation.
    if let Err(err) = unsafe { P::Memory::reuse(start, csize) } {
        warning_message::<P>(format_args!(
            "cannot reuse OS memory (error: {err}, address: {start:p}, size: 0x{csize:x} bytes)\n",
        ));
    }
}

/// What a purge left behind.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[must_use]
pub(crate) enum PurgeEffect {
    /// Decommitted: the range must be recommitted before reuse.
    Decommitted,
    /// Still committed: purging is disabled, the memory was only reset, or the
    /// decommit failed or was not needed.
    StillCommitted,
}

/// # Safety
/// `p..p+size` must designate a live caller-controlled range that remains valid
/// for the purge operation. When an OS decommit or reset can be selected, the
/// range must be suitable for the active OS primitive layer and its
/// configuration must be initialized. When the decommit branch is selected,
/// all of `size` must be committed bytes charged to the caller.
pub(crate) unsafe fn purge<P: Pal>(p: *mut u8, size: usize) -> PurgeEffect {
    if options::purge_delay() == PurgeDelay::Disabled {
        return PurgeEffect::StillCommitted;
    }

    let stats = subproc_stats();
    stats.purge_calls.increase(1);
    stats.purged.increase(size);
    crate::pal::probe::purge_begin(p.addr(), size);

    // SAFETY (both blocks): the caller exclusively controls the live reserved range.
    let decommitted = if options::purge_decommits() && !is_preloading() {
        unsafe { decommit_effective::<P>(p, size) }
    } else {
        unsafe { reset::<P>(p, size) };
        false
    };
    crate::pal::probe::purge_end(p.addr(), size);
    if decommitted {
        PurgeEffect::Decommitted
    } else {
        PurgeEffect::StillCommitted
    }
}

/// Apply or remove primitive protection on the contained whole-page range.
///
/// # Safety
/// A nonempty contained portion of `addr..addr+size` must remain a live
/// caller-controlled mapping suitable for the requested primitive protection
/// transition. OS configuration and primitive dispatch must remain initialized
/// and stable, and incompatible concurrent access to the range must be excluded.
#[inline]
unsafe fn set_protection<P: Pal>(addr: *mut u8, size: usize, protect: bool) -> bool {
    // SAFETY: the caller keeps initialized page configuration stable while the
    // contained protection geometry is derived.
    let Some(range) = OsPageRange::contained(addr, ReservedBytes::new(size), page_size_typed())
    else {
        return false;
    };
    let start = range.start();
    let csize = range.size().get();
    let access = if protect {
        PageAccess::NoAccess
    } else {
        PageAccess::ReadWrite
    };
    // SAFETY: the validated contained mapping remains live and exclusively
    // controlled for this initialized primitive protection transition.
    if let Err(err) = unsafe { P::Memory::protect(start, csize, access) } {
        warning_message::<P>(format_args!(
            "cannot {} OS memory (error: {err}, address: {start:p}, size: 0x{csize:x} bytes)\n",
            if protect { "protect" } else { "unprotect" },
        ));
        return false;
    }
    true
}

/// # Safety
/// A nonempty contained portion of `addr..addr+size` must remain a live mapping
/// suitable for primitive protection. OS configuration and dispatch must remain
/// stable, and incompatible concurrent access must be excluded.
#[inline(never)]
#[must_use = "an unprotected guard page no longer catches overruns"]
pub unsafe fn protect<P: Pal>(addr: *mut u8, size: usize) -> bool {
    // SAFETY: the caller's live-range and concurrency contract permits the
    // requested protect transition.
    unsafe { set_protection::<P>(addr, size, true) }
}

/// # Safety
/// A nonempty contained portion of `addr..addr+size` must remain a live mapping
/// suitable for removing primitive protection. OS configuration and dispatch
/// must remain stable, and incompatible concurrent access must be excluded.
#[inline(never)]
#[must_use = "memory that stays protected faults on its next use"]
pub unsafe fn unprotect<P: Pal>(addr: *mut u8, size: usize) -> bool {
    // SAFETY: the caller's live-range and concurrency contract permits the
    // requested unprotect transition.
    unsafe { set_protection::<P>(addr, size, false) }
}

/// # Safety
/// `addr..addr+size` must be a primitive OS range that may be released exactly
/// once by the active primitive. The OS configuration must be initialized,
/// `size` must be a nonzero whole number of OS pages, and `commit_size` must
/// match the committed bytes currently charged to this release. A supplied
/// `subproc` must remain live and own that accounting; otherwise the current
/// subprocess lookup and registry must remain stable for the operation. Atomic
/// statistics updates may race, but range reuse or teardown may not.
#[inline]
unsafe fn free_raw_range<P: Pal>(
    addr: NonNull<u8>,
    size: ReservedBytes,
    commit_size: CommittedBytes,
    subproc: Option<&Subproc>,
) {
    // SAFETY: the caller keeps the primitive range, configuration, subprocess
    // registry, and accounting live for this ordered release/update epoch.
    unsafe {
        alloc_debug_assert!(size.get().is_multiple_of(page_size()));
        // Without a page allocator every range was carved from a donated
        // region, which is the allocator's for good: `Memory::free` takes only
        // what `Memory::alloc` returned.
        if P::Memory::SOURCE.has_os_alloc()
            && let Err(err) = P::Memory::free(addr, size.get())
        {
            warning_message::<P>(format_args!(
                "unable to free OS memory (error: {err}, size: 0x{:x} bytes, address: {addr:p})\n",
                size.get(),
            ));
        }
        let stats = match subproc {
            Some(subproc) => subproc.stats(),
            None => subproc_stats(),
        };
        if !commit_size.is_zero() {
            stats.committed.decrease(commit_size.get());
        }
        stats.reserved.decrease(size.get());
    }
}

/// Release an OS allocation using its recorded backing metadata.
///
/// # Safety
/// If `memid` decodes as OS memory, it must describe the live backing allocation
/// containing `addr..addr+size`; other MemId kinds are accepted as a no-op. For
/// OS memory, the range must not be concurrently used, reused, or freed, and
/// `still_committed` must describe the usable range's current committed charge.
/// A supplied `subproc` must remain live and own the allocation's statistics;
/// otherwise current-subprocess lookup must remain valid. OS configuration and
/// primitive dispatch must remain initialized and stable for the release.
#[inline(never)]
pub(crate) unsafe fn free_with_commit<P: Pal>(
    addr: *mut u8,
    size: usize,
    still_committed: bool,
    memid: MemId,
    subproc: Option<&Subproc>,
) {
    let Some(os) = memid.as_os() else {
        return;
    };
    let cfg = mem_config();
    let addr = NonNull::new(addr);
    let size = ReservedBytes::new(size);
    // SAFETY: the caller keeps the backing, configuration, primitive dispatch,
    // and accounting subprocess valid for this complete plan/dispatch epoch.
    unsafe {
        let os_page_size = OsPageSize::new_unchecked(cfg.page_size());
        let range = OsFreeBackingRange::from_usable_with_mode(
            addr,
            size,
            os,
            still_committed,
            os_page_size,
            OsCommitChargeMode::from_config::<P>(cfg),
        );
        alloc_debug_assert!(range.is_some());
        let Some(range) = range else { return };
        let Some(base) = range.memid.base else { return };
        free_raw_range::<P>(
            base.as_non_null(),
            range.memid.size,
            range.committed,
            subproc,
        );
    }
}

/// # Safety
/// `memid` must decode to the live OS backing allocation containing `p..p+size`.
/// The range must remain unused and unreleased during this committed release;
/// OS configuration, primitive dispatch, and current-subprocess lookup must be
/// initialized and stable.
#[inline(never)]
pub unsafe fn free<P: Pal>(p: *mut u8, size: usize, memid: MemId) {
    // SAFETY: this wrapper supplies full committed accounting and delegates
    // current-subprocess selection while preserving the raw backing contract.
    unsafe { free_with_commit::<P>(p, size, true, memid, None) };
}

/// # Safety
///
/// The OS configuration must be initialized. `size` must be nonzero and a
/// whole number of OS pages. The primitive allocator and current subprocess
/// statistics must remain live for this synchronous allocation attempt. A
/// non-null primitive result is returned with its reported large/zero flags
/// even when the primitive also reports a diagnostic error code.
#[inline]
unsafe fn alloc_raw<P: Pal>(
    size: usize,
    mut try_alignment: usize,
    commit: bool,
    mut allow_large: bool,
    numa_node: NumaNode,
) -> Option<PrimitiveOsAllocation> {
    // SAFETY: the caller supplies initialized OS configuration and page-sized
    // geometry; raw primitive outputs remain local to this allocation epoch.
    unsafe {
        let cfg = mem_config();
        alloc_debug_assert!(size > 0 && size.is_multiple_of(cfg.page_size()));
        if size == 0 {
            return None;
        }
        if !commit {
            allow_large = false;
        }
        if try_alignment == 0 {
            try_alignment = 1;
        }

        let large_page_size = cfg.large_page_size();
        if large_page_size > 0
            && size >= 8 * large_page_size
            && try_alignment.is_power_of_two()
            && try_alignment < large_page_size
        {
            try_alignment = large_page_size;
        }

        let result = if !P::Memory::SOURCE.has_os_alloc() {
            crate::allocator::region::carve_alloc::<P>(size, try_alignment)
                .map(|(ptr, is_zero)| pal::OsAlloc {
                    ptr,
                    is_large: false,
                    is_zero,
                })
                .ok_or(pal::OsError::ENOMEM)
        } else {
            let hint = if try_alignment > 1 {
                aligned_hint::<P>(try_alignment, size)
            } else {
                None
            };
            let large_page_eligible =
                commit && allow_large && can_use_large_page(size, try_alignment);
            P::Memory::alloc(OsAllocRequest {
                size: NonZeroUsize::new(size)?,
                try_alignment: NonZeroUsize::new(try_alignment)?,
                commit: if commit {
                    CommitMode::Commit
                } else {
                    CommitMode::ReserveOnly
                },
                hint,
                overcommit: cfg.has_overcommit(),
                large_pages: LargePageRequest {
                    explicit_hugetlb: large_page_eligible
                        && options::effective_allow_large_os_pages::<P>(),
                    transparent_huge_pages: large_page_eligible
                        && options::thp_policy().is_enabled()
                        && crate::allocator::arena::thp_armed(),
                },
                os_tag: options::os_tag(),
                numa_node: numa_node.node().filter(|_| options::arena_numa_bind()),
            })
        };
        if let Err(err) = result {
            warning_message::<P>(format_args!(
                "unable to allocate OS memory (error: {err}, addr: {:p}, size: 0x{size:x} bytes, align: 0x{try_alignment:x}, commit: {}, allow large: {})\n",
                core::ptr::null::<u8>(),
                commit as i32,
                allow_large as i32
            ));
        }

        let stats = subproc_stats();
        stats.mmap_calls.increase(1);
        if result.is_ok() {
            stats.reserved.increase(size);
            if commit {
                stats.committed.increase(size);
            }
        }
        let alloc = result.ok()?;
        Some(PrimitiveOsAllocation {
            base: OsMemPtr::from_non_null(alloc.ptr),
            initially_zero: InitiallyZero(alloc.is_zero),
            pinned: Pinned(alloc.is_large),
        })
    }
}

/// Over-reserve and trim/commit an aligned OS range when direct aligned
/// allocation either was not attempted or returned an under-aligned base.
///
/// # Safety
/// OS configuration, primitive callbacks, and current subprocess statistics
/// must remain live and initialized for the allocation and any trim/rollback.
/// `size` must be a nonzero multiple of `cfg.page_size`.
unsafe fn alloc_aligned_overreserve<P: Pal>(
    size: usize,
    alignment: OsAlignment,
    commit_mem: bool,
    cfg: &MemConfig,
    numa_node: NumaNode,
) -> Option<OsAllocation> {
    let over_size = alignment.overreserve(size)?;
    // Without partial free: if virtual reserve is available, reserve
    // uncommitted and commit only `aligned_p..aligned_p+size`; otherwise
    // `os_alloc` always returns committed memory (`commit_mem` was forced true
    // by caller), so charge the full `over_size` directly.
    let over_commit = if cfg.has_partial_free() {
        commit_mem
    } else {
        !P::Memory::SOURCE.can_reserve()
    };
    // SAFETY: checked `over_size` remains a nonzero page multiple; OS
    // configuration and subprocess statistics are live for the attempt.
    let PrimitiveOsAllocation {
        base,
        mut initially_zero,
        pinned,
    } = unsafe { alloc_raw::<P>(over_size, 1, over_commit, false, numa_node) }?;
    let raw_p = base.as_ptr();

    let aligned_p = ptr_align_up(raw_p, alignment.get());
    let aligned_nn = NonNull::new(aligned_p)?;
    let pre_size = aligned_p.addr() - raw_p.addr();
    let post_size = over_size - pre_size - size;
    alloc_debug_assert!(size.is_multiple_of(cfg.page_size()));

    if !cfg.has_partial_free() {
        let mut uncommitted_tail_pages = 0u32;
        if P::Memory::SOURCE.can_reserve() {
            alloc_debug_assert!(post_size.is_multiple_of(cfg.page_size()));
            let Ok(tail_pages) = u32::try_from(post_size / cfg.page_size()) else {
                // SAFETY: uncommitted over-reserve released with zero committed bytes.
                unsafe {
                    free_raw_range::<P>(
                        base.as_non_null(),
                        ReservedBytes::new(over_size),
                        CommittedBytes::new(0),
                        None,
                    )
                };
                return None;
            };
            uncommitted_tail_pages = tail_pages;
            if commit_mem {
                // SAFETY: `aligned_p..aligned_p+size` lies within the live uncommitted
                // over-reserve; successful commitment charges exactly `size` bytes.
                let Ok(committed_zero) = (unsafe { commit::<P>(aligned_p, size) }) else {
                    // SAFETY: commit failure leaves the full over-reserve releasable
                    // with zero committed-byte accounting.
                    unsafe {
                        free_raw_range::<P>(
                            base.as_non_null(),
                            ReservedBytes::new(over_size),
                            CommittedBytes::new(0),
                            None,
                        )
                    };
                    return None;
                };
                initially_zero = committed_zero;
            }
        }
        return Some(OsAllocation {
            ptr: aligned_nn,
            memid: MemId::os_with_uncommitted_tail(
                Some(base),
                ReservedBytes::new(over_size),
                InitiallyCommitted(commit_mem),
                initially_zero,
                pinned,
                uncommitted_tail_pages,
            ),
        });
    }

    if pre_size > 0 {
        // SAFETY: the nonempty prefix is the first `pre_size` bytes of
        // the live over-reserve and carries matching commit accounting.
        unsafe {
            free_raw_range::<P>(
                base.as_non_null(),
                ReservedBytes::new(pre_size),
                CommittedBytes::new(if commit_mem { pre_size } else { 0 }),
                None,
            )
        };
    }
    if post_size > 0 {
        // SAFETY: checked middle and prefix sizes keep this projection
        // within the live over-reserved allocation.
        let post = unsafe { aligned_nn.add(size) };
        // SAFETY: the nonempty suffix spans the remaining `post_size`
        // bytes and carries matching commit accounting.
        unsafe {
            free_raw_range::<P>(
                post,
                ReservedBytes::new(post_size),
                CommittedBytes::new(if commit_mem { post_size } else { 0 }),
                None,
            )
        };
    }

    Some(OsAllocation {
        ptr: aligned_nn,
        memid: MemId::os(
            Some(OsMemPtr::from_non_null(aligned_nn)),
            ReservedBytes::new(size),
            InitiallyCommitted(commit_mem),
            initially_zero,
            pinned,
        ),
    })
}

/// Attempt a single exact-size direct OS mapping, releasing it if the OS did
/// not satisfy `alignment`.
///
/// # Safety
/// OS configuration, primitive callbacks, and current subprocess statistics
/// must remain live and initialized. `size` must be a nonzero page multiple.
unsafe fn try_alloc_direct<P: Pal>(
    size: usize,
    alignment: OsAlignment,
    commit: bool,
    allow_large: bool,
    numa_node: NumaNode,
) -> Option<OsAllocation> {
    // SAFETY: normalized `size` is a nonzero page multiple; OS configuration
    // and current subprocess statistics remain live for the attempt.
    unsafe { alloc_raw::<P>(size, alignment.get(), commit, allow_large, numa_node) }.and_then(
        |alloc| {
            if ptr_is_aligned(alloc.base.as_ptr(), alignment.get()) {
                Some(OsAllocation {
                    ptr: alloc.base.as_non_null(),
                    memid: MemId::os(
                        Some(alloc.base),
                        ReservedBytes::new(size),
                        InitiallyCommitted(commit),
                        alloc.initially_zero,
                        alloc.pinned,
                    ),
                })
            } else {
                // SAFETY: this rejected direct mapping is exactly `size` bytes;
                // committed accounting matches the allocation request.
                unsafe {
                    free_raw_range::<P>(
                        alloc.base.as_non_null(),
                        ReservedBytes::new(size),
                        CommittedBytes::new(if commit { size } else { 0 }),
                        None,
                    )
                };
                None
            }
        },
    )
}

/// Allocate a normalized aligned OS range and return its matching MemId.
///
/// # Safety
/// OS configuration, primitive callbacks, and current subprocess statistics
/// must remain live and initialized for the allocation and any fallback trim or
/// rollback. A successful pair records the mapping and its release metadata but
/// does not provide exclusive ownership or automatic cleanup. The tuple's
/// usable aligned address may be interior to or after the MemId's OS backing
/// base; the MemId base and size govern backing release and accounting. On
/// success, the caller must eventually release the returned mapping with its
/// paired [`MemId`].
#[inline(never)]
pub unsafe fn alloc_aligned<P: Pal>(
    size: usize,
    alignment: usize,
    commit: bool,
    allow_large: bool,
    numa_node: NumaNode,
) -> Option<OsAllocation> {
    if size == 0 {
        return None;
    }
    let cfg = mem_config();
    // Record memory that is committed whatever was asked, so a caller zeroes
    // memory the platform did not report as zero instead of expecting a later
    // commit to produce zeroes, and `os::commit` is only called after a real
    // decommit.
    let commit = commit || always_commits::<P>();

    let size = good_alloc_size_for_page_size(size, cfg.page_size());
    alloc_debug_assert!(cfg.page_size() > 0);
    // SAFETY: primitive initialization guarantees a non-zero page size.
    let os_page_size = unsafe { OsPageSize::new_unchecked(cfg.page_size()) };
    let alignment = OsAlignment::normalized(alignment, os_page_size)?;

    let try_direct_alloc =
        alignment.get() <= cfg.alloc_granularity() || alignment.get() <= size / 4;
    if try_direct_alloc {
        // SAFETY: normalized `size` is a nonzero page multiple; OS configuration
        // and current subprocess statistics remain live for the attempt.
        unsafe { try_alloc_direct::<P>(size, alignment, commit, allow_large, numa_node) }.or_else(
            || unsafe { alloc_aligned_overreserve::<P>(size, alignment, commit, cfg, numa_node) },
        )
    } else {
        // Low-address-space fallback: when over-reservation fails (e.g. only an
        // exact-size aligned hole remains), try one direct OS allocation before
        // reporting OOM.
        unsafe { alloc_aligned_overreserve::<P>(size, alignment, commit, cfg, numa_node) }.or_else(
            || unsafe { try_alloc_direct::<P>(size, alignment, commit, allow_large, numa_node) },
        )
    }
}

/// # Safety
/// OS configuration, primitive dispatch, and current subprocess statistics must
/// remain live and initialized. On success, the caller must eventually release
/// the returned mapping with its paired [`MemId`].
#[inline(never)]
pub unsafe fn zalloc<P: Pal>(size: usize, numa_node: NumaNode) -> Option<OsAllocation> {
    if size == 0 {
        return None;
    }
    let backing_size = round_up_alloc_size(size);
    // SAFETY: `backing_size` is a nonzero page multiple, and the caller keeps
    // primitive configuration and subprocess statistics live for the attempt.
    let PrimitiveOsAllocation {
        base,
        initially_zero,
        pinned,
    } = unsafe { alloc_raw::<P>(backing_size, 0, true, false, numa_node) }?;
    let ptr = base.as_non_null();
    if !initially_zero.0 {
        // SAFETY: the successful committed mapping is writable for at least the
        // original requested `size`.
        unsafe { crate::pal::memset_fast::<P>(ptr.as_ptr(), 0, size) };
    }
    let memid = MemId::os(
        Some(base),
        ReservedBytes::new(backing_size),
        InitiallyCommitted(true),
        InitiallyZero(true),
        pinned,
    );
    Some(OsAllocation { ptr, memid })
}

/// # Safety
/// `offset` must be within `size`. OS configuration, primitive dispatch, and
/// current subprocess statistics must remain live and initialized.
pub unsafe fn alloc_aligned_at_offset<P: Pal>(
    size: usize,
    alignment: usize,
    offset: usize,
    commit: bool,
    allow_large: bool,
    numa_node: NumaNode,
) -> Option<OsAllocation> {
    let os_page_size = page_size_typed();
    if offset > size {
        return None;
    }
    let alignment = OsAlignment::from_page_multiple(alignment, os_page_size)?;
    if offset == 0 {
        return unsafe {
            alloc_aligned::<P>(size, alignment.get(), commit, allow_large, numa_node)
        };
    }

    let extra = alignment
        .align_up(offset)
        .and_then(|aligned| aligned.checked_sub(offset))?;
    let oversize = size
        .checked_add(extra)
        .filter(|total| *total < usize::MAX)?;
    // Do not request pinned large OS pages when `offset > 0`: a sub-hugepage
    // leading `extra` prefix cannot be partially decommitted from a pinned mapping.
    let alloc = unsafe { alloc_aligned::<P>(oversize, alignment.get(), commit, false, numa_node) }?;
    let start = alloc.as_ptr();

    let p = unsafe { start.add(extra) };
    alloc_debug_assert!(unsafe { ptr_is_aligned(p.add(offset), alignment.get()) });
    let cfg = mem_config();
    if alloc.memid.initially_committed()
        && OsCommitChargeMode::from_config::<P>(cfg) == OsCommitChargeMode::UsableSubrange
        && extra >= os_page_size.get()
        && let Some(range) = OsPageRange::contained(start, ReservedBytes::new(extra), os_page_size)
    {
        let dstart = range.start();
        let dsize = range.size().get();
        // Returning the unused prefix is an optimization: a platform that
        // cannot decommit, or refuses to here, keeps it committed and the
        // allocation stands.
        // SAFETY: the prefix is part of this unpublished allocation.
        unsafe { decommit_unaccounted::<P>(dstart.as_ptr(), dsize) };
        // Deduct the leading `extra` prefix from `stats.committed` either way,
        // so `OsFreeBackingRange` (`UsableSubrange`), which charges only
        // `p..p + size`, balances to exact zero when that is later freed.
        subproc_stats().committed.decrease(dsize);
    }
    Some(OsAllocation {
        ptr: NonNull::new(p)?,
        memid: alloc.memid,
    })
}

/// The process-wide effective NUMA node count. One until [`init`] resolves the
/// topology: no memory has a node before that.
#[inline]
pub(crate) fn numa_node_count() -> u8 {
    NUMA_NODE_COUNT.load(Ordering::Relaxed).max(1)
}

#[inline(never)]
fn effective_numa_node_slow<P: Pal>() -> NumaNode {
    if !options::arena_is_numa_local() {
        return NumaNode::Any;
    }
    numa_topology::<P>().resolve_raw_node((P::Services::NUMA.current_node)())
}

/// Return the calling thread's effective NUMA node affinity, honoring
/// `options::arena_is_numa_local()`.
///
/// This is where a request gets its node: nothing else reads that option or
/// makes a `NumaNode::Node`, so the arena layer passes the node on as given.
///
/// On single-node systems (and containers restricted to one memory node),
/// returns `NumaNode::Any` after a single relaxed byte load with zero OS calls.
#[inline]
pub(crate) fn effective_numa_node<P: Pal>() -> NumaNode {
    if NUMA_NODE_COUNT.load(Ordering::Relaxed) == 1 {
        return NumaNode::Any;
    }
    effective_numa_node_slow::<P>()
}
