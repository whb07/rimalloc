use core::mem::size_of;
use core::ptr;

use super::*;
#[cfg(not(miri))]
use crate::allocator::init::tests::is_child_running;
use crate::allocator::memid::{InitiallyCommitted, InitiallyZero, OsMemId, Pinned};
use crate::allocator::scalar::OsPageSize;
use crate::pal::tests::node_mask;
use crate::test_pal::TestPal as P;

fn page_size(size: usize) -> OsPageSize {
    // SAFETY: every test page size is explicitly nonzero.
    unsafe { OsPageSize::new_unchecked(size) }
}

fn aligned_ptr(storage: &mut [u8], alignment: usize) -> *mut u8 {
    ptr_align_up(storage.as_mut_ptr(), alignment)
}

#[test]
fn os_commit_no_effective_range_reports_success_without_zeroing() {
    // SAFETY: null and empty input is the documented no-op case; default OS
    // configuration and subprocess statistics remain live for the call.
    let result = unsafe { commit::<P>(ptr::null_mut(), 0) };
    assert_eq!(result.ok(), Some(InitiallyZero(false)));
}

#[test]
fn aligned_allocation_rejects_zero_without_inert_memid() {
    // SAFETY: zero size returns before consulting OS configuration or
    // attempting any primitive allocation.
    let result = unsafe { alloc_aligned::<P>(0, 1, true, false, NumaNode::Any) };
    assert!(result.is_none());
}

#[test]
fn plain_allocators_return_none_for_zero_size() {
    // SAFETY: zero size rejects before consulting OS configuration or
    // invoking a primitive allocation.
    assert!(unsafe { zalloc::<P>(0, NumaNode::Any) }.is_none());
}

fn assert_range(range: OsPageRange, start: usize, size: usize) {
    assert_eq!(range.start().as_ptr().addr(), start);
    assert_eq!(range.size(), ReservedBytes::new(size));
}

fn os_memid(base: *mut u8, size: usize) -> OsMemId {
    OsMemId {
        base: OsMemPtr::new(base),
        size: ReservedBytes::new(size),
        uncommitted_tail_pages: 0,
        initially_committed: InitiallyCommitted(true),
        initially_zero: InitiallyZero(false),
        pinned: Pinned(false),
    }
}

fn primitive_plan(range: OsFreeBackingRange) -> (OsMemPtr, ReservedBytes, CommittedBytes) {
    (range.memid.base.unwrap(), range.memid.size, range.committed)
}

#[test]
fn os_alignment_normalizes_checked_page_geometry() {
    let page = page_size(16);
    assert!(OsAlignment::normalized(0, page).is_none());
    assert_eq!(OsAlignment::normalized(1, page).unwrap().get(), 16);
    assert_eq!(OsAlignment::normalized(16, page).unwrap().get(), 16);
    assert_eq!(OsAlignment::normalized(17, page).unwrap().get(), 32);
    assert!(OsAlignment::normalized(48, page).is_none());
    assert!(OsAlignment::normalized(usize::MAX, page).is_none());
}

#[test]
fn os_alignment_preserves_offset_page_multiple_boundary() {
    let page = page_size(16);
    assert!(OsAlignment::from_page_multiple(0, page).is_none());
    assert!(OsAlignment::from_page_multiple(1, page).is_none());
    assert_eq!(OsAlignment::from_page_multiple(16, page).unwrap().get(), 16);
    assert!(OsAlignment::from_page_multiple(17, page).is_none());
    assert!(OsAlignment::from_page_multiple(48, page).is_none());
    assert!(OsAlignment::from_page_multiple(usize::MAX, page).is_none());
}

#[test]
fn os_alignment_checks_align_up_and_overreserve_overflow() {
    let alignment = OsAlignment::normalized(32, page_size(16)).unwrap();
    assert_eq!(alignment.align_up(0), Some(0));
    assert_eq!(alignment.align_up(1), Some(32));
    assert_eq!(alignment.align_up(32), Some(32));
    assert_eq!(alignment.align_up(33), Some(64));
    assert_eq!(alignment.align_up(usize::MAX), None);
    assert_eq!(alignment.overreserve(usize::MAX - 33), Some(usize::MAX - 1));
    assert_eq!(alignment.overreserve(usize::MAX - 32), None);
    assert_eq!(alignment.overreserve(usize::MAX - 31), None);
}

#[test]
fn os_alignment_has_scalar_layout() {
    assert_eq!(size_of::<OsAlignment>(), size_of::<usize>());
}

#[test]
fn os_page_range_rejects_null_and_zero() {
    let page = page_size(16);
    assert!(OsPageRange::covering(ptr::null_mut(), ReservedBytes::new(16), page).is_none());
    assert!(OsPageRange::contained(ptr::null_mut(), ReservedBytes::new(16), page).is_none());

    let mut storage = [0u8; 64];
    let aligned = aligned_ptr(&mut storage, page.get());
    let misaligned = aligned.map_addr(|address| address + 1);
    assert!(OsPageRange::covering(aligned, ReservedBytes::new(0), page).is_none());
    assert!(OsPageRange::contained(aligned, ReservedBytes::new(0), page).is_none());
    assert!(OsPageRange::covering(misaligned, ReservedBytes::new(0), page).is_none());
    assert!(OsPageRange::contained(misaligned, ReservedBytes::new(0), page).is_none());
}

#[test]
fn os_page_range_handles_exact_and_straddled_intervals() {
    let page = page_size(16);
    let mut storage = [0u8; 128];
    let aligned = aligned_ptr(&mut storage, page.get());
    let start = aligned.addr();

    assert_range(
        OsPageRange::covering(aligned, ReservedBytes::new(16), page).unwrap(),
        start,
        16,
    );
    assert_range(
        OsPageRange::contained(aligned, ReservedBytes::new(16), page).unwrap(),
        start,
        16,
    );

    let misaligned = aligned.map_addr(|address| address + 3);
    assert_range(
        OsPageRange::covering(misaligned, ReservedBytes::new(30), page).unwrap(),
        start,
        48,
    );
    assert_range(
        OsPageRange::contained(misaligned, ReservedBytes::new(30), page).unwrap(),
        start + 16,
        16,
    );
}

