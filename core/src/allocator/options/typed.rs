//! Typed reads of allocator options.
//!
//! Options are stored as raw `i64` values that the public `Config` setters can
//! change at any time, so each read here decodes the current value into the
//! type its readers act on. The raw accessors on [`OptionId`] are private to
//! the options module: code elsewhere names the option it reads and gets a
//! meaning back, not a number.

use super::OptionId;
use crate::allocator::policy::{
    CompatPolicy, GenericMaintenanceInterval, ReclaimContext, ThreadHeapPolicy,
};
use crate::allocator::scalar::{
    ArenaEagerCommit, PageCommitOnDemand, PageReclaimLimit, PageReclaimOnFree, PurgeDelay,
    ThpPolicy,
};
use crate::pal::{Memory as _, Pal};

// Diagnostics and lifecycle.

#[inline]
pub(crate) fn show_errors<P: Pal>() -> bool {
    OptionId::ShowErrors.is_enabled::<P>()
}

#[inline]
pub(crate) fn show_stats<P: Pal>() -> bool {
    OptionId::ShowStats.is_enabled::<P>()
}

#[inline]
pub(crate) fn verbose<P: Pal>() -> bool {
    OptionId::Verbose.is_enabled::<P>()
}

#[inline]
pub(crate) fn destroy_on_exit<P: Pal>() -> bool {
    OptionId::DestroyOnExit.is_enabled::<P>()
}

// OS memory.

#[inline]
pub(crate) fn allow_large_os_pages<P: Pal>() -> bool {
    OptionId::AllowLargeOsPages.is_enabled::<P>()
}

/// Whether explicit large OS pages (`MAP_HUGETLB`) are supported by the
/// backend, permitted by active guarded sampling, and enabled by options.
#[inline]
pub(crate) fn effective_allow_large_os_pages<P: Pal>() -> bool {
    P::Memory::EXPLICIT_LARGE_OS_PAGES
        && !super::guarded_sampling_enabled::<P>()
        && allow_large_os_pages::<P>()
}

#[inline]
pub(crate) fn thp_policy<P: Pal>() -> ThpPolicy {
    ThpPolicy::from_raw(OptionId::AllowThp.get::<P>())
}

/// The tag passed to the OS with each mapping (used for accounting on macOS).
#[inline]
pub(crate) fn os_tag<P: Pal>() -> i64 {
    OptionId::OsTag.get::<P>()
}

/// Whether automatic OS allocation is effectively disallowed (either because
/// the platform has no OS page allocator or `disallow_os_alloc` is set).
#[inline]
pub(crate) fn disallow_os_alloc<P: Pal>() -> bool {
    !P::Memory::OS_ALLOC_AVAILABLE || OptionId::DisallowOsAlloc.is_enabled::<P>()
}

/// A configured NUMA node count (`1..=u8::MAX`), or `None` to ask the OS.
#[inline]
pub(crate) fn numa_node_override<P: Pal>() -> Option<u8> {
    let count = OptionId::UseNumaNodes.get::<P>();
    (count > 0 && count <= i64::from(u8::MAX)).then_some(count as u8)
}

/// A configured virtual address width, or `None` to ask the OS.
#[inline]
pub(crate) fn max_va_bits<P: Pal>(limit: usize) -> Option<usize> {
    let bits = OptionId::MaxVaBits.get_clamp::<P>(0, limit as i64) as usize;
    (bits != 0).then_some(bits)
}

#[inline]
pub(crate) fn page_map_commit<P: Pal>() -> bool {
    OptionId::PageMapCommit.is_enabled::<P>()
}

// Purging.

/// The configured purge delay, as `Config::purge_delay_ms` reports it.
#[inline]
pub(crate) fn purge_delay_ms<P: Pal>() -> i64 {
    OptionId::PurgeDelay.get::<P>()
}

/// The canonical purge delay used by both OS-level and arena purging.
#[inline]
pub(crate) fn purge_delay<P: Pal>() -> PurgeDelay {
    PurgeDelay::from_raw(OptionId::PurgeDelay.get::<P>())
}

/// Whether a purge decommits memory (`true`) or only resets it.
#[inline]
pub(crate) fn purge_decommits<P: Pal>() -> bool {
    OptionId::PurgeDecommits.is_enabled::<P>()
}

/// A configured minimum purge size in bytes, or `None` for the OS default.
#[inline]
pub(crate) fn minimal_purge_size<P: Pal>() -> Option<usize> {
    let size = OptionId::MinimalPurgeSize.get_size::<P>();
    (size != 0).then_some(size)
}

// Arenas.

#[inline]
pub fn arena_eager_commit<P: Pal>() -> ArenaEagerCommit {
    ArenaEagerCommit::from_raw(OptionId::ArenaEagerCommit.get::<P>())
}

