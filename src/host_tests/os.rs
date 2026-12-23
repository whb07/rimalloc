use core::num::NonZeroUsize;
use core::ptr::NonNull;

use rimalloc_core::__raw::testing::NumaNode;
use rimalloc_core::__raw::testing::OsMemPtr;
use rimalloc_core::__raw::testing::os::{alloc_aligned, free, has_overcommit, page_size};
use rimalloc_core::{
    CommitMode, LargePageRequest, Memory as _, OsAllocRequest, Pal, ProcessInfo, Services as _,
};

use crate::pal::ActivePal as P;

#[test]
fn page_faults_include_memory_touched_for_the_first_time() {
    let page_faults = || <P as Pal>::Services::process_info(ProcessInfo::default()).page_faults;
    let before = page_faults();
    let touched = std::hint::black_box(vec![1u8; 4 << 20]);
    let after = page_faults();
    assert!(after > before, "{before} faults before, {after} after");
    drop(touched);
}

#[test]
fn committed_aligned_os_trim_balances_reserved_and_committed_stats() {
    super::run_in_child(
        "RIMALLOC_TEST_OS_TRIM_STATS_CHILD",
        "host_tests::os::committed_aligned_os_trim_balances_reserved_and_committed_stats",
        || unsafe {
            rimalloc_core::__raw::init::process_init::<P>();
            let page = page_size();
            let size = page;
            let alignment = page.checked_mul(256).unwrap();
            assert!(alignment.is_power_of_two());

            let alloc_and_check = || {
                let alloc = alloc_aligned::<P>(size, alignment, true, false, NumaNode::Any)
                    .expect("aligned OS allocation");
                let p = alloc.as_ptr();
                let memid = alloc.memid;
                let os = memid.as_os().expect("expected OS memid");
                assert_eq!(os.base.map(OsMemPtr::as_ptr), Some(p));
                assert_eq!(os.size.get(), size);
                assert_eq!((p as usize) % alignment, 0);
                (p, memid)
            };

            let free_os = |(p, memid)| {
                free::<P>(p, size, memid);
            };

            // Warm process-global OS configuration before measuring.
            free_os(alloc_and_check());

            let baseline = rimalloc_core::__raw::testing::summary::<P>();

            // Repeating 16 rounds would leak 16 * 256 * page_size if over-aligned
            // prefix/suffix trimming forgot to deduct trimmed bytes from stats.
            for _ in 0..16 {
                let p = alloc_and_check();
                free_os(p);
            }

            let after = rimalloc_core::__raw::testing::summary::<P>();
            assert_eq!(
                after.reserved_current, baseline.reserved_current,
                "reserved bytes drifted across aligned OS trim rounds",
            );
            assert_eq!(
                after.committed_current, baseline.committed_current,
                "committed bytes drifted across aligned OS trim rounds",
            );
        },
    );
}

#[test]
fn unix_prim_decommit_and_recommit_round_trip() {
    unsafe {
        rimalloc_core::__raw::init::process_init::<P>();
        let page = page_size();
        let size = page * 4;
        let req = OsAllocRequest {
            size: NonZeroUsize::new(size).unwrap(),
            try_alignment: NonZeroUsize::new(page).unwrap(),
            commit: CommitMode::Commit,
            hint: None,
            overcommit: has_overcommit(),
            large_pages: LargePageRequest::default(),
            os_tag: 254,
            numa_node: None,
        };
        let alloc = <P as Pal>::Memory::alloc(req).expect("PAL alloc must succeed");

        // Dirty the mapping, decommit the middle two pages, then recommit and verify writable.
        alloc.ptr.as_ptr().write_bytes(0xAB, size);
        let mid = NonNull::new_unchecked(alloc.ptr.as_ptr().add(page));
        let mid_size = page * 2;
        let outcome =
            <P as Pal>::Memory::decommit(mid, mid_size).expect("PAL decommit must succeed");
        if outcome.needs_recommit {
            <P as Pal>::Memory::commit(mid, mid_size).expect("PAL commit must succeed");
        }
        mid.as_ptr().write_bytes(0x55, mid_size);
        assert_eq!(*mid.as_ptr().add(mid_size - 1), 0x55);
        <P as Pal>::Memory::free(alloc.ptr, size).expect("PAL free must succeed");
    }
}

