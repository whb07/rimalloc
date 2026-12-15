//! Primitive OS / platform layer

mod geometry;
#[cfg(test)]
mod tests;

use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::num::NonZeroUsize;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::allocator::arena::MI_ARENA_SLICE_SIZE;
use crate::allocator::init::{_mi_preloading, _mi_subproc};
use crate::allocator::options::{
    _mi_verbose_message, _mi_warning_message_fmt, OptionId, option_get, option_get_size,
    option_is_enabled,
};
use crate::internal::atomic::ReentrantOnce;
use crate::internal::{_mi_align_up, _mi_align_up_ptr, MI_DEBUG, MI_SECURE, MI_TRACK_ENABLED};
use crate::pal::{self, CommitMode, LargePageRequest, OsAllocRequest, OsMemConfig, PageAccess};
use crate::types::{
    CommittedBytes, InitiallyZero, MI_KIB, MI_MAX_VABITS, MI_MIB, MemId, OsMemId, OsMemPtr, Pinned,
    ReservedBytes, Subproc, SubprocPtr,
};

use geometry::{OsAlignment, OsCommitChargeMode, OsFreeBackingRange, OsPageRange};


static MI_NUMA_NODE_COUNT: AtomicUsize = AtomicUsize::new(0);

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
pub(crate) struct OsAllocation {
    pub(crate) ptr: NonNull<c_void>,
    pub(crate) memid: MemId,
}

impl OsAllocation {
    #[inline(always)]
    pub(crate) const fn as_ptr(self) -> *mut c_void {
        self.ptr.as_ptr()
    }
}

/// A successful plain OS allocation that is already committed.
///
/// This records mapping status only; it does not own the mapping or release it
/// automatically.
struct CommittedOsAllocation {
    base: OsMemPtr,
    size: ReservedBytes,
    initially_zero: InitiallyZero,
    pinned: Pinned,
}

const DEFAULT_OS_MEM_CONFIG: OsMemConfig = OsMemConfig {
    page_size: 4096,
    large_page_size: 0,
    alloc_granularity: 4096,
    virtual_address_bits: MI_MAX_VABITS,
    has_overcommit: true,
    has_partial_free: false,
    has_virtual_reserve: true,
    has_transparent_huge_pages: false,
};

struct OsMemConfigCell {
    once: ReentrantOnce,
    config: UnsafeCell<OsMemConfig>,
}

// SAFETY: `config` is initialized once inside `once.call_once` before
// `once.is_done()` becomes true, and is strictly read-only thereafter.
unsafe impl Sync for OsMemConfigCell {}

impl OsMemConfigCell {
    const fn new() -> Self {
        Self {
            once: ReentrantOnce::new(),
            config: UnsafeCell::new(DEFAULT_OS_MEM_CONFIG),
        }
    }

    #[inline]
    fn get(&self) -> &OsMemConfig {
        if !self.once.is_done() {
            self.init_slow();
        }
        // SAFETY: `init_slow` published the initialized configuration before
        // returning; no further writes occur.
        unsafe { &*self.config.get() }
    }

    #[cold]
    #[inline(never)]
    fn init_slow(&self) {
        self.once.call_once(|| {
            let allow_thp = option_is_enabled(OptionId::AllowThp);
            let mut cfg = DEFAULT_OS_MEM_CONFIG;
            pal::mem_init(&mut cfg, allow_thp);
            // SAFETY: initializing a stack-local copy avoids any aliasing
            // hazard if initialization ever re-enters; the single write below
            // happens before `ReentrantOnce` publishes completion.
            unsafe {
                *self.config.get() = cfg;
            }
        });
    }
}

static OS_MEM_CONFIG: OsMemConfigCell = OsMemConfigCell::new();

/// Return the initialized process-global OS memory configuration.
///
/// Early callers such as `mi_valloc`, `mi_pvalloc`, or `mi_good_size` that run
/// before `_MI_PROCESS_ATTACH_CTOR` still observe the host's real OS page size
/// (e.g. 16 KiB on Apple Silicon) without racing `_mi_os_init`.
#[inline]
fn os_mem_config() -> &'static OsMemConfig {
    OS_MEM_CONFIG.get()
}

#[inline]
pub(crate) fn _mi_os_has_overcommit() -> bool {
    os_mem_config().has_overcommit
}

#[inline]
pub(crate) fn _mi_os_has_virtual_reserve() -> bool {
    os_mem_config().has_virtual_reserve
}

#[inline]
pub(crate) fn _mi_os_page_size() -> usize {
    os_mem_config().page_size
}

#[inline]
pub(crate) fn _mi_os_page_size_typed() -> crate::types::OsPageSize {
    let page_size = _mi_os_page_size();
    crate::internal::mi_assert_internal!(page_size > 0);
    // SAFETY: primitive initialization and the assertion establish nonzero size.
    unsafe { crate::types::OsPageSize::new_unchecked(page_size) }
}

#[inline]
pub(crate) fn _mi_os_large_page_size() -> usize {
    let large = os_mem_config().large_page_size;
    if large != 0 {
        large
    } else {
        _mi_os_page_size_typed().get()
    }
}

#[inline]
pub(crate) fn _mi_os_minimal_purge_size() -> usize {
    let minsize = option_get_size(OptionId::MinimalPurgeSize);
    if minsize != 0 {
        _mi_align_up(minsize, _mi_os_page_size_typed().get())
    } else if os_mem_config().has_transparent_huge_pages && option_get(OptionId::AllowThp) == 2 {
        _mi_os_large_page_size()
    } else {
        _mi_os_page_size_typed().get()
    }
}

#[inline]
pub(crate) fn _mi_os_guard_page_size() -> usize {
    let gsize = _mi_os_page_size_typed().get();
    crate::internal::mi_debug_assert!(gsize <= (MI_ARENA_SLICE_SIZE / 4));
    gsize
}