#[test]
fn os_page_range_rejects_interior_subpage_and_tracks_one_past() {
    let page = page_size(16);
    let mut storage = [0u8; 64];
    let aligned = aligned_ptr(&mut storage, page.get());
    let start = aligned.addr();
    let interior = aligned.map_addr(|address| address + 1);

    assert!(OsPageRange::contained(interior, ReservedBytes::new(14), page).is_none());
    let range = OsPageRange::covering(interior, ReservedBytes::new(14), page).unwrap();
    assert_eq!(
        range.start().as_ptr().addr() + range.size().get(),
        start + 16
    );
}

#[test]
fn os_page_range_supports_non_power_of_two_pages() {
    let page = page_size(6);
    let mut storage = [0u8; 64];
    let aligned = aligned_ptr(&mut storage, page.get());
    let start = aligned.addr();
    let interior = aligned.map_addr(|address| address + 1);

    assert_range(
        OsPageRange::covering(interior, ReservedBytes::new(11), page).unwrap(),
        start,
        12,
    );
    assert_range(
        OsPageRange::contained(interior, ReservedBytes::new(11), page).unwrap(),
        start + 6,
        6,
    );
}

#[test]
fn os_page_range_rejects_end_and_alignment_overflow() {
    let page = page_size(16);
    let mut storage = [0u8; 64];
    let aligned = aligned_ptr(&mut storage, page.get());
    let address = aligned.addr();

    assert!(OsPageRange::covering(aligned, ReservedBytes::new(usize::MAX), page).is_none());
    assert!(OsPageRange::contained(aligned, ReservedBytes::new(usize::MAX), page).is_none());
    let end_at_max = ReservedBytes::new(usize::MAX - address);
    assert!(OsPageRange::covering(aligned, end_at_max, page).is_none());

    let near_zero = ptr::without_provenance_mut::<u8>(1);
    assert!(OsPageRange::covering(near_zero, ReservedBytes::new(1), page).is_none());

    let near_max = ptr::without_provenance_mut::<u8>(usize::MAX - 1);
    assert!(OsPageRange::contained(near_max, ReservedBytes::new(1), page).is_none());
}

#[test]
fn os_page_range_has_compact_geometry_layout() {
    assert_eq!(size_of::<OsPageRange>(), 2 * size_of::<usize>());
}

#[test]
fn os_free_backing_range_validates_interior_usable_geometry() {
    let page = page_size(16);
    let mut storage = [0u8; 128];
    let base = aligned_ptr(&mut storage, page.get());
    let usable = NonNull::new(base.map_addr(|address| address + 16));
    let os = os_memid(base, 64);

    // Without an uncommitted tail, all pages from `align_down(offset)` to
    // `backing_size` are committed even when `usable_size` is smaller (e.g.
    // after `good_alloc_size` tier rounding).
    let range =
        OsFreeBackingRange::from_usable(usable, ReservedBytes::new(32), os, true, page).unwrap();
    let (range_base, range_size, committed) = primitive_plan(range);
    assert_eq!(range_base.as_ptr(), base);
    assert_eq!(range_size, ReservedBytes::new(64));
    assert_eq!(committed.get(), 48);

    // With an uncommitted tail (Windows over-reserve without partial unmap),
    // the tail is excluded from `committed` even when `usable_size` spans to
    // the end of the reservation (`PageRef::full_size`).
    let mut os_with_tail = os_memid(base, 64);
    os_with_tail.uncommitted_tail_pages = 1;
    let tailed =
        OsFreeBackingRange::from_usable(usable, ReservedBytes::new(48), os_with_tail, true, page)
            .unwrap();
    assert_eq!(primitive_plan(tailed).2.get(), 32);

    let full_range = OsFreeBackingRange::from_usable_with_mode(
        usable,
        ReservedBytes::new(32),
        os_memid(base, 64),
        true,
        page,
        OsCommitChargeMode::FullBacking,
    )
    .unwrap();
    assert_eq!(primitive_plan(full_range).2.get(), 64);

    let os = os_memid(base, 64);
    let uncommitted =
        OsFreeBackingRange::from_usable(usable, ReservedBytes::new(32), os, false, page).unwrap();
    assert_eq!(primitive_plan(uncommitted).2.get(), 0);
}

#[test]
fn os_free_backing_range_rejects_invalid_backing_geometry() {
    let page = page_size(16);
    let mut storage = [0u8; 128];
    let base = aligned_ptr(&mut storage, page.get());
    let usable = NonNull::new(base.map_addr(|address| address + 16));

    let zero_size = os_memid(base, 0);
    assert!(
        OsFreeBackingRange::from_usable(usable, ReservedBytes::new(16), zero_size, true, page)
            .is_none()
    );

    let missing_base = os_memid(ptr::null_mut(), 64);
    assert!(
        OsFreeBackingRange::from_usable(usable, ReservedBytes::new(16), missing_base, true, page)
            .is_none()
    );
    let valid = os_memid(base, 64);
    assert!(
        OsFreeBackingRange::from_usable(None, ReservedBytes::new(16), valid, true, page).is_none()
    );

    let non_page_multiple = os_memid(base, 24);
    assert!(
        OsFreeBackingRange::from_usable(
            usable,
            ReservedBytes::new(8),
            non_page_multiple,
            true,
            page,
        )
        .is_none()
    );
    let misaligned_base = os_memid(base.map_addr(|address| address + 1), 64);
    assert!(
        OsFreeBackingRange::from_usable(
            usable,
            ReservedBytes::new(8),
            misaligned_base,
            true,
            page,
        )
        .is_none()
    );
    let base_after_usable = os_memid(base.map_addr(|address| address + 32), 64);
    assert!(
        OsFreeBackingRange::from_usable(
            usable,
            ReservedBytes::new(8),
            base_after_usable,
            true,
            page,
        )
        .is_none()
    );
    let too_small = os_memid(base, 32);
    assert!(
        OsFreeBackingRange::from_usable(usable, ReservedBytes::new(17), too_small, true, page)
            .is_none()
    );
}

#[test]
fn os_free_backing_range_preserves_pinned_flag() {
    let page = page_size(16);
    let mut storage = [0u8; 128];
    let base = aligned_ptr(&mut storage, page.get());
    let usable = NonNull::new(base);

    let mut pinned_normal = os_memid(base, 64);
    pinned_normal.pinned = Pinned(true);
    let plan =
        OsFreeBackingRange::from_usable(usable, ReservedBytes::new(16), pinned_normal, true, page)
            .unwrap();
    assert!(plan.memid.pinned.0);
}