/// How much to reserve for a new arena in bytes, or `None` to never reserve.
#[inline]
pub(crate) fn arena_reserve<P: Pal>() -> Option<usize> {
    let size = OptionId::ArenaReserve.get_size::<P>();
    (size != 0).then_some(size)
}

/// The configured largest arena object in bytes, before arena clamping.
#[inline]
pub(crate) fn arena_max_object_size<P: Pal>() -> usize {
    OptionId::ArenaMaxObjectSize.get_size::<P>()
}

/// Whether arenas are split per NUMA node, each serving the threads that run
/// on its node.
#[inline]
pub(crate) fn arena_is_numa_local<P: Pal>() -> bool {
    OptionId::ArenaIsNumaLocal.is_enabled::<P>()
}

/// Whether memory mapped for a NUMA node also gets an OS placement policy
/// preferring that node. Off by default: the policy overrides where the
/// application first touches the memory, takes it out of the kernel's
/// automatic NUMA balancing, and outlasts a policy the process sets later.
#[inline]
pub(crate) fn arena_numa_bind<P: Pal>() -> bool {
    OptionId::ArenaNumaBind.is_enabled::<P>()
}

#[inline]
pub(crate) fn disallow_arena_alloc<P: Pal>() -> bool {
    OptionId::DisallowArenaAlloc.is_enabled::<P>()
}

// Pages and thread heaps.

#[inline]
pub(crate) fn page_commit_on_demand<P: Pal>() -> PageCommitOnDemand {
    PageCommitOnDemand::from_raw(OptionId::PageCommitOnDemand.get::<P>())
}

#[inline]
pub(crate) fn generic_collect_limit<P: Pal>() -> GenericMaintenanceInterval {
    CompatPolicy::generic_collect_limit_from_raw(OptionId::GenericCollect.get::<P>())
}

#[inline]
pub(crate) fn thread_heap_policy<P: Pal>() -> ThreadHeapPolicy {
    CompatPolicy::thread_heap_policy_from_raw(OptionId::PageFullRetain.get::<P>())
}

/// How many pages a queue search inspects. Read with a plain load: the page
/// search runs on the allocation slow path.
#[inline(always)]
pub(crate) fn page_candidate_limit() -> usize {
    CompatPolicy::page_candidate_limit_from_raw(OptionId::PageMaxCandidates.get_fast())
}

/// Read with a plain load: it runs on the free slow path.
#[inline(always)]
pub(crate) fn reclaim_on_free_mode() -> PageReclaimOnFree {
    PageReclaimOnFree::from_raw(OptionId::PageReclaimOnFree.get_fast())
}

/// Read with a plain load: it runs on the free slow path.
#[inline(always)]
pub(crate) fn reclaim_limit(context: ReclaimContext) -> PageReclaimLimit {
    let option = match context {
        ReclaimContext::SameThreadHeap => OptionId::PageMaxReclaim,
        ReclaimContext::CrossThreadHeap | ReclaimContext::ThreadPool => {
            OptionId::PageCrossThreadMaxReclaim
        }
    };
    PageReclaimLimit::from_raw(option.get_fast())
}

// Guarded allocation.

#[inline]
#[cfg_attr(not(feature = "guarded"), allow(clippy::extra_unused_type_parameters))]
pub(crate) fn guarded_precise<P: Pal>() -> bool {
    #[cfg(feature = "guarded")]
    {
        OptionId::GuardedPrecise.is_enabled::<P>()
    }
    #[cfg(not(feature = "guarded"))]
    {
        false
    }
}

/// Whether this platform can guard a block at all. A guarded block
/// needs its trailing page protected. Without a page allocator all memory is
/// donated, which is never protected (it is pinned), so there is nothing to
/// sample: a sampled block would only cost its padding and a warning.
#[cfg(feature = "guarded")]
#[inline]
pub(crate) const fn guarded_sampling_possible<P: Pal>() -> bool {
    P::Memory::OS_ALLOC_AVAILABLE
}

/// One in how many eligible allocations is guarded; `0` disables sampling.
#[cfg(feature = "guarded")]
#[inline]
pub(crate) fn guarded_sample_rate<P: Pal>() -> usize {
    if !guarded_sampling_possible::<P>() {
        return 0;
    }
    OptionId::GuardedSampleRate.get_clamp::<P>(0, i64::MAX) as usize
}

/// A fixed sampling seed, or `None` to draw one from the thread's random state.
#[cfg(feature = "guarded")]
#[inline]
pub(crate) fn guarded_sample_seed<P: Pal>() -> Option<usize> {
    let seed = OptionId::GuardedSampleSeed.get::<P>() as usize;
    (seed != 0).then_some(seed)
}

/// The inclusive size range of guarded allocations, as `(min, max)`.
#[cfg(feature = "guarded")]
#[inline]
pub(crate) fn guarded_size_range<P: Pal>() -> (usize, usize) {
    (
        OptionId::GuardedMin.get_size::<P>(),
        OptionId::GuardedMax.get_size::<P>(),
    )
}
