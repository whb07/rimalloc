//! Typed reads of allocator options.
//!
//! Options are stored as raw `i64` values that the public `Config` setters can
//! change at any time, so each read here decodes the current value into the
//! type its readers act on. The raw accessors on [`OptionId`] are private to
//! the options module: code elsewhere names the option it reads and gets a
//! meaning back, not a number.

use super::OptionId;
use crate::allocator::os;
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
pub(crate) fn show_errors() -> bool {
    OptionId::ShowErrors.is_enabled()
}

#[inline]
pub(crate) fn show_stats() -> bool {
    OptionId::ShowStats.is_enabled()
}

#[inline]
pub(crate) fn verbose() -> bool {
    OptionId::Verbose.is_enabled()
}

#[inline]
pub(crate) fn destroy_on_exit() -> bool {
    OptionId::DestroyOnExit.is_enabled()
}

// OS memory.

#[inline]
pub(crate) fn allow_large_os_pages() -> bool {
    OptionId::AllowLargeOsPages.is_enabled()
}

/// Whether explicit large OS pages (`MAP_HUGETLB`) exist on this platform, are
/// permitted by active guarded sampling, and are enabled by options.
#[inline]
pub(crate) fn effective_allow_large_os_pages<P: Pal>() -> bool {
    os::has_large_pages() && !super::guarded_sampling_enabled::<P>() && allow_large_os_pages()
}

#[inline]
pub(crate) fn thp_policy() -> ThpPolicy {
    ThpPolicy::from_raw(OptionId::AllowThp.get())
}

/// The tag passed to the OS with each mapping (used for accounting on macOS).
#[inline]
pub(crate) fn os_tag() -> i64 {
    OptionId::OsTag.get()
}

/// Whether automatic OS allocation is effectively disallowed (either because
/// the platform has no OS page allocator or `disallow_os_alloc` is set).
#[inline]
pub(crate) fn disallow_os_alloc<P: Pal>() -> bool {
    !P::Memory::SOURCE.has_os_alloc() || OptionId::DisallowOsAlloc.is_enabled()
}

/// A configured NUMA node count (`1..=u8::MAX`), or `None` to ask the OS.
#[inline]
pub(crate) fn numa_node_override() -> Option<u8> {
    let count = OptionId::UseNumaNodes.get();
    (count > 0 && count <= i64::from(u8::MAX)).then_some(count as u8)
}

/// A configured virtual address width, or `None` to ask the OS.
#[inline]
pub(crate) fn max_va_bits(limit: usize) -> Option<usize> {
    let bits = OptionId::MaxVaBits.get_clamp(0, limit as i64) as usize;
    (bits != 0).then_some(bits)
}

#[inline]
pub(crate) fn page_map_commit() -> bool {
    OptionId::PageMapCommit.is_enabled()
}

// Purging.

/// The configured purge delay, as `Config::purge_delay_ms` reports it.
#[inline]
pub(crate) fn purge_delay_ms() -> i64 {
    OptionId::PurgeDelay.get()
}

/// The canonical purge delay used by both OS-level and arena purging.
#[inline]
pub(crate) fn purge_delay() -> PurgeDelay {
    PurgeDelay::from_raw(OptionId::PurgeDelay.get())
}

/// Whether a purge decommits memory (`true`) or only resets it.
#[inline]
pub(crate) fn purge_decommits() -> bool {
    OptionId::PurgeDecommits.is_enabled()
}

/// A configured minimum purge size in bytes, or `None` for the OS default.
#[inline]
pub(crate) fn minimal_purge_size() -> Option<usize> {
    let size = OptionId::MinimalPurgeSize.get_size();
    (size != 0).then_some(size)
}

// Arenas.

#[inline]
pub fn arena_eager_commit() -> ArenaEagerCommit {
    ArenaEagerCommit::from_raw(OptionId::ArenaEagerCommit.get())
}