#[test]
fn prop_good_alloc_size_is_always_multiple_of_page_size() {
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    let mut rng = StdRng::seed_from_u64(0x05A1_10C1);
    for shift in 12..=22 {
        let page_size = 1usize << shift; // 4 KiB ..= 4 MiB
        for &size in &[
            1,
            page_size - 1,
            page_size,
            page_size + 1,
            512 * KIB,
            2 * MIB + 64 * KIB,
            8 * MIB + 1,
            32 * MIB + 1,
        ] {
            let good = good_alloc_size_for_page_size(size, page_size);
            assert!(good >= size, "size={size} page_size={page_size}");
            assert_eq!(
                good % page_size,
                0,
                "good={good:#x} not multiple of page_size={page_size:#x} for size={size:#x}"
            );
        }
        for _ in 0..64 {
            let size = rng.gen_range(1..=(64 * MIB));
            let good = good_alloc_size_for_page_size(size, page_size);
            assert!(good >= size);
            assert_eq!(good % page_size, 0);
        }
        assert_eq!(
            good_alloc_size_for_page_size(usize::MAX, page_size),
            usize::MAX
        );
    }
}

#[test]
fn os_free_backing_range_rejects_checked_arithmetic_overflow() {
    let page = page_size(16);
    let base = ptr::without_provenance_mut::<u8>(16);
    let usable = NonNull::new(ptr::without_provenance_mut::<u8>(usize::MAX - 8));
    let bounded = os_memid(base, usize::MAX - 15);
    assert!(
        OsFreeBackingRange::from_usable(usable, ReservedBytes::new(32), bounded, true, page)
            .is_none()
    );

    let unknown_size = os_memid(base, 0);
    assert!(
        OsFreeBackingRange::from_usable(usable, ReservedBytes::new(0), unknown_size, true, page)
            .is_none()
    );
}

/// Property test: `OsFreeBackingRange::from_usable_with_mode` must accurately account
/// for `uncommitted_tail_pages` across both `UsableSubrange` and `FullBacking` modes,
/// and `OsPageRange::contained` must never extend past `extra` into the usable block.
#[test]
fn prop_os_free_backing_range_tracks_uncommitted_tail_pages() {
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    let iters = if cfg!(miri) { 24 } else { 256 };
    let mut rng = StdRng::seed_from_u64(0x05F8_0001);
    for _ in 0..iters {
        let psize = [4096usize, 16384, 65536][rng.gen_range(0..3)];
        let page = page_size(psize);
        let pre_pages = rng.gen_range(0..=8usize);
        let usable_pages = rng.gen_range(1..=16usize);
        let tail_pages = rng.gen_range(0..=8usize);
        let total_pages = pre_pages + usable_pages + tail_pages;

        let base_addr = rng.gen_range(1..=1024usize) * psize;
        let intra_off = if pre_pages == 0 {
            0
        } else {
            rng.gen_range(0..psize)
        };
        let usable_offset = pre_pages * psize + intra_off;
        let usable_size = usable_pages * psize - intra_off;
        let backing_size = total_pages * psize;

        let base = ptr::without_provenance_mut::<u8>(base_addr);
        let usable = NonNull::new(ptr::without_provenance_mut::<u8>(base_addr + usable_offset));
        let os = OsMemId {
            base: OsMemPtr::new(base),
            size: ReservedBytes::new(backing_size),
            uncommitted_tail_pages: tail_pages as u32,
            initially_committed: InitiallyCommitted(true),
            initially_zero: InitiallyZero(false),
            pinned: Pinned(false),
        };

        let subrange_committed = OsFreeBackingRange::from_usable_with_mode(
            usable,
            ReservedBytes::new(usable_size),
            os,
            true,
            page,
            OsCommitChargeMode::UsableSubrange,
        )
        .expect("valid subrange backing");
        let expected_sub = backing_size - (tail_pages * psize) - (pre_pages * psize);
        assert_eq!(subrange_committed.committed.get(), expected_sub);

        let subrange_uncommitted = OsFreeBackingRange::from_usable_with_mode(
            usable,
            ReservedBytes::new(usable_size),
            os,
            false,
            page,
            OsCommitChargeMode::UsableSubrange,
        )
        .expect("valid uncommitted backing");
        assert_eq!(subrange_uncommitted.committed.get(), 0);

        let full_committed = OsFreeBackingRange::from_usable_with_mode(
            usable,
            ReservedBytes::new(usable_size),
            os,
            true,
            page,
            OsCommitChargeMode::FullBacking,
        )
        .expect("valid full backing");
        assert_eq!(full_committed.committed.get(), backing_size);

        // `OsPageRange::contained(base, usable_offset, page)` must stay strictly inside
        // `[base, base + usable_offset)` and never enter the usable block even when
        // `usable_offset` is not page-aligned.
        if let Some(prefix_range) =
            OsPageRange::contained(base, ReservedBytes::new(usable_offset), page)
        {
            assert!(prefix_range.start().addr().get() >= base_addr);
            assert!(
                prefix_range.start().addr().get() + prefix_range.size().get()
                    <= base_addr + usable_offset
            );
        }
    }
}