#[inline]
pub(crate) fn _mi_os_virtual_address_bits() -> usize {
    let vbits = os_mem_config().virtual_address_bits;
    crate::internal::mi_debug_assert!(vbits <= MI_MAX_VABITS);
    vbits
}

#[inline]
pub(crate) fn _mi_os_canuse_large_page(size: usize, alignment: usize) -> bool {
    let large_page_size = os_mem_config().large_page_size;
    large_page_size != 0
        && size.is_multiple_of(large_page_size)
        && alignment.is_multiple_of(large_page_size)
}

#[inline]
fn good_alloc_size_for_page_size(size: usize, os_page_size: usize) -> usize {
    let tier = if size < 512 * MI_KIB {
        os_page_size
    } else if size < 2 * MI_MIB {
        64 * MI_KIB
    } else if size < 8 * MI_MIB {
        256 * MI_KIB
    } else if size < 32 * MI_MIB {
        MI_MIB
    } else {
        4 * MI_MIB
    };
    let align_size = tier.max(os_page_size);
    if size >= usize::MAX - align_size {
        size
    } else {
        _mi_align_up(size, align_size)
    }
}

#[inline]
pub(crate) fn _mi_os_good_alloc_size(size: usize) -> usize {
    good_alloc_size_for_page_size(size, _mi_os_page_size_typed().get())
}

#[inline]
pub(crate) fn _mi_os_init() {
    let _ = OS_MEM_CONFIG.get();
}