/// How much to reserve for a new arena in bytes, or `None` to never reserve.
#[inline]
pub(crate) fn arena_reserve() -> Option<usize> {
    let size = OptionId::ArenaReserve.get_size();
    (size != 0).then_some(size)
}

/// The configured largest arena object in bytes, before arena clamping.
#[inline]
pub(crate) fn arena_max_object_size() -> usize {
    OptionId::ArenaMaxObjectSize.get_size()
}

/// Whether arenas are split per NUMA node, each serving the threads that run
/// on its node.
#[inline]
pub(crate) fn arena_is_numa_local() -> bool {
    OptionId::ArenaIsNumaLocal.is_enabled()
}

/// Whether memory mapped for a NUMA node also gets an OS placement policy
/// preferring that node. Off by default: the policy overrides where the
/// application first touches the memory, takes it out of the kernel's
/// automatic NUMA balancing, and outlasts a policy the process sets later.
#[inline]
pub(crate) fn arena_numa_bind() -> bool {
    OptionId::ArenaNumaBind.is_enabled()
}

#[inline]
pub(crate) fn disallow_arena_alloc() -> bool {
    OptionId::DisallowArenaAlloc.is_enabled()
}

// Pages and thread heaps.

#[inline]
pub(crate) fn page_commit_on_demand() -> PageCommitOnDemand {
    PageCommitOnDemand::from_raw(OptionId::PageCommitOnDemand.get())
}

#[inline]
pub(crate) fn generic_collect_limit() -> GenericMaintenanceInterval {
    CompatPolicy::generic_collect_limit_from_raw(OptionId::GenericCollect.get())
}

#[inline]
pub(crate) fn thread_heap_policy() -> ThreadHeapPolicy {
    CompatPolicy::thread_heap_policy_from_raw(OptionId::PageFullRetain.get())
}

/// How many pages a queue search inspects. Read with a plain load: the page
/// search runs on the allocation slow path.
#[inline(always)]
pub(crate) fn page_candidate_limit() -> usize {
    CompatPolicy::page_candidate_limit_from_raw(OptionId::PageMaxCandidates.get())
}

/// Read with a plain load: it runs on the free slow path.
#[inline(always)]
pub(crate) fn reclaim_on_free_mode() -> PageReclaimOnFree {
    PageReclaimOnFree::from_raw(OptionId::PageReclaimOnFree.get())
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
    PageReclaimLimit::from_raw(option.get())
}

// Guarded allocation.

#[inline]
pub(crate) fn guarded_precise() -> bool {
    #[cfg(feature = "guarded")]
    {
        OptionId::GuardedPrecise.is_enabled()
    }
    #[cfg(not(feature = "guarded"))]
    {
        false
    }
}

/// One in how many eligible allocations is guarded; `0` disables sampling.
///
/// A guarded block needs its trailing page protected. Without a page allocator
/// all memory is donated, which is never protected (it is pinned), so nothing
/// is sampled: a sampled block would only cost its padding and a warning.
#[cfg(feature = "guarded")]
#[inline]
pub(crate) fn guarded_sample_rate<P: Pal>() -> usize {
    if !P::Memory::SOURCE.has_os_alloc() {
        return 0;
    }
    OptionId::GuardedSampleRate.get_clamp(0, i64::MAX) as usize
}

/// A fixed sampling seed, or `None` to draw one from the thread's random state.
#[cfg(feature = "guarded")]
#[inline]
pub(crate) fn guarded_sample_seed() -> Option<usize> {
    let seed = OptionId::GuardedSampleSeed.get() as usize;
    (seed != 0).then_some(seed)
}

/// The inclusive size range of guarded allocations, as `(min, max)`.
#[cfg(feature = "guarded")]
#[inline]
pub(crate) fn guarded_size_range() -> (usize, usize) {
    (
        OptionId::GuardedMin.get_size(),
        OptionId::GuardedMax.get_size(),
    )
}