#[test]
fn allow_thp_dynamic_toggle_updates_minimal_purge_size() {
    #[cfg(not(miri))]
    {
        const CHILD_ENV: &str = "RIMALLOC_THP_PROBE_TEST_CHILD";
        const EXPECT_THP_ENV: &str = "RIMALLOC_THP_PROBE_EXPECT_HOST";
        const TEST_NAME: &str =
            "allocator::os::tests::allow_thp_dynamic_toggle_updates_minimal_purge_size";

        if std::env::var_os(CHILD_ENV).is_none() {
            let host_has_thp = mem_config::<P>().has_transparent_huge_pages();
            let current_exe = std::env::current_exe().expect("current test executable path");
            let status = std::process::Command::new(current_exe)
                .arg("--exact")
                .arg(TEST_NAME)
                .arg("--nocapture")
                .env(CHILD_ENV, "1")
                .env(EXPECT_THP_ENV, if host_has_thp { "1" } else { "0" })
                .env("RIMALLOC_ALLOW_THP", "0")
                .status()
                .expect("run THP probe child process");
            assert!(
                status.success(),
                "THP probe child process failed with status {status}"
            );
            return;
        }

        // Fresh process with `RIMALLOC_ALLOW_THP=0`: `P::Memory::mem_config::<P>()` must still
        // probe host THP support so toggling `AllowThp` later takes effect.
        assert!(!crate::allocator::options::thp_policy::<P>().is_enabled());
        let expected_host_thp = std::env::var_os(EXPECT_THP_ENV).as_deref() == Some("1".as_ref());
        let cfg = mem_config::<P>();
        assert_eq!(cfg.has_transparent_huge_pages(), expected_host_thp);
    }

    let cfg = mem_config::<P>();
    let mut options = crate::allocator::options::OptionOverrides::<P>::lock();
    options.set(crate::allocator::options::OptionId::MinimalPurgeSize, 0);
    options.set(crate::allocator::options::OptionId::AllowThp, 0);
    assert_eq!(minimal_purge_size::<P>(), cfg.page_size());

    // The test platform reports huge pages of a known size, so the THP-sized
    // purge is checked on every host.
    assert!(cfg.has_transparent_huge_pages());
    assert_eq!(cfg.large_page_size(), crate::test_pal::LARGE_PAGE_SIZE);
    options.set(crate::allocator::options::OptionId::AllowThp, 1);
    assert_eq!(minimal_purge_size::<P>(), cfg.page_size());
    options.set(crate::allocator::options::OptionId::AllowThp, 2);
    assert_eq!(minimal_purge_size::<P>(), cfg.large_page_size());
}