/// # Safety
/// OS configuration must be initialized and stable. In secure or release
/// builds, the current thread's default heap must remain live and initialized
/// while its random state is advanced.
#[inline(never)]
unsafe fn _mi_os_get_aligned_hint(try_alignment: usize, size: usize) -> *mut c_void {
    use crate::allocator::init::_mi_theap_default;
    use crate::types::{MI_GIB, MI_INTPTR_SIZE};
    use crate::allocator::thread_heap::mi_theap_is_initialized;

    const MI_HINT_ALIGN: usize = 4usize << 20;
    const MI_HINT_BASE: usize = 2usize << 40;
    const MI_HINT_AREA: usize = 4usize << 40;
    const MI_HINT_MAX: usize = 30usize << 40;
    static ALIGNED_BASE: AtomicUsize = AtomicUsize::new(0);

    if MI_INTPTR_SIZE < 8 || try_alignment <= os_mem_config().alloc_granularity {
        return core::ptr::null_mut();
    }
    let virtual_address_bits = os_mem_config().virtual_address_bits;
    if try_alignment > MI_HINT_ALIGN || virtual_address_bits < 46 {
        return core::ptr::null_mut();
    }
    let size = _mi_align_up(size, MI_HINT_ALIGN);
    if size > 16 * MI_GIB {
        return core::ptr::null_mut();
    }
    let size = size.saturating_add(MI_HINT_ALIGN);

    let mut hint = ALIGNED_BASE.fetch_add(size, Ordering::AcqRel);
    if hint == 0 || hint > MI_HINT_MAX {
        let mut init = MI_HINT_BASE;
        if cfg!(feature = "secure") || cfg!(not(debug_assertions)) {
            // SAFETY: the caller keeps the current thread's default heap live
            // for this non-initializing lookup.
            let theap = unsafe { _mi_theap_default() };
            // SAFETY: the lookup returned the current default-heap slot, whose
            // initialized-state field remains readable during this operation.
            if unsafe { !mi_theap_is_initialized(theap) } {
                return core::ptr::null_mut();
            }
            // SAFETY: the initialized default heap is current-thread owned and
            // remains live while its random state is advanced.
            let r = unsafe { crate::allocator::thread_heap::_mi_theap_random_next(theap) };
            init += (MI_HINT_ALIGN * ((r >> 17) & 0xFFFFF)) % MI_HINT_AREA;
        }
        let _ = ALIGNED_BASE.compare_exchange(
            hint.saturating_add(size),
            init,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        hint = ALIGNED_BASE.fetch_add(size, Ordering::AcqRel);
    }
    if !hint.is_multiple_of(MI_HINT_ALIGN) || !hint.is_multiple_of(try_alignment) {
        return core::ptr::null_mut();
    }
    hint as *mut c_void
}

#[inline]
pub(crate) fn _mi_os_secure_guard_page_size() -> usize {
    if MI_SECURE {
        _mi_os_guard_page_size()
    } else {
        0
    }
}

/// # Safety
/// `addr`, when non-null, must designate the live guard page associated with
/// `memid`. For arena memory, the arena prefix and stored callback/argument must
/// remain live and stable, tolerate concurrent arena commit operations, and be
/// valid for a synchronous decommit request. The managed-arena lifecycle must
/// keep the range and argument valid for any later use retained by the callback,
/// and the callback must not unwind.
#[inline(never)]
pub(crate) unsafe fn _mi_os_secure_guard_page_set_at(
    addr: *mut c_void,
    memid: MemId,
) -> bool {
    if addr.is_null() {
        return true;
    }
    if MI_SECURE && !memid.is_pinned() {
        return unsafe { _mi_os_decommit(addr, _mi_os_secure_guard_page_size()) };
    }
    true
}

/// # Safety
/// `addr` must be at least one secure guard page past the live guard range, and
/// `memid` must describe that allocation. OS page configuration must remain
/// initialized and stable. For arena memory, the arena prefix and stored
/// callback/argument must remain live and stable, tolerate concurrent arena
/// commits, and be valid for the synchronous decommit request. The managed-arena
/// lifecycle must cover any later retained use, and the callback must not unwind.
#[inline(never)]
pub(crate) unsafe fn _mi_os_secure_guard_page_set_before(
    addr: *mut c_void,
    memid: MemId,
) -> bool {
    // SAFETY: the caller keeps the preceding guard range and OS page size valid.
    unsafe {
        _mi_os_secure_guard_page_set_at(
            addr.cast::<u8>()
                .sub(_mi_os_secure_guard_page_size())
                .cast::<c_void>(),
            memid,
        )
    }
}

/// # Safety
/// A nonempty `addr..addr+size` must remain a live caller-controlled range
/// suitable for the active primitive commit operation. OS configuration and
/// current subprocess statistics must remain live and initialized, and
/// `stat_size` must match the committed bytes charged on success. Null or empty
/// input is accepted as a successful no-op.
pub(crate) unsafe fn _mi_os_commit_ex(
    addr: *mut c_void,
    size: usize,
    stat_size: CommittedBytes,
) -> Result<InitiallyZero, pal::OsError> {
    // SAFETY: the caller keeps the configuration, subprocess statistics, and
    // nonempty primitive range valid for this coherent commit/accounting epoch.
    unsafe {
        let subproc = _mi_subproc();
        if !subproc.is_null() {
            (*subproc).stats.commit_calls.increase(1);
        }

        let Some(range) =
            OsPageRange::covering(addr, ReservedBytes::new(size), _mi_os_page_size_typed())
        else {
            return Ok(InitiallyZero(false));
        };
        let start = range.start();
        let csize = range.size().get();

        match pal::commit(range.start_non_null(), csize) {
            Ok(outcome) => {
                if !subproc.is_null() {
                    (*subproc).stats.committed.increase(stat_size.get());
                }
                Ok(InitiallyZero(outcome.is_zero))
            }
            Err(err) => {
                _mi_warning_message_fmt(format_args!(
                    "cannot commit OS memory (error: {err}, address: {start:p}, size: 0x{csize:x} bytes)\n",
                ));
                Err(err)
            }
        }
    }
}

/// # Safety
/// A nonempty `addr..addr+size` must remain a live caller-controlled range
/// suitable for the active primitive commit operation. OS configuration and
/// current subprocess statistics must remain live and initialized. Null or
/// empty input is accepted as a successful no-op.
#[inline(never)]
pub(crate) unsafe fn _mi_os_commit(
    addr: *mut c_void,
    size: usize,
) -> Result<InitiallyZero, pal::OsError> {
    // SAFETY: the full range size is also its committed-byte accounting, and
    // the remaining lifetime and primitive requirements are inherited.
    unsafe { _mi_os_commit_ex(addr, size, CommittedBytes::new(size)) }
}

/// # Safety
///
/// `addr..addr+size` must remain a live caller-controlled range suitable for
/// the active primitive decommit operation. OS configuration and current
/// subprocess statistics must remain live, and `stat_size` must match the
/// committed bytes charged if the primitive reports that recommit is needed.
#[inline]
unsafe fn mi_os_decommit_ex(
    addr: *mut c_void,
    size: usize,
    stat_size: CommittedBytes,
) -> Result<pal::DecommitOutcome, pal::OsError> {
    // SAFETY: the caller supplies the live primitive range and exact accounting.
    unsafe {
        let Some(range) =
            OsPageRange::contained(addr, ReservedBytes::new(size), _mi_os_page_size_typed())
        else {
            return Ok(pal::DecommitOutcome {
                needs_recommit: true,
            });
        };
        let start = range.start();
        let csize = range.size().get();

        match pal::decommit(range.start_non_null(), csize) {
            Ok(outcome) => {
                if outcome.needs_recommit {
                    let subproc = _mi_subproc();
                    if !subproc.is_null() {
                        (*subproc).stats.committed.decrease(stat_size.get());
                    }
                }
                Ok(outcome)
            }
            Err(err) => {
                _mi_warning_message_fmt(format_args!(
                    "cannot decommit OS memory (error: {err}, address: {start:p}, size: 0x{csize:x} bytes)\n",
                ));
                crate::internal::mi_assert_internal!(false);
                Err(err)
            }
        }
    }
}

/// # Safety
/// `addr..addr+size` must designate a valid virtual memory range for the active OS primitive layer.
#[inline(never)]
pub(crate) unsafe fn _mi_os_decommit(addr: *mut c_void, size: usize) -> bool {
    // SAFETY: the caller keeps the primitive range live and its full committed
    // size supplies the accounting for an effective decommit.
    unsafe { mi_os_decommit_ex(addr, size, CommittedBytes::new(size)) }.is_ok()
}

/// # Safety
/// A nonempty contained portion of `addr..addr+size` must remain a live
/// caller-controlled range suitable for primitive reset. In high-debug builds
/// it must also be writable. OS configuration, current subprocess statistics,
/// and primitive dispatch must remain initialized and stable. Null, empty, or
/// subpage input is accepted as a successful no-op.
unsafe fn _mi_os_reset(addr: *mut c_void, size: usize) -> bool {
    // SAFETY: the caller keeps initialized OS page configuration stable while
    // the contained reset geometry is derived.
    let page_size = _mi_os_page_size_typed();
    let Some(range) = OsPageRange::contained(addr, ReservedBytes::new(size), page_size) else {
        return true;
    };
    let start = range.start();
    let csize = range.size().get();

    // The noninitializing lookup is safe; the operation contract keeps the
    // returned subprocess statistics live for this synchronous update.
    let subproc = _mi_subproc();
    if !subproc.is_null() {
        // SAFETY: the live subprocess prefix contains aligned atomic statistics;
        // all concurrent accesses to these fields use the atomic MT protocol.
        unsafe {
            (*subproc).stats.reset.increase(csize);
            (*subproc).stats.reset_calls.increase(1);
        }
    }

    if MI_DEBUG && !MI_SECURE && !MI_TRACK_ENABLED {
        // SAFETY: the caller keeps the contained reset range writable in the
        // configuration where debug reset poisoning is enabled.
        unsafe { core::ptr::write_bytes(start, 0, csize) };
    }

    // SAFETY: the validated contained range remains live and suitable for the
    // initialized primitive reset operation.
    if let Err(err) = unsafe { pal::reset(range.start_non_null(), csize) } {
        _mi_warning_message_fmt(format_args!(
            "cannot reset OS memory (error: {err}, address: {start:p}, size: 0x{csize:x} bytes)\n",
        ));
        return false;
    }
    true
}

/// # Safety
/// A nonempty contained portion of `addr..addr+size` must remain a live
/// caller-controlled range suitable for primitive reuse. OS configuration and
/// primitive dispatch must remain initialized and stable. Null, empty, or
/// subpage input is accepted as a no-op.
#[inline(never)]
pub(crate) unsafe fn _mi_os_reuse(addr: *mut c_void, size: usize) {
    // SAFETY: the caller keeps initialized page configuration stable while the
    // contained reuse geometry is derived.
    let Some(range) = OsPageRange::contained(addr, ReservedBytes::new(size), _mi_os_page_size_typed())
    else {
        return;
    };
    let start = range.start();
    let csize = range.size().get();
    // SAFETY: the validated contained range remains live and suitable for the
    // initialized primitive reuse operation.
    if let Err(err) = unsafe { pal::reuse(range.start_non_null(), csize) } {
        _mi_warning_message_fmt(format_args!(
            "cannot reuse OS memory (error: {err}, address: {start:p}, size: 0x{csize:x} bytes)\n",
        ));
    }
}

/// # Safety
/// `p..p+size` must designate a live caller-controlled range that remains valid
/// for the purge operation. When an OS decommit or reset can be selected, the
/// range must be suitable for the active OS primitive layer and its
/// configuration must be initialized. When the decommit branch is selected,
/// all of `size` must be committed bytes charged to the caller.
pub(crate) unsafe fn _mi_os_purge(p: *mut c_void, size: usize) -> bool {
    if option_get(OptionId::PurgeDelay) < 0 {
        return false;
    }

    // SAFETY: the current subproc remains live while its atomic statistics are
    // updated, and all concurrent access to these fields is atomic.
    unsafe {
        let subproc = _mi_subproc();
        if !subproc.is_null() {
            (*subproc).stats.purge_calls.increase(1);
            (*subproc).stats.purged.increase(size);
        }
    }

    if option_is_enabled(OptionId::PurgeDecommits) && !_mi_preloading() {
        // SAFETY: the caller exclusively controls the live reserved range and
        // supplies its exact committed-byte accounting for OS decommit.
        return unsafe { mi_os_decommit_ex(p, size, CommittedBytes::new(size)) }
            .is_ok_and(|outcome| outcome.needs_recommit);
    }

    // SAFETY: the caller exclusively controls the live reserved range for
    // this OS reset operation.
    unsafe { _mi_os_reset(p, size) };
    false
}

/// Apply or remove primitive protection on the contained whole-page range.
///
/// # Safety
/// A nonempty contained portion of `addr..addr+size` must remain a live
/// caller-controlled mapping suitable for the requested primitive protection
/// transition. OS configuration and primitive dispatch must remain initialized
/// and stable, and incompatible concurrent access to the range must be excluded.
#[inline]
unsafe fn mi_os_protectx(addr: *mut c_void, size: usize, protect: bool) -> bool {
    // SAFETY: the caller keeps initialized page configuration stable while the
    // contained protection geometry is derived.
    let Some(range) = OsPageRange::contained(addr, ReservedBytes::new(size), _mi_os_page_size_typed())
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
    if let Err(err) = unsafe { pal::protect(range.start_non_null(), csize, access) } {
        _mi_warning_message_fmt(format_args!(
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
pub(crate) unsafe fn _mi_os_protect(addr: *mut c_void, size: usize) -> bool {
    // SAFETY: the caller's live-range and concurrency contract permits the
    // requested protect transition.
    unsafe { mi_os_protectx(addr, size, true) }
}

/// # Safety
/// A nonempty contained portion of `addr..addr+size` must remain a live mapping
/// suitable for removing primitive protection. OS configuration and dispatch
/// must remain stable, and incompatible concurrent access must be excluded.
#[inline(never)]
pub(crate) unsafe fn _mi_os_unprotect(addr: *mut c_void, size: usize) -> bool {
    // SAFETY: the caller's live-range and concurrency contract permits the
    // requested unprotect transition.
    unsafe { mi_os_protectx(addr, size, false) }
}

/// # Safety
/// When present, `addr..addr+size` must be a primitive OS range that may be
/// released exactly once by the active primitive. The OS configuration must be
/// initialized, `size` must be a nonzero whole number of OS pages, and `commit_size`
/// must match the committed bytes currently charged to this release. A supplied
/// `subproc` must remain live and own that accounting; otherwise the current
/// subprocess lookup and registry must remain stable for the operation. Atomic
/// statistics updates may race, but range reuse or teardown may not. `None` is
/// accepted as a no-op and performs no accounting.
#[inline]
unsafe fn mi_os_prim_free_range(
    addr: Option<NonNull<c_void>>,
    size: ReservedBytes,
    commit_size: CommittedBytes,
    subproc: Option<SubprocPtr>,
) {
    // SAFETY: the caller keeps the primitive range, configuration, subprocess
    // registry, and accounting live for this ordered release/update epoch.
    unsafe {
        crate::internal::mi_assert_internal!(
            size.get().is_multiple_of(_mi_os_page_size_typed().get())
        );
        let Some(addr) = addr else {
            return;
        };
        if let Err(err) = pal::free(addr.cast::<u8>(), size.get()) {
            _mi_warning_message_fmt(format_args!(
                "unable to free OS memory (error: {err}, size: 0x{:x} bytes, address: {:p})\n",
                size.get(),
                addr.as_ptr()
            ));
        }
        let subproc = subproc.or_else(|| SubprocPtr::new(_mi_subproc()));
        if let Some(subproc) = subproc {
            let stats = &(*subproc.as_ptr()).stats;
            if !commit_size.is_zero() {
                stats.committed.decrease(commit_size.get());
            }
            stats.reserved.decrease(size.get());
        }
    }
}

/// Release an OS allocation using its recorded backing metadata.
///
/// # Safety
/// If `memid` decodes as OS memory, it must describe the live backing allocation
/// containing `addr..addr+size`; other MemId kinds are accepted as a no-op. For
/// OS memory, the range must not be concurrently used, reused, or freed, and
/// `still_committed` must describe the usable range's current committed charge.
/// A nonnull `subproc` must remain live and own the allocation's statistics;
/// otherwise current-subprocess lookup must remain valid. OS configuration and
/// primitive dispatch must remain initialized and stable for the release.
#[inline(never)]
pub(crate) unsafe fn _mi_os_free_ex(
    addr: *mut c_void,
    size: usize,
    still_committed: bool,
    memid: MemId,
    subproc: *mut Subproc,
) {
    let Some(memid) = memid.as_os() else {
        return;
    };
    let subproc = SubprocPtr::new(subproc);
    let addr = NonNull::new(addr);
    let size = ReservedBytes::new(size);
    // SAFETY: the raw contract couples the decoded OS MemId, usable range,
    // commitment state, and optional live accounting subprocess for release.
    unsafe {
        _mi_os_free_ex_typed(addr, size, still_committed, memid, subproc);
    }
}

/// Validate and dispatch one OS backing release.
///
/// # Safety
/// `os` must describe the live backing allocation containing `addr` and `size`.
/// The allocation must not be concurrently used, reused, or freed, and
/// `still_committed` must describe the usable range's committed charge. A
/// supplied `subproc` must remain live and own the accounting; otherwise current
/// subprocess lookup must remain valid. OS configuration and primitive dispatch
/// must remain initialized and stable throughout validation and release.
unsafe fn _mi_os_free_ex_typed(
    addr: Option<NonNull<c_void>>,
    size: ReservedBytes,
    still_committed: bool,
    os: OsMemId,
    subproc: Option<SubprocPtr>,
) {
    // SAFETY: the caller keeps the backing, configuration, primitive dispatch,
    // and accounting subprocess valid for this complete plan/dispatch epoch.
    unsafe {
        let normalized_size = if os.size.get() == 0 {
            ReservedBytes::new(_mi_os_good_alloc_size(size.get()))
        } else {
            os.size
        };
        let range = OsFreeBackingRange::from_usable_with_mode(
            addr,
            size,
            os,
            normalized_size,
            still_committed,
            _mi_os_page_size_typed(),
            OsCommitChargeMode::from_config(os_mem_config()),
        );
        crate::internal::mi_assert_internal!(range.is_some());
        let Some(range) = range else { return };
        let addr = range
            .memid
            .base
            .and_then(|base| NonNull::new(base.as_ptr()));
        mi_os_prim_free_range(addr, range.memid.size, range.committed, subproc);
    }
}

/// # Safety
/// `memid` must decode to the live OS backing allocation containing `p..p+size`.
/// The range must remain unused and unreleased during this committed release;
/// OS configuration, primitive dispatch, and current-subprocess lookup must be
/// initialized and stable.
#[inline(never)]
pub(crate) unsafe fn _mi_os_free(p: *mut c_void, size: usize, memid: MemId) {
    // SAFETY: this wrapper supplies full committed accounting and delegates
    // current-subprocess selection while preserving the raw backing contract.
    unsafe { _mi_os_free_ex(p, size, true, memid, core::ptr::null_mut()) };
}

/// # Safety
///
/// The OS configuration must be initialized. `size` must be nonzero and a
/// whole number of OS pages. The primitive allocator and current subprocess
/// statistics must remain live for this synchronous allocation attempt. A
/// non-null primitive result is returned with its reported large/zero flags
/// even when the primitive also reports a diagnostic error code.
#[inline]
unsafe fn mi_os_prim_alloc(
    size: usize,
    mut try_alignment: usize,
    commit: bool,
    mut allow_large: bool,
) -> Option<PrimitiveOsAllocation> {
    // SAFETY: the caller supplies initialized OS configuration and page-sized
    // geometry; raw primitive outputs remain local to this allocation epoch.
    unsafe {
        crate::internal::mi_assert_internal!(
            size > 0 && size.is_multiple_of(_mi_os_page_size_typed().get())
        );
        if size == 0 {
            return None;
        }
        if !commit {
            allow_large = false;
        }
        if try_alignment == 0 {
            try_alignment = 1;
        }

        let large_page_size = os_mem_config().large_page_size;
        if large_page_size > 0
            && size >= 8 * large_page_size
            && try_alignment.is_power_of_two()
            && try_alignment < large_page_size
        {
            try_alignment = large_page_size;
        }

        let size_nz = NonZeroUsize::new(size)?;
        let try_alignment_nz = NonZeroUsize::new(try_alignment)?;
        let hint = if pal::SUPPORTS_ALIGNED_HINT && try_alignment > 1 {
            NonNull::new(_mi_os_get_aligned_hint(try_alignment, size).cast::<u8>())
        } else {
            None
        };

        let large_page_eligible = commit && allow_large && _mi_os_canuse_large_page(size, try_alignment);
        let req = OsAllocRequest {
            size: size_nz,
            try_alignment: try_alignment_nz,
            commit: if commit {
                CommitMode::Commit
            } else {
                CommitMode::ReserveOnly
            },
            hint,
            overcommit: _mi_os_has_overcommit(),
            large_pages: LargePageRequest {
                explicit_hugetlb: large_page_eligible
                    && option_is_enabled(OptionId::AllowLargeOsPages),
                transparent_huge_pages: large_page_eligible
                    && option_is_enabled(OptionId::AllowThp),
            },
            os_tag: option_get(OptionId::OsTag),
        };
        let result = pal::alloc(req);
        if let Err(err) = result {
            _mi_warning_message_fmt(format_args!(
                "unable to allocate OS memory (error: {err}, addr: {:p}, size: 0x{size:x} bytes, align: 0x{try_alignment:x}, commit: {}, allow large: {})\n",
                core::ptr::null_mut::<c_void>(),
                commit as i32,
                allow_large as i32
            ));
        }

        let subproc = _mi_subproc();
        if !subproc.is_null() {
            let stats = &(*subproc).stats;
            stats.mmap_calls.increase(1);
            if result.is_ok() {
                let reserved = ReservedBytes::new(size);
                stats.reserved.increase(reserved.get());
                if commit {
                    let committed = CommittedBytes::new(size);
                    stats.committed.increase(committed.get());
                }
            }
        }
        let alloc = result.ok()?;
        Some(PrimitiveOsAllocation {
            base: OsMemPtr::new(alloc.ptr.as_ptr().cast::<c_void>())?,
            initially_zero: InitiallyZero(alloc.is_zero),
            pinned: Pinned(alloc.is_large),
        })
    }
}

/// Allocate a normalized aligned OS range and return its matching MemId.
///
/// # Safety
/// OS configuration, primitive callbacks, and current subprocess statistics
/// must remain live and initialized for the allocation and any fallback trim or
/// rollback. A successful pair records the mapping and its release metadata but
/// does not provide exclusive ownership or automatic cleanup. The tuple's
/// usable aligned address may be interior to or after the MemId's OS backing
/// base; the MemId base and size govern backing release and accounting.
unsafe fn mi_os_alloc_aligned_memid(
    size: usize,
    alignment: usize,
    commit: bool,
    allow_large: bool,
) -> Option<(NonNull<c_void>, MemId)> {
    if size == 0 {
        return None;
    }
    // Where memory cannot be decommitted or reserved uncommitted, it is
    // committed whatever was asked. Record that, so a caller zeroes memory the
    // platform did not report as zero instead of expecting a later commit to
    // produce zeroes, and `os_commit` is only called after a real decommit.
    let has_virtual_reserve = _mi_os_has_virtual_reserve();
    let commit = commit || !pal::can_decommit() || !has_virtual_reserve;

    // SAFETY: initialized stable OS configuration supplies the page size used
    // by allocation-size normalization.
    let size = _mi_os_good_alloc_size(size);
    let os_page_size = _mi_os_page_size_typed();
    let alignment = OsAlignment::normalized(alignment, os_page_size)?;

    let try_direct_alloc =
        alignment.get() <= os_mem_config().alloc_granularity || alignment.get() <= size / 4;

    let mut os_is_large = false;
    let mut os_is_zero = false;
    let os_base: *mut c_void;
    let mut os_size = size;
    let mut p: *mut c_void = core::ptr::null_mut();

    if try_direct_alloc {
        // SAFETY: normalized `size` is a nonzero page multiple; OS configuration
        // and current subprocess statistics remain live for the attempt.
        let allocation = unsafe { mi_os_prim_alloc(size, alignment.get(), commit, allow_large) };
        if let Some(PrimitiveOsAllocation {
            base,
            initially_zero,
            pinned,
        }) = allocation
        {
            p = base.as_ptr();
            os_is_large = pinned.0;
            os_is_zero = initially_zero.0;
        }
    }

    if !p.is_null() && crate::internal::_mi_is_aligned(p, alignment.get()) {
        os_base = p;
    } else {
        if !p.is_null() {
            // SAFETY: this rejected direct mapping is exactly `size` bytes;
            // committed accounting matches the allocation request.
            unsafe {
                mi_os_prim_free_range(
                    NonNull::new(p),
                    ReservedBytes::new(size),
                    CommittedBytes::new(if commit { size } else { 0 }),
                    None,
                )
            };
        }
        let over_size = alignment.overreserve(size)?;
        if !os_mem_config().has_partial_free {
            // Without virtual reserve, `os_alloc` always returns committed
            // memory (`commit` is forced true above) and `os_commit` is only
            // valid after an explicit decommit; charge the full `over_size`
            // directly. With virtual reserve, reserve uncommitted and commit
            // only the aligned `p..p+size` sub-range when requested.
            // SAFETY: checked `over_size` remains a nonzero page multiple; OS
            // configuration and subprocess statistics are live for the attempt.
            let allocation = unsafe { mi_os_prim_alloc(over_size, 1, !has_virtual_reserve, false) };
            let PrimitiveOsAllocation {
                base,
                initially_zero,
                pinned,
            } = allocation?;
            p = base.as_ptr();
            os_is_large = pinned.0;
            os_is_zero = initially_zero.0;

            os_base = p;
            os_size = over_size;
            p = _mi_align_up_ptr(p, alignment.get());

            if has_virtual_reserve && commit {
                // SAFETY: `p..p+size` lies within the live uncommitted over-reserve;
                // successful commitment charges exactly `size` bytes.
                let Ok(initially_zero) = (unsafe { _mi_os_commit(p, size) }) else {
                    // SAFETY: commit failure leaves the full over-reserve releasable
                    // with zero committed-byte accounting.
                    unsafe {
                        mi_os_prim_free_range(
                            NonNull::new(os_base),
                            ReservedBytes::new(over_size),
                            CommittedBytes::new(0),
                            None,
                        )
                    };
                    return None;
                };
                os_is_zero = initially_zero.0;
            }
        } else {
            // SAFETY: checked `over_size` remains a nonzero page multiple; OS
            // configuration and subprocess statistics are live for the attempt.
            let allocation = unsafe { mi_os_prim_alloc(over_size, 1, commit, false) };
            let PrimitiveOsAllocation {
                base,
                initially_zero,
                pinned,
            } = allocation?;
            p = base.as_ptr();
            os_is_large = pinned.0;
            os_is_zero = initially_zero.0;

            let aligned_p = _mi_align_up_ptr(p, alignment.get());
            let pre_size = aligned_p as usize - p as usize;
            // SAFETY: stable initialized page size rounds the retained middle;
            // checked over-reservation bounds the result within `over_size`.
            let mid_size = _mi_align_up(size, _mi_os_page_size_typed().get());
            let post_size = over_size - pre_size - mid_size;

            if pre_size > 0 {
                // SAFETY: the nonempty prefix is the first `pre_size` bytes of
                // the live over-reserve and carries matching commit accounting.
                unsafe {
                    mi_os_prim_free_range(
                        NonNull::new(p),
                        ReservedBytes::new(pre_size),
                        CommittedBytes::new(if commit { pre_size } else { 0 }),
                        None,
                    )
                };
            }
            if post_size > 0 {
                // SAFETY: checked middle and prefix sizes keep this projection
                // within the live over-reserved allocation.
                let post = unsafe { aligned_p.cast::<u8>().add(mid_size) }.cast::<c_void>();
                // SAFETY: the nonempty suffix spans the remaining `post_size`
                // bytes and carries matching commit accounting.
                unsafe {
                    mi_os_prim_free_range(
                        NonNull::new(post),
                        ReservedBytes::new(post_size),
                        CommittedBytes::new(if commit { post_size } else { 0 }),
                        None,
                    )
                };
            }

            p = aligned_p;
            os_base = aligned_p;
            os_size = mid_size;
        }
    }

    let p = NonNull::new(p)?;
    let os_base = OsMemPtr::new(os_base)?;
    let memid = MemId::os(
        Some(os_base),
        crate::types::ReservedBytes::new(os_size),
        crate::types::InitiallyCommitted(commit),
        crate::types::InitiallyZero(os_is_zero),
        crate::types::Pinned(os_is_large),
    );
    Some((p, memid))
}

/// Allocate committed OS backing for a plain allocation request.
///
/// # Safety
/// OS configuration, primitive dispatch, and current subprocess statistics
/// must remain live and initialized for this synchronous allocation attempt.
/// A successful result records its mapping status but provides no automatic
/// release or exclusive ownership.
#[inline]
unsafe fn mi_os_alloc_committed(size: usize) -> Option<CommittedOsAllocation> {
    if size == 0 {
        return None;
    }
    // SAFETY: stable initialized OS configuration supplies the page size used
    // to normalize this nonzero allocation request.
    let size = _mi_os_good_alloc_size(size);
    // SAFETY: normalized `size` is a nonzero page multiple, and the caller keeps
    // primitive configuration and subprocess statistics live for the attempt.
    let allocation = unsafe { mi_os_prim_alloc(size, 0, true, false) };
    let PrimitiveOsAllocation {
        base,
        initially_zero,
        pinned,
    } = allocation?;
    Some(CommittedOsAllocation {
        base,
        size: ReservedBytes::new(size),
        initially_zero,
        pinned,
    })
}

/// # Safety
/// OS configuration, primitive dispatch, and current subprocess statistics must
/// remain live and initialized. On success, the caller must eventually release
/// the returned mapping with its paired [`MemId`].
#[inline(never)]
pub(crate) unsafe fn _mi_os_alloc(size: usize) -> Option<OsAllocation> {
    if size == 0 {
        return None;
    }

    let CommittedOsAllocation {
        base,
        size,
        initially_zero,
        pinned,
    } = unsafe { mi_os_alloc_committed(size) }?;
    let ptr = NonNull::new(base.as_ptr())?;
    let memid = MemId::os(
        Some(base),
        size,
        crate::types::InitiallyCommitted(true),
        initially_zero,
        pinned,
    );
    Some(OsAllocation { ptr, memid })
}

/// # Safety
/// OS configuration, primitive dispatch, and current subprocess statistics must
/// remain live and initialized. On success, the caller must eventually release
/// the returned mapping with its paired [`MemId`].
#[inline(never)]
pub(crate) unsafe fn _mi_os_zalloc(size: usize) -> Option<OsAllocation> {
    if size == 0 {
        return None;
    }

    let CommittedOsAllocation {
        base,
        size: backing_size,
        initially_zero,
        pinned,
    } = unsafe { mi_os_alloc_committed(size) }?;
    let ptr = NonNull::new(base.as_ptr())?;
    if !initially_zero.0 {
        // SAFETY: the successful committed mapping is writable for at least the
        // original requested `size`.
        unsafe { crate::pal::memset_fast(ptr.as_ptr().cast::<u8>(), 0, size) };
    }
    let memid = MemId::os(
        Some(base),
        backing_size,
        crate::types::InitiallyCommitted(true),
        InitiallyZero(true),
        pinned,
    );
    Some(OsAllocation { ptr, memid })
}

/// # Safety
/// OS configuration, primitive dispatch, and current subprocess statistics must
/// remain live and initialized. On success, the caller must eventually release
/// the returned mapping with its paired [`MemId`].
#[inline(never)]
pub(crate) unsafe fn _mi_os_alloc_aligned(
    size: usize,
    alignment: usize,
    commit: bool,
    allow_large: bool,
) -> Option<OsAllocation> {
    if size == 0 {
        return None;
    }

    let (p, memid) = unsafe { mi_os_alloc_aligned_memid(size, alignment, commit, allow_large) }?;
    Some(OsAllocation {
        ptr: NonNull::new(p.as_ptr())?,
        memid,
    })
}

/// # Safety
/// `offset` must be within `size`. OS configuration, primitive dispatch, and
/// current subprocess statistics must remain live and initialized.
pub(crate) unsafe fn _mi_os_alloc_aligned_at_offset(
    size: usize,
    alignment: usize,
    offset: usize,
    commit: bool,
    allow_large: bool,
) -> Option<OsAllocation> {
    let os_page_size = _mi_os_page_size_typed();
    if offset > size {
        return None;
    }
    let alignment = OsAlignment::from_page_multiple(alignment, os_page_size)?;
    if offset == 0 {
        return unsafe { _mi_os_alloc_aligned(size, alignment.get(), commit, allow_large) };
    }

    let extra = alignment
        .align_up(offset)
        .and_then(|aligned| aligned.checked_sub(offset))?;
    let oversize = size.checked_add(extra).filter(|total| *total < usize::MAX)?;
    let _ = allow_large;
    // Do not request pinned large OS pages when `offset > 0`: a sub-hugepage
    // leading `extra` prefix cannot be partially decommitted from a pinned mapping.
    let alloc = unsafe { _mi_os_alloc_aligned(oversize, alignment.get(), commit, false) }?;
    let start = alloc.as_ptr();

    let p = unsafe { start.cast::<u8>().add(extra) }.cast::<c_void>();
    crate::internal::mi_assert!(unsafe {
        crate::internal::_mi_is_aligned(p.cast::<u8>().add(offset).cast(), alignment.get())
    });
    if commit
        && OsCommitChargeMode::from_config(os_mem_config()) == OsCommitChargeMode::UsableSubrange
        && extra >= os_page_size.get()
        && let Some(range) = OsPageRange::covering(start, ReservedBytes::new(extra), os_page_size)
    {
        let dstart = range.start();
        let dsize = range.size().get();
        // SAFETY: OS memory callers preserve memid, page-size, and alignment contracts.
        if let Err(err) = unsafe { pal::decommit(range.start_non_null(), dsize) } {
            _mi_warning_message_fmt(format_args!(
                "unable to decommit OS memory (error: {err}, address: {dstart:p}, size: 0x{dsize:x} bytes)\n",
            ));
        } else {
            // Deduct the decommitted leading `extra` prefix from `stats.committed`
            // so `OsFreeBackingRange` (`UsableSubrange`) balances to exact zero
            // when `p..p + size` is later freed.
            unsafe {
                let subproc = _mi_subproc();
                if !subproc.is_null() {
                    (*subproc).stats.committed.decrease(dsize);
                }
            }
        }
    }
    Some(OsAllocation {
        ptr: NonNull::new(p)?,
        memid: alloc.memid,
    })
}

/// Return the process-wide NUMA node count, initializing its atomic cache when needed.
///
/// The allocator lifecycle completes `_mi_os_init` and primitive dispatch
/// initialization before NUMA queries become reachable, and never mutates the
/// platform NUMA dispatch statics afterward.
#[inline(never)]
pub(crate) fn _mi_os_numa_node_count() -> i32 {
    let mut count = MI_NUMA_NODE_COUNT.load(Ordering::Acquire);
    if count == 0 {
        let ncount = option_get(OptionId::UseNumaNodes);
        count = if ncount > 0 && ncount < i32::MAX as _ {
            ncount as usize
        } else {
            // SAFETY: allocator lifecycle completed `_mi_os_init` and primitive
            // initialization, and excludes concurrent or subsequent mutation of
            // Windows dynamic-dispatch statics. The primitive synchronously owns
            // every syscall/path/output buffer used by this query.
            let n = pal::numa_node_count();
            if n == 0 || n > i32::MAX as usize {
                1
            } else {
                n
            }
        };
        MI_NUMA_NODE_COUNT.store(count, Ordering::Release);
        if count > 1 {
            _mi_verbose_message(format_args!("using {} numa regions\n", count));
        }
    }
    crate::internal::mi_assert_internal!(count > 0 && count <= i32::MAX as usize);
    count as i32
}

#[inline]
/// Query the current node after allocator lifecycle has frozen primitive NUMA dispatch.
fn mi_os_numa_node_get() -> i32 {
    let numa_count = _mi_os_numa_node_count();
    if numa_count <= 1 {
        return 0;
    }
    // SAFETY: allocator lifecycle completed `_mi_os_init` and primitive
    // initialization, and excludes concurrent or subsequent mutation of Windows
    // dynamic-dispatch statics. The primitive keeps its processor/node syscall
    // outputs in valid local storage for the synchronous query.
    let n = pal::numa_node();
    let mut numa_node = if n < i32::MAX as usize { n as i32 } else { 0 };
    if numa_node >= numa_count {
        numa_node %= numa_count;
    }
    numa_node
}

/// Return the current process NUMA node normalized to the cached node count.
/// Allocator lifecycle guarantees primitive initialization and freezes the
/// platform NUMA dispatch statics before this API becomes reachable.
#[inline(never)]
fn _mi_os_numa_node() -> i32 {
    if MI_NUMA_NODE_COUNT.load(Ordering::Relaxed) == 1 {
        0
    } else {
        mi_os_numa_node_get()
    }
}

/// Return the current process NUMA node in its scalar domain type. Allocator
/// lifecycle guarantees primitive initialization before this API is used.
#[inline]
pub(crate) fn _mi_os_numa_node_typed() -> crate::types::NumaNode {
    crate::types::NumaNode::new(_mi_os_numa_node())
}
