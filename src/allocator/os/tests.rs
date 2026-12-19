use core::mem::size_of;
use core::ptr;

use super::*;
use crate::allocator::memid::{InitiallyCommitted, InitiallyZero, OsMemId, Pinned};
use crate::allocator::scalar::OsPageSize;

#[cfg(all(unix, rimalloc_os_process))]
#[test]
fn committed_aligned_os_trim_balances_reserved_and_committed_stats() {
    const CHILD_ENV: &str = "RIMALLOC_TEST_OS_TRIM_STATS_CHILD";
    if std::env::var_os(CHILD_ENV).is_none() {
        // Process-wide OS stats are shared across parallel `--lib` tests;
        // isolate in a dedicated child process so we can assert exact balance.
        let exe = std::env::current_exe().expect("current test binary");
        let status = std::process::Command::new(exe)
            .env(CHILD_ENV, "1")
            .args([
                "--exact",
                "allocator::os::tests::committed_aligned_os_trim_balances_reserved_and_committed_stats",
                "--nocapture",
            ])
            .status()
            .expect("spawn os trim stats child");
        assert!(status.success(), "os trim stats child failed: {status}");
        return;
    }
    unsafe {
        crate::allocator::init::process_init();
        let page = super::page_size();
        let size = page;
        let alignment = page.checked_mul(256).unwrap();
        assert!(alignment.is_power_of_two());

        let alloc_and_check = || {
            let alloc = alloc_aligned(size, alignment, true, false).expect("aligned OS allocation");
            let p = alloc.as_ptr();
            let memid = alloc.memid;
            let os = memid.as_os().expect("expected OS memid");
            assert_eq!(os.base.map(OsMemPtr::as_ptr), Some(p));
            assert_eq!(os.size.get(), size);
            assert_eq!((p as usize) % alignment, 0);
            (p, memid)
        };

        let free_os = |(p, memid): (*mut u8, MemId)| {
            free(p, size, memid);
        };

        // Warm process-global OS configuration before measuring.
        free_os(alloc_and_check());

        let baseline = crate::allocator::stats::summary();

        // Repeating 16 rounds would leak 16 * 256 * page_size if over-aligned
        // prefix/suffix trimming forgot to deduct trimmed bytes from stats.
        for _ in 0..16 {
            let p = alloc_and_check();
            free_os(p);
        }

        let after = crate::allocator::stats::summary();
        assert_eq!(
            after.reserved_current, baseline.reserved_current,
            "reserved bytes drifted across aligned OS trim rounds",
        );
        assert_eq!(
            after.committed_current, baseline.committed_current,
            "committed bytes drifted across aligned OS trim rounds",
        );
    }
}

#[cfg(all(unix, rimalloc_os_process))]
#[test]
fn unix_prim_decommit_and_recommit_round_trip() {
    unsafe {
        crate::allocator::init::process_init();
        let page_size = super::page_size();
        let size = page_size * 4;
        let req = OsAllocRequest {
            size: NonZeroUsize::new(size).unwrap(),
            try_alignment: NonZeroUsize::new(page_size).unwrap(),
            commit: CommitMode::Commit,
            hint: None,
            overcommit: has_overcommit(),
            large_pages: LargePageRequest::default(),
            os_tag: 254,
        };
        let alloc = pal::alloc(req).expect("PAL alloc must succeed");

        // Dirty the mapping, decommit the middle two pages, then recommit and verify writable.
        alloc.ptr.as_ptr().write_bytes(0xAB, size);
        let mid = NonNull::new_unchecked(alloc.ptr.as_ptr().add(page_size));
        let mid_size = page_size * 2;
        let outcome = pal::decommit(mid, mid_size).expect("PAL decommit must succeed");
        if outcome.needs_recommit {
            pal::commit(mid, mid_size).expect("PAL commit must succeed");
        }
        mid.as_ptr().write_bytes(0x55, mid_size);
        assert_eq!(*mid.as_ptr().add(mid_size - 1), 0x55);
        pal::free(alloc.ptr, size).expect("PAL free must succeed");
    }
}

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
    let result = unsafe { commit(ptr::null_mut(), 0) };
    assert_eq!(result.ok(), Some(InitiallyZero(false)));
}

#[test]
fn aligned_allocation_rejects_zero_without_inert_memid() {
    // SAFETY: zero size returns before consulting OS configuration or
    // attempting any primitive allocation.
    let result = unsafe { alloc_aligned(0, 1, true, false) };
    assert!(result.is_none());
}