/// A platform whose `mem_config` breaks a geometry rule stops at the
/// allocator's first read of it, with the rule named, in every build profile:
/// nothing downstream is reached with a zero page size.
#[cfg(all(unix, not(miri)))]
#[test]
fn invalid_mem_config_aborts_at_first_use_naming_the_rule() {
    use crate::pal::contract::{
        CommitOutcome, DecommitOutcome, OsAlloc, OsAllocRequest, PageAccess,
    };
    use crate::pal::{Memory, OsError};
    use core::ptr::NonNull;
    use std::os::unix::process::ExitStatusExt;

    type Inner = <P as Pal>::Memory;
    struct ZeroPageMemory;
    // SAFETY: forwards every operation to the test platform's memory part;
    // only the reported geometry is wrong, which is what is under test.
    unsafe impl Memory for ZeroPageMemory {
        const OS_ALLOC_AVAILABLE: bool = Inner::OS_ALLOC_AVAILABLE;
        const HAS_VIRTUAL_RESERVE: bool = Inner::HAS_VIRTUAL_RESERVE;
        const SUPPORTS_ALIGNED_HINT: bool = Inner::SUPPORTS_ALIGNED_HINT;
        const FOREIGN_POINTERS: bool = Inner::FOREIGN_POINTERS;
        const ADDRESS_BASE: bool = Inner::ADDRESS_BASE;

        fn mem_config() -> MemConfig {
            MemConfig::new(0, 4096, crate::allocator::config::MAX_VA_BITS)
        }
        unsafe fn alloc(req: OsAllocRequest) -> Result<OsAlloc, OsError> {
            unsafe { Inner::alloc(req) }
        }
        unsafe fn free(addr: NonNull<u8>, size: usize) -> Result<(), OsError> {
            unsafe { Inner::free(addr, size) }
        }
        unsafe fn commit(start: NonNull<u8>, size: usize) -> Result<CommitOutcome, OsError> {
            unsafe { Inner::commit(start, size) }
        }
        unsafe fn decommit(start: NonNull<u8>, size: usize) -> Result<DecommitOutcome, OsError> {
            unsafe { Inner::decommit(start, size) }
        }
        unsafe fn reset(start: NonNull<u8>, size: usize) -> Result<(), OsError> {
            unsafe { Inner::reset(start, size) }
        }
        unsafe fn protect(
            start: NonNull<u8>,
            size: usize,
            access: PageAccess,
        ) -> Result<(), OsError> {
            unsafe { Inner::protect(start, size, access) }
        }
    }
    struct ZeroPagePal;
    // SAFETY: the test platform with one part replaced; used alone in a child
    // process, which it is expected to abort.
    unsafe impl Pal for ZeroPagePal {
        type Tls = <P as Pal>::Tls;
        type Memory = ZeroPageMemory;
        type Lock = <P as Pal>::Lock;
        type Threads = <P as Pal>::Threads;
        type Services = <P as Pal>::Services;
    }

    const CHILD_ENV: &str = "RIMALLOC_TEST_INVALID_MEM_CONFIG_CHILD";
    if std::env::var_os(CHILD_ENV).is_some() {
        crate::Allocator::<ZeroPagePal>::new().init();
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .env(CHILD_ENV, "1")
        .args([
            "--exact",
            "allocator::os::tests::invalid_mem_config_aborts_at_first_use_naming_the_rule",
        ])
        .output()
        .expect("spawn child");
    assert_eq!(
        output.status.signal(),
        Some(libc::SIGABRT),
        "an invalid mem_config must abort, got {}",
        output.status
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("invalid Memory::mem_config: page_size must be"),
        "the abort did not name the rule: {stderr}"
    );
}

/// A platform's `decommit` may refuse. The range then stays committed and
/// charged, an aligned-offset allocation whose unused prefix could not be
/// returned still stands with balanced accounting, and no build aborts.
/// Without a page allocator, `Memory::free` is never called: every range was
/// carved from a donated region.
#[cfg(all(unix, not(miri)))]
#[test]
fn platform_decommit_refusal_and_donated_memory_are_tolerated() {
    use crate::pal::contract::{
        CommitOutcome, DecommitOutcome, OsAlloc, OsAllocRequest, PageAccess,
    };
    use crate::pal::{Memory, OsError};
    use core::marker::PhantomData;
    use core::ptr::NonNull;
    use core::sync::atomic::{AtomicUsize, Ordering};

    static DECOMMITS: AtomicUsize = AtomicUsize::new(0);
    static FREES: AtomicUsize = AtomicUsize::new(0);

    /// Leaks what it allocates (the child process exits), refuses every
    /// decommit, and counts the calls.
    struct RefusingMemory<const OS_ALLOC: bool>;
    // SAFETY: allocations are fresh, aligned, exclusively owned and zeroed;
    // nothing is ever released or protected.
    unsafe impl<const OS_ALLOC: bool> Memory for RefusingMemory<OS_ALLOC> {
        const OS_ALLOC_AVAILABLE: bool = OS_ALLOC;
        const HAS_VIRTUAL_RESERVE: bool = false;
        const SUPPORTS_ALIGNED_HINT: bool = false;
        const FOREIGN_POINTERS: bool = false;
        const ADDRESS_BASE: bool = false;
        const ARENA_RESERVE_BYTES_BY_DEFAULT: usize = 64 * 1024 * 1024;

        fn mem_config() -> MemConfig {
            MemConfig::new(4096, 4096, crate::allocator::config::MAX_VA_BITS)
                .with_can_decommit(true)
                .with_partial_free(true)
        }
        unsafe fn alloc(req: OsAllocRequest) -> Result<OsAlloc, OsError> {
            let layout = std::alloc::Layout::from_size_align(
                req.size.get(),
                req.try_alignment.get().max(4096),
            )
            .map_err(|_| OsError::ENOMEM)?;
            // SAFETY: the size is nonzero.
            let ptr =
                NonNull::new(unsafe { std::alloc::alloc_zeroed(layout) }).ok_or(OsError::ENOMEM)?;
            Ok(OsAlloc {
                ptr,
                is_large: false,
                is_zero: true,
            })
        }
        unsafe fn free(_addr: NonNull<u8>, _size: usize) -> Result<(), OsError> {
            FREES.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        unsafe fn commit(_start: NonNull<u8>, _size: usize) -> Result<CommitOutcome, OsError> {
            Ok(CommitOutcome { is_zero: false })
        }
        unsafe fn decommit(_start: NonNull<u8>, _size: usize) -> Result<DecommitOutcome, OsError> {
            DECOMMITS.fetch_add(1, Ordering::Relaxed);
            Err(OsError::ENOMEM)
        }
        unsafe fn reset(_start: NonNull<u8>, _size: usize) -> Result<(), OsError> {
            Ok(())
        }
        unsafe fn protect(
            _start: NonNull<u8>,
            _size: usize,
            _access: PageAccess,
        ) -> Result<(), OsError> {
            Err(OsError::ENOSYS)
        }
    }
    struct RefusingPal<const OS_ALLOC: bool>(PhantomData<()>);
    // SAFETY: the test platform with its memory part replaced; used alone in
    // a child process.
    unsafe impl<const OS_ALLOC: bool> Pal for RefusingPal<OS_ALLOC> {
        type Tls = <P as Pal>::Tls;
        type Memory = RefusingMemory<OS_ALLOC>;
        type Lock = <P as Pal>::Lock;
        type Threads = <P as Pal>::Threads;
        type Services = <P as Pal>::Services;
    }

    const CHILD_ENV: &str = "RIMALLOC_TEST_REFUSING_MEMORY_CHILD";
    match std::env::var(CHILD_ENV).as_deref() {
        Ok("decommit") => {
            type Q = RefusingPal<true>;
            crate::Allocator::<Q>::new().init();
            const SIZE: usize = 1 << 20;
            const ALIGN: usize = 128 << 10;
            const OFFSET: usize = 64 << 10;
            // SAFETY: the platform is initialized; the block is freed once
            // with the memid it was allocated with.
            unsafe {
                let committed = subproc_stats().committed.current();
                let refused = DECOMMITS.load(Ordering::Relaxed);
                let block =
                    alloc_aligned_at_offset::<Q>(SIZE, ALIGN, OFFSET, true, false, NumaNode::Any)
                        .expect("the allocation stands when its prefix cannot be decommitted");
                assert!(
                    DECOMMITS.load(Ordering::Relaxed) > refused,
                    "the prefix decommit was not attempted, so nothing was tested"
                );
                assert!((block.as_ptr().addr() + OFFSET).is_multiple_of(ALIGN));
                block.as_ptr().write_bytes(0x5a, SIZE);
                // The refused range stays committed and charged.
                let charged = subproc_stats().committed.current();
                assert!(!decommit_effective::<Q>(block.as_ptr(), SIZE));
                assert_eq!(subproc_stats().committed.current(), charged);
                free::<Q>(block.as_ptr(), SIZE, block.memid);
                assert_eq!(subproc_stats().committed.current(), committed);
            }
        }
        Ok("donated") => {
            type Q = RefusingPal<false>;
            let stats = subproc_stats();
            stats.reserved.increase(4096);
            let page = std::alloc::Layout::from_size_align(4096, 4096).unwrap();
            // SAFETY: a live page-sized, page-aligned range standing in for
            // memory carved from a donated region.
            unsafe {
                let range = NonNull::new(std::alloc::alloc(page)).unwrap();
                free_raw_range::<Q>(
                    range,
                    ReservedBytes::new(4096),
                    CommittedBytes::new(0),
                    None,
                );
            }
            assert_eq!(FREES.load(Ordering::Relaxed), 0);
        }
        Ok(other) => panic!("unknown child mode {other}"),
        Err(_) => {
            for mode in ["decommit", "donated"] {
                let output =
                    std::process::Command::new(std::env::current_exe().expect("test binary"))
                        .env(CHILD_ENV, mode)
                        .args([
                            "--exact",
                            "allocator::os::tests::platform_decommit_refusal_and_donated_memory_are_tolerated",
                        ])
                        .output()
                        .expect("spawn child");
                assert!(
                    output.status.success(),
                    "{mode}: {}\n{}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
    }
}

#[test]
fn numa_node_mask_handles_all_four_words_and_truncation() {
    let mut mask = pal::NumaNodeMask::EMPTY;
    assert!(mask.is_empty());
    assert_eq!(mask.count(), 0);
    assert_eq!(mask.nth(0), None);

    let nodes = [0u8, 2, 63, 64, 127, 128, 191, 192, 255];
    for &n in &nodes {
        mask.set(n);
    }
    assert!(!mask.is_empty());
    assert_eq!(mask.count(), nodes.len());
    for (i, &expected) in nodes.iter().enumerate() {
        assert!(mask.contains(expected));
        assert_eq!(mask.nth(i), Some(expected));
    }
    assert_eq!(mask.nth(nodes.len()), None);

    let truncated = mask.truncate_to(4);
    assert_eq!(truncated.count(), 4);
    assert_eq!(truncated.nth(0), Some(0));
    assert_eq!(truncated.nth(1), Some(2));
    assert_eq!(truncated.nth(2), Some(63));
    assert_eq!(truncated.nth(3), Some(64));
    assert!(!truncated.contains(127));
}

/// A topology on a platform that knows nothing beyond the allowed nodes.
fn plain_topology(allowed: pal::NumaNodeMask, cap: Option<u8>) -> super::NumaTopology {
    super::NumaTopology::resolve(allowed, cap, || None, |_, _| None)
}

#[test]
fn numa_topology_preserves_sparse_ids_and_caps_without_inventing_nodes() {
    // 1. Single-node host with `use_numa_nodes = 4` must NOT invent fake nodes.
    let single = plain_topology(pal::NumaNodeMask::SINGLE_ZERO, Some(4));
    assert_eq!(single.count(), 1);
    assert_eq!(single.resolve_raw_node(0), NumaNode::Any);
    assert_eq!(single.resolve_raw_node(3), NumaNode::Any);

    // 2. Container pinned to single non-zero node `{1}` takes the zero-overhead single-node path.
    let pinned = plain_topology(node_mask(&[1]), None);
    assert_eq!(pinned.count(), 1);
    assert_eq!(pinned.resolve_raw_node(1), NumaNode::Any);

    // 3. Sparse multi-node topology `{0, 2, 5}` preserves real node IDs instead of folding `% 3`.
    let sparse = node_mask(&[0, 2, 5]);
    let topo = plain_topology(sparse, None);
    assert_eq!(topo.count(), 3);
    assert_eq!(topo.resolve_raw_node(0), NumaNode::Node(0));
    assert_eq!(topo.resolve_raw_node(2), NumaNode::Node(2));
    assert_eq!(topo.resolve_raw_node(5), NumaNode::Node(5));
    // Out-of-mask CPU node folds deterministically onto an active allowed node.
    assert_eq!(topo.resolve_raw_node(3), NumaNode::Node(0));
    assert_eq!(topo.resolve_raw_node(4), NumaNode::Node(2));

    // 4. `use_numa_nodes = 2` narrows `{0, 2, 5}` to `{0, 2}`.
    let capped = plain_topology(sparse, Some(2));
    assert_eq!(capped.count(), 2);
    assert_eq!(capped.resolve_raw_node(0), NumaNode::Node(0));
    assert_eq!(capped.resolve_raw_node(2), NumaNode::Node(2));
    assert_eq!(capped.resolve_raw_node(5), NumaNode::Node(2));

    // 5. `use_numa_nodes = 1` cleanly disables NUMA partitioning on a multi-node host.
    let disabled = plain_topology(sparse, Some(1));
    assert_eq!(disabled.count(), 1);
    assert_eq!(disabled.resolve_raw_node(2), NumaNode::Any);
}

#[test]
fn numa_topology_follows_cpu_nodes_and_homes_the_rest_on_the_nearest() {
    // Nodes 0 and 1 have CPUs and memory. Node 2 has CPUs only and is nearest
    // to node 1. Node 3 has memory only.
    let allowed = node_mask(&[0, 1, 3]);
    let cpus = node_mask(&[0, 1, 2]);
    let nearest = |node: u8, among: pal::NumaNodeMask| {
        (node == 2)
            .then(|| [1u8, 0, 3].into_iter().find(|&n| among.contains(n)))
            .flatten()
    };
    let topo = super::NumaTopology::resolve(allowed, None, || Some(cpus), nearest);
    // Node 3 is nobody's home, so arenas are split across nodes 0 and 1 only.
    assert_eq!(topo.count(), 2);
    assert_eq!(topo.resolve_raw_node(0), NumaNode::Node(0));
    assert_eq!(topo.resolve_raw_node(1), NumaNode::Node(1));
    // Node 2's threads go to the nearest node, not to `2 % count`.
    assert_eq!(topo.resolve_raw_node(2), NumaNode::Node(1));
    // A node nothing is known about still resolves to an active node.
    assert!(matches!(topo.resolve_raw_node(3), NumaNode::Node(0 | 1)));
    assert!(matches!(topo.resolve_raw_node(700), NumaNode::Node(0 | 1)));

    // CPUs on one node plus a memory-only node is a single-node topology.
    let tiered =
        super::NumaTopology::resolve(node_mask(&[0, 1]), None, || Some(node_mask(&[0])), nearest);
    assert_eq!(tiered.count(), 1);
    assert_eq!(tiered.resolve_raw_node(0), NumaNode::Any);

    // Without distances, or with an answer outside the candidates, node 2
    // folds by its number as before.
    for answer in [None, Some(7)] {
        let folded = super::NumaTopology::resolve(allowed, None, || Some(cpus), |_, _| answer);
        assert_eq!(folded.count(), 2);
        assert_eq!(folded.resolve_raw_node(2), NumaNode::Node(0));
    }

    // `use_numa_nodes = 2` on four full nodes keeps {0, 1}; the threads of
    // nodes 2 and 3 go to whichever of those is nearest.
    let all = node_mask(&[0, 1, 2, 3]);
    let capped = super::NumaTopology::resolve(
        all,
        Some(2),
        || Some(all),
        |node, among| {
            let home = if node == 2 { 1 } else { 0 };
            among.contains(home).then_some(home)
        },
    );
    assert_eq!(capped.count(), 2);
    assert_eq!(capped.resolve_raw_node(2), NumaNode::Node(1));
    assert_eq!(capped.resolve_raw_node(3), NumaNode::Node(0));

    // The platform is not asked about CPUs when one node is allowed.
    let single = super::NumaTopology::resolve(
        pal::NumaNodeMask::SINGLE_ZERO,
        None,
        || panic!("CPU nodes are not needed for one allowed node"),
        |_, _| panic!("distances are not needed for one allowed node"),
    );
    assert_eq!(single.count(), 1);
}

#[cfg(not(miri))]
#[test]
fn use_numa_nodes_env_caps_but_never_exceeds_host_topology() {
    const TEST: &str =
        "allocator::os::tests::use_numa_nodes_env_caps_but_never_exceeds_host_topology";

    for cap in ["1", "8"] {
        let envs = [("RIMALLOC_USE_NUMA_NODES", cap)];
        if !is_child_running("RIMALLOC_NUMA_CAP_TEST_CHILD", TEST, &envs) {
            continue;
        }
        if std::env::var("RIMALLOC_USE_NUMA_NODES").as_deref() == Ok("1") {
            assert_eq!(super::numa_node_count::<P>(), 1);
            assert_eq!(super::effective_numa_node::<P>(), NumaNode::Any);
        } else {
            // Memory-only nodes are nobody's home, so the count can be lower
            // than the allowed nodes, but never higher.
            let host_count = <P as Pal>::Services::numa_node_mask()
                .count()
                .clamp(1, usize::from(u8::MAX)) as u8;
            let expected = super::NumaTopology::resolve(
                <P as Pal>::Services::numa_node_mask(),
                Some(8),
                <P as Pal>::Services::numa_cpu_node_mask,
                <P as Pal>::Services::numa_nearest_node,
            )
            .count();
            assert_eq!(super::numa_node_count::<P>(), expected);
            assert!(expected >= 1 && expected <= host_count.min(8));
        }
        return;
    }
}

/// Whether this is the child process that `test` runs in, on its own, to stand
/// in for a two-node machine. Otherwise runs that child and checks that it passes.
///
/// The child starts with arenas disallowed, and `test` allows them once it has
/// called [`pretend_to_run_on_node`]: with `interpose` the test harness allocates
/// first, and its arena would belong to no node.
#[cfg(not(miri))]
fn is_two_node_child(test: &str, reclaim_on_free: &str) -> bool {
    let envs = [
        ("RIMALLOC_ARENA_IS_NUMA_LOCAL", "1"),
        ("RIMALLOC_DISALLOW_ARENA_ALLOC", "1"),
        // A sampled guarded block gets a page of its own, which breaks the counts.
        ("RIMALLOC_GUARDED_SAMPLE_RATE", "0"),
        ("RIMALLOC_PAGE_RECLAIM_ON_FREE", reclaim_on_free),
    ];
    is_child_running("RIMALLOC_TEST_TWO_NODE_CHILD", test, &envs)
}

/// Puts every thread of this process on `node` of a two-node machine, whatever
/// the host has.
///
/// # Safety
/// The process runs one test, and no other thread is using the allocator.
#[cfg(not(miri))]
unsafe fn pretend_to_run_on_node(node: u8) {
    let _ = numa_node_count::<P>();
    // SAFETY: the topology is initialized (above), so this is the only access.
    unsafe {
        *NUMA_TOPOLOGY.value.as_ptr() = NumaTopology {
            count: 2,
            home: [node; 256],
        };
    }
    NUMA_NODE_COUNT.store(2, Ordering::Release);
    assert_eq!(effective_numa_node::<P>(), NumaNode::Node(node));
}

/// The page of a live block.
///
/// # Safety
/// `block` must be a live block; the page is only valid while it is.
#[cfg(not(miri))]
unsafe fn page_of(block: usize) -> crate::allocator::page::PagePtr {
    // SAFETY: the caller's live block keeps its page registered.
    unsafe { crate::allocator::page_map::lookup::<P, _>(block as *mut core::ffi::c_void) }
        .expect("a live block")
}

/// The node of the arena that a live block's page is in.
///
/// # Safety
/// `block` must be a live block.
#[cfg(not(miri))]
unsafe fn arena_node(block: usize) -> NumaNode {
    // SAFETY: the caller's live block keeps its page initialized.
    let memid = unsafe { page_of(block).as_held() }.memid();
    memid.as_arena().expect("an arena page").arena().numa_node()
}

/// Work that moves to another node takes over the half-empty pages it left
/// behind once there are many, and uses fresh local memory while there are few.
#[cfg(not(miri))]
#[test]
fn a_backlog_of_abandoned_pages_is_reused_from_another_node() {
    use crate::allocator::alloc::malloc;
    use crate::allocator::config::SMALL_PAGE_SIZE;
    use crate::allocator::free::free;
    use crate::allocator::heap::ABANDONED_BACKLOG_BYTES;
    use crate::allocator::options::{OptionId, OptionOverrides};
    use core::ffi::c_void;
    use std::vec::Vec;

    const SIZE: usize = 1000;
    const BACKLOG_PAGES: usize = ABANDONED_BACKLOG_BYTES / SMALL_PAGE_SIZE;

    if !is_two_node_child(
        "allocator::os::tests::a_backlog_of_abandoned_pages_is_reused_from_another_node",
        "same_thread",
    ) {
        return;
    }

    let mut options = OptionOverrides::<P>::lock();
    // One live block in each of `BACKLOG_PAGES` pages of a thread that
    // has exited.
    let leave_pages_behind = || {
        let (mut kept, mut others) = (Vec::new(), Vec::new());
        while kept.len() < BACKLOG_PAGES {
            let block = malloc::<P>(SIZE) as usize;
            // SAFETY: none of these blocks is freed before the loop ends.
            let page = unsafe { page_of(block) };
            if kept.iter().any(|&(_, seen)| seen == page.as_ptr() as usize) {
                others.push(block);
            } else {
                kept.push((block, page.as_ptr() as usize));
            }
        }
        for block in others {
            // SAFETY: a live block, freed once.
            unsafe { free::<P>(block as *mut c_void) };
        }
        kept.into_iter().map(|(block, _)| block).collect::<Vec<_>>()
    };
    // The node a new thread, with no page of its own, gets its page from.
    let node_of_next_page = || {
        std::thread::spawn(|| {
            let block = malloc::<P>(SIZE) as usize;
            // SAFETY: the block is live until it is freed here, once.
            unsafe {
                let node = arena_node(block);
                free::<P>(block as *mut c_void);
                node
            }
        })
        .join()
        .unwrap()
    };

    // SAFETY: no other thread runs during a call that moves the process, and
    // every kept block is freed once.
    unsafe {
        pretend_to_run_on_node(0);
        options.set_enabled(OptionId::DisallowArenaAlloc, false);
        let kept = std::thread::spawn(leave_pages_behind).join().unwrap();
        assert!(kept.iter().all(|&b| arena_node(b) == NumaNode::Node(0)));

        pretend_to_run_on_node(1);
        assert_eq!(node_of_next_page(), NumaNode::Node(0));
        // Emptying one page releases it, which leaves one too few.
        free::<P>(kept[0] as *mut c_void);
        assert_eq!(node_of_next_page(), NumaNode::Node(1));
        for &block in &kept[1..] {
            free::<P>(block as *mut c_void);
        }
    }
}

/// Work that moves to another node does not keep the memory it freed on the old
/// one resident as well: as the new node grows, the old one gives memory back
/// long before its purge is due.
#[cfg(not(miri))]
#[test]
fn growth_on_one_node_releases_idle_memory_on_another() {
    use crate::allocator::alloc::malloc;
    use crate::allocator::arena::{GROWTH_STEP_SLICES, IDLE_ELSEWHERE_SLICES};
    use crate::allocator::config::ARENA_SLICE_SIZE;
    use crate::allocator::free::free;
    use crate::allocator::options::{OptionId, OptionOverrides};
    use crate::allocator::scalar::ArenaIndex;
    use core::ffi::c_void;
    use std::vec::Vec;

    const SIZE: usize = MIB;
    const BLOCKS: usize = 2 * IDLE_ELSEWHERE_SLICES * ARENA_SLICE_SIZE / SIZE;

    if !is_two_node_child(
        "allocator::os::tests::growth_on_one_node_releases_idle_memory_on_another",
        "same_thread",
    ) {
        return;
    }

    let mut options = OptionOverrides::<P>::lock();
    options.set(OptionId::PurgeDelay, 3_600_000);
    let allocate = || {
        (0..BLOCKS)
            .map(|_| malloc::<P>(SIZE) as usize)
            .collect::<Vec<_>>()
    };
    let idle_slices_on = |node: u8| -> usize {
        let subproc = crate::allocator::init::current_subproc();
        ArenaIndex::iter_up_to(subproc.arena_count(Ordering::Acquire))
            .filter_map(|index| subproc.arena_at(index))
            .filter(|arena| arena.numa_node() == NumaNode::Node(node))
            .map(|arena| arena.slices_purge().popcount_shared(&arena.slices_free()))
            .sum()
    };

    // SAFETY: this is the only thread, and every block is freed once.
    unsafe {
        pretend_to_run_on_node(0);
        options.set_enabled(OptionId::DisallowArenaAlloc, false);
        for block in allocate() {
            free::<P>(block as *mut c_void);
        }
        crate::allocator::thread_heap::collect::<P>(false);
        assert!(idle_slices_on(0) > IDLE_ELSEWHERE_SLICES + 2 * GROWTH_STEP_SLICES);

        pretend_to_run_on_node(1);
        let blocks = allocate();
        assert!(blocks.iter().all(|&b| arena_node(b) == NumaNode::Node(1)));
        assert!(idle_slices_on(0) <= IDLE_ELSEWHERE_SLICES + GROWTH_STEP_SLICES);
        for block in blocks {
            free::<P>(block as *mut c_void);
        }
    }
}

/// The topology follows the memory policy the process started with, so it is
/// read before any thread can have set one of its own.
#[cfg(not(miri))]
#[test]
fn the_topology_is_known_before_the_first_allocation() {
    if is_two_node_child(
        "allocator::os::tests::the_topology_is_known_before_the_first_allocation",
        "same_thread",
    ) {
        assert_eq!(NUMA_NODE_COUNT.load(Ordering::Relaxed), 0);
        // The core has no loader hook; its embedder runs this at start-up.
        unsafe { crate::allocator::init::process_init::<P>() };
        assert_ne!(NUMA_NODE_COUNT.load(Ordering::Relaxed), 0);
    }
}

/// A thread that moved to another node still takes back a page it abandoned on
/// the old one, on the first free into it. Another thread's page is adopted only
/// by a thread on the page's node.
#[cfg(not(miri))]
#[test]
fn a_moved_thread_takes_back_its_own_page_and_adopts_only_local_ones() {
    use crate::allocator::alloc::malloc;
    use crate::allocator::free::free;
    use crate::allocator::init::default_theap;
    use crate::allocator::options::{OptionId, OptionOverrides};
    use core::ffi::c_void;

    const SIZE: usize = 1000;

    if !is_two_node_child(
        "allocator::os::tests::a_moved_thread_takes_back_its_own_page_and_adopts_only_local_ones",
        "cross_thread",
    ) {
        return;
    }

    let mut options = OptionOverrides::<P>::lock();
    // SAFETY (the `unsafe` blocks of these closures): each is only asked about a
    // live block, whose page stays registered and initialized meanwhile.
    let page_of = |block: usize| unsafe { page_of(block) };
    let is_abandoned = move |block: usize| unsafe { page_of(block).as_live() }.is_abandoned();
    let is_mine =
        |block: usize| unsafe { page_of(block).as_held().theap() == default_theap::<P>() };
    // The blocks of one abandoned page among many of one size, if the build
    // abandons full pages at all.
    let fill_and_find_abandoned = move || -> Option<std::vec::Vec<usize>> {
        let mut blocks: std::vec::Vec<usize> =
            (0..64 * 16).map(|_| malloc::<P>(SIZE) as usize).collect();
        let page = page_of(blocks.iter().copied().find(|&block| is_abandoned(block))?);
        blocks.retain(|&block| page_of(block) == page);
        Some(blocks)
    };

    // SAFETY: the other thread below runs only between the calls that move this
    // one, and every block is freed at most once.
    unsafe {
        pretend_to_run_on_node(0);
        options.set_enabled(OptionId::DisallowArenaAlloc, false);
        let Some(own) = fill_and_find_abandoned() else {
            return;
        };
        assert_eq!(arena_node(own[0]), NumaNode::Node(0));
        pretend_to_run_on_node(1);
        free::<P>(own[0] as *mut c_void);
        assert!(!is_abandoned(own[1]) && is_mine(own[1]));

        pretend_to_run_on_node(0);
        let other = std::thread::spawn(fill_and_find_abandoned)
            .join()
            .unwrap()
            .expect("this build abandons full pages");
        assert_eq!(arena_node(other[0]), NumaNode::Node(0));
        pretend_to_run_on_node(1);
        let (freed, kept) = other.split_at(other.len() / 2);
        for &block in freed {
            free::<P>(block as *mut c_void);
        }
        assert!(is_abandoned(kept[0]));
        pretend_to_run_on_node(0);
        free::<P>(kept[0] as *mut c_void);
        assert!(!is_abandoned(kept[1]) && is_mine(kept[1]));
    }
}