/// Property regression: in `--features secure`, `set_secure_guard_at`
/// must make unpinned OS-backed guard pages inaccessible (not silently no-op)
/// and must leave pinned ranges untouched.
#[cfg(feature = "secure")]
#[test]
fn prop_secure_guard_page_set_and_reset_fallback() {
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};
    use rimalloc_core::__raw::testing::os::{
        commit, secure_guard_page_size, set_secure_guard_at, zalloc,
    };
    use rimalloc_core::__raw::testing::{InitiallyCommitted, InitiallyZero, MemId, Pinned};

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

    let page = page_size();
    let guard_size = secure_guard_page_size();
    if guard_size == 0 {
        // Hosts with > 16 KiB OS pages (e.g. 64 KiB aarch64) skip meta guard pages.
        return;
    }
    assert!(guard_size >= page);

    let mut rng = StdRng::seed_from_u64(0x5EC0_0001);
    for _ in 0..16 {
        let pages = rng.gen_range(2..=6usize);
        let total_size = pages * guard_size;
        // SAFETY: allocates a private OS range owned exclusively by this test.
        let alloc = unsafe { zalloc::<P>(total_size, NumaNode::Any) }.expect("OS allocation");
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
        assert!(unsafe { set_secure_guard_at::<P>(guard_addr, pinned_memid) });
        assert!(is_readable(guard_addr));

        // Unpinned OS-backed ranges lose access to exactly the guard page.
        assert!(unsafe { set_secure_guard_at::<P>(guard_addr, memid) });
        assert!(!is_readable(guard_addr));
        assert!(!is_readable(last_guard_byte));
        assert!(is_readable(byte_before_guard));

        // Recommit restores read/write access before `os::free`.
        assert!(unsafe { commit::<P>(guard_addr, guard_size) }.is_ok());
        unsafe {
            guard_addr.write_bytes(0xCD, guard_size);
            assert_eq!(*guard_addr.add(guard_size - 1), 0xCD);
            free::<P>(base, total_size, memid);
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn arena_numa_bind_decides_whether_a_node_mapping_gets_a_placement_policy() {
    use libc::{MPOL_DEFAULT, MPOL_LOCAL, MPOL_PREFERRED};

    use crate::pal::tests::sys_linux::mempolicy_mode;
    use rimalloc_core::__raw::testing::{OptionId, OptionOverrides};
    use rimalloc_core::Services as _;

    // Under a seccomp filter, or an explicit policy such as `numactl`, the
    // allocator leaves mappings alone whatever the option says.
    if !matches!(mempolicy_mode(None), Some(MPOL_DEFAULT | MPOL_LOCAL)) {
        return;
    }
    let node = NumaNode::Node(
        (<P as Pal>::Services::NUMA.nodes)()
            .nth(0)
            .expect("an allowed node"),
    );
    let page = page_size();
    let size = 4 * page;

    let mut options = OptionOverrides::<P>::lock();
    for (bind, expected) in [(false, MPOL_DEFAULT), (true, MPOL_PREFERRED)] {
        options.set_enabled(OptionId::ArenaNumaBind, bind);
        // SAFETY: allocates and frees a private OS range owned by this test.
        unsafe {
            let alloc = alloc_aligned::<P>(size, page, true, false, node).expect("OS allocation");
            assert_eq!(
                mempolicy_mode(Some(alloc.as_ptr())),
                Some(expected),
                "arena_numa_bind = {bind}"
            );
            free::<P>(alloc.as_ptr(), size, alloc.memid);
        }
    }
}

/// With huge pages allowed, arena memory past the threshold makes the real
/// platform request them (`madvise` on Linux) on live arenas, and the memory
/// stays usable. A platform without transparent huge pages arms nothing.
#[test]
fn allowing_thp_arms_huge_pages_on_real_arenas() {
    super::run_in_child(
        "RIMALLOC_TEST_HOST_THP_ARM_CHILD",
        "host_tests::os::allowing_thp_arms_huge_pages_on_real_arenas",
        || {
            use core::alloc::Layout;
            use rimalloc_core::__raw::testing::{THP_ARENA_THRESHOLD, thp_armed};

            crate::Config::set_allow_thp(true);
            assert!(crate::Config::allow_thp());
            let size = THP_ARENA_THRESHOLD / 8;
            let layout = Layout::from_size_align(size, 8).unwrap();
            let blocks: [NonNull<u8>; 16] = core::array::from_fn(|tag| {
                let block: NonNull<u8> = crate::Rimalloc.allocate(layout).unwrap().cast();
                // SAFETY: the block is live and `size` bytes.
                unsafe { block.as_ptr().write_bytes(tag as u8, size) };
                block
            });
            assert_eq!(
                thp_armed(),
                <P as Pal>::Memory::TRANSPARENT_HUGE_PAGES.is_some()
            );
            for (tag, block) in blocks.into_iter().enumerate() {
                // SAFETY: the block is live, `size` bytes, and freed once.
                unsafe {
                    let bytes = core::slice::from_raw_parts(block.as_ptr(), size);
                    assert!(bytes.iter().all(|byte| *byte == tag as u8));
                    crate::Rimalloc.deallocate(block, layout);
                }
            }
        },
    );
}