#[test]
fn plain_allocators_return_none_for_zero_size() {
    // SAFETY: zero size rejects before consulting OS configuration or
    // invoking a primitive allocation.
    assert!(unsafe { zalloc(0) }.is_none());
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
    // the end of the reservation (`PagePtr::full_size`).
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

/// Property regression: in `--features secure`, `os_set_secure_guard_at`
/// must make unpinned OS-backed guard pages inaccessible (not silently no-op)
/// and must leave pinned ranges untouched.
#[cfg(all(feature = "secure", unix, rimalloc_os_process))]
#[test]
fn prop_secure_guard_page_set_and_reset_fallback() {
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    /// Writing to a pipe makes the kernel read the byte at `addr`, so the
    /// write fails with `EFAULT` exactly when that page is inaccessible.
    fn is_readable(addr: *const u8) -> bool {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `fds` receives two fresh descriptors that are closed
        // below; an unreadable `addr` makes `write` fail without faulting.
        unsafe {
            assert_eq!(libc::pipe(fds.as_mut_ptr()), 0);
            let written = libc::write(fds[1], addr.cast(), 1);
            libc::close(fds[0]);
            libc::close(fds[1]);
            written == 1
        }
    }

    let page_size = super::page_size();
    let guard_size = secure_guard_page_size();
    if guard_size == 0 {
        // Hosts with > 16 KiB OS pages (e.g. 64 KiB aarch64) skip meta guard pages.
        return;
    }
    assert!(guard_size >= page_size);

    let mut rng = StdRng::seed_from_u64(0x5EC0_0001);
    for _ in 0..16 {
        let pages = rng.gen_range(2..=6usize);
        let total_size = pages * guard_size;
        // SAFETY: allocates a private OS range owned exclusively by this test.
        let alloc = unsafe { zalloc(total_size) }.expect("OS allocation");
        let base = alloc.as_ptr();
        let memid = alloc.memid;

        let guard_addr: *mut u8 = unsafe { base.add(total_size - guard_size) };
        let last_guard_byte: *const u8 = unsafe { guard_addr.add(guard_size - 1) };
        let byte_before_guard: *const u8 = unsafe { guard_addr.sub(1) };
        unsafe {
            guard_addr.write_bytes(0xAB, guard_size);
        }

        // Pinned ranges are skipped and stay accessible.
        let os_mem = memid.as_os().expect("OS allocation must carry MemId::Os");
        let pinned_memid = MemId::os(
            os_mem.base,
            os_mem.size,
            InitiallyCommitted(memid.initially_committed()),
            InitiallyZero(memid.initially_zero()),
            Pinned(true),
        );
        assert!(unsafe { set_secure_guard_at(guard_addr, pinned_memid) });
        assert!(is_readable(guard_addr));

        // Unpinned OS-backed ranges lose access to exactly the guard page.
        assert!(unsafe { set_secure_guard_at(guard_addr, memid) });
        assert!(!is_readable(guard_addr));
        assert!(!is_readable(last_guard_byte));
        assert!(is_readable(byte_before_guard));

        // Recommit restores read/write access before `os::free`.
        assert!(unsafe { commit(guard_addr, guard_size) }.is_ok());
        unsafe {
            guard_addr.write_bytes(0xCD, guard_size);
            assert_eq!(*guard_addr.add(guard_size - 1), 0xCD);
            free(base, total_size, memid);
        }
    }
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
            let host_has_thp = mem_config().has_transparent_huge_pages;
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

        // Fresh process with `RIMALLOC_ALLOW_THP=0`: `pal::mem_init()` must still
        // probe host THP support so toggling `AllowThp` later takes effect.
        assert!(!crate::allocator::options::thp_policy().is_enabled());
        let expected_host_thp = std::env::var_os(EXPECT_THP_ENV).as_deref() == Some("1".as_ref());
        let cfg = mem_config();
        assert_eq!(cfg.has_transparent_huge_pages, expected_host_thp);
    }

    let cfg = mem_config();
    let mut options = crate::allocator::options::OptionOverrides::lock();
    options.set(crate::allocator::options::OptionId::MinimalPurgeSize, 0);
    options.set(crate::allocator::options::OptionId::AllowThp, 0);
    assert_eq!(minimal_purge_size(), cfg.page_size);

    options.set(crate::allocator::options::OptionId::AllowThp, 2);
    if cfg.has_transparent_huge_pages && cfg.large_page_size != 0 {
        assert_eq!(minimal_purge_size(), cfg.large_page_size);
    } else {
        assert_eq!(minimal_purge_size(), cfg.page_size);
    }
}
