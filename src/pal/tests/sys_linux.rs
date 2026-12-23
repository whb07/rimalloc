//! Checks every fact in `sys/linux.rs` against the `libc` crate.
//! The checks are constant assertions, so building the tests for a
//! target verifies them.

use core::mem::{align_of, offset_of, size_of};

use crate::pal::backend::sys;

const _: () = {
    #[cfg(target_os = "linux")]
    assert!(sys::EPERM == libc::EPERM);
    assert!(sys::EINTR == libc::EINTR);
    assert!(sys::EAGAIN == libc::EAGAIN);
    assert!(sys::ENOMEM == libc::ENOMEM);
    assert!(sys::EINVAL == libc::EINVAL);
    #[cfg(target_os = "linux")]
    assert!(sys::ENOSYS == libc::ENOSYS);
    assert!(sys::PROT_NONE == libc::PROT_NONE);
    assert!(sys::PROT_READ == libc::PROT_READ);
    assert!(sys::PROT_WRITE == libc::PROT_WRITE);
    assert!(sys::MAP_PRIVATE == libc::MAP_PRIVATE);
    assert!(sys::MAP_ANONYMOUS == libc::MAP_ANONYMOUS);
    assert!(sys::MAP_NORESERVE == libc::MAP_NORESERVE);
    assert!(sys::MAP_HUGETLB == libc::MAP_HUGETLB);
    assert!(sys::MAP_HUGE_SHIFT == libc::MAP_HUGE_SHIFT);
    // The `libc` crate has no named huge-page sizes for bionic; they are the
    // kernel's `log2(size) << MAP_HUGE_SHIFT`.
    assert!(sys::MAP_HUGE_2MB == 21 << libc::MAP_HUGE_SHIFT);
    assert!(sys::MADV_DONTNEED == libc::MADV_DONTNEED);
    assert!(sys::MADV_FREE == libc::MADV_FREE);
    assert!(sys::MADV_HUGEPAGE == libc::MADV_HUGEPAGE);
    // The `libc` crate defines `MADV_COLLAPSE` on glibc only; musl and bionic
    // omit it, and the value is the kernel's on every architecture.
    #[cfg(target_env = "gnu")]
    assert!(sys::MADV_COLLAPSE == libc::MADV_COLLAPSE);
    #[cfg(not(target_env = "gnu"))]
    assert!(sys::MADV_COLLAPSE == 25);
    assert!(sys::O_RDONLY == libc::O_RDONLY);
    assert!(sys::O_CLOEXEC == libc::O_CLOEXEC);
    assert!(sys::CLOCK_MONOTONIC_COARSE == libc::CLOCK_MONOTONIC_COARSE);
    #[cfg(target_os = "linux")]
    {
        assert!(sys::MPOL_DEFAULT == libc::MPOL_DEFAULT);
        assert!(sys::MPOL_PREFERRED == libc::MPOL_PREFERRED);
        assert!(sys::MPOL_BIND == libc::MPOL_BIND);
        assert!(sys::MPOL_INTERLEAVE == libc::MPOL_INTERLEAVE);
        assert!(sys::MPOL_LOCAL == libc::MPOL_LOCAL);
        assert!(
            sys::MPOL_MODE_FLAGS
                == libc::MPOL_F_NUMA_BALANCING
                    | libc::MPOL_F_RELATIVE_NODES
                    | libc::MPOL_F_STATIC_NODES
        );
        // The `libc` crate has no names for these; the values are those of
        // the kernel's `include/uapi/linux/mempolicy.h`.
        assert!(sys::MPOL_PREFERRED_MANY == 5);
        assert!(sys::MPOL_WEIGHTED_INTERLEAVE == 6);
        assert!(sys::MPOL_F_MEMS_ALLOWED == 4);
        let _: unsafe extern "C" fn() -> core::ffi::c_int = libc::sched_getcpu;
    }
    #[cfg(target_os = "linux")]
    assert!(sys::GRND_NONBLOCK == libc::GRND_NONBLOCK);
    assert!(sys::RUSAGE_SELF == libc::RUSAGE_SELF);
    assert!(sys::AT_SECURE == libc::AT_SECURE);
    #[cfg(all(target_arch = "aarch64", target_feature = "lse"))]
    {
        assert!(sys::AT_HWCAP == libc::AT_HWCAP);
        assert!(sys::HWCAP_ATOMICS == libc::HWCAP_ATOMICS);
    }
    assert!(sys::FUTEX_WAIT_PRIVATE == libc::FUTEX_WAIT | libc::FUTEX_PRIVATE_FLAG);
    assert!(sys::FUTEX_WAKE_PRIVATE == libc::FUTEX_WAKE | libc::FUTEX_PRIVATE_FLAG);
    assert!(sys::SYS_futex == libc::SYS_futex);
    #[cfg(target_os = "linux")]
    {
        assert!(sys::SYS_mbind == libc::SYS_mbind);
        assert!(sys::SYS_get_mempolicy == libc::SYS_get_mempolicy);
        assert!(sys::SYS_getcpu == libc::SYS_getcpu);
    }
    #[cfg(target_os = "linux")]
    assert!(sys::SYS_getrandom == libc::SYS_getrandom);
    assert!(sys::_SC_PAGESIZE == libc::_SC_PAGESIZE);
    assert!(size_of::<sys::ssize_t>() == size_of::<libc::ssize_t>());
    assert!(size_of::<sys::pthread_key_t>() == size_of::<libc::pthread_key_t>());
    assert!(align_of::<sys::pthread_key_t>() == align_of::<libc::pthread_key_t>());
    assert!(size_of::<sys::timeval>() == size_of::<libc::timeval>());
    assert!(align_of::<sys::timeval>() == align_of::<libc::timeval>());
    assert!(offset_of!(sys::timeval, tv_sec) == offset_of!(libc::timeval, tv_sec));
    assert!(offset_of!(sys::timeval, tv_usec) == offset_of!(libc::timeval, tv_usec));
    assert!(size_of::<sys::timespec>() == size_of::<libc::timespec>());
    assert!(align_of::<sys::timespec>() == align_of::<libc::timespec>());
    assert!(offset_of!(sys::timespec, tv_sec) == offset_of!(libc::timespec, tv_sec));
    assert!(offset_of!(sys::timespec, tv_nsec) == offset_of!(libc::timespec, tv_nsec));
    assert!(size_of::<sys::rusage>() == size_of::<libc::rusage>());
    assert!(align_of::<sys::rusage>() == align_of::<libc::rusage>());
    assert!(offset_of!(sys::rusage, ru_utime) == offset_of!(libc::rusage, ru_utime));
    assert!(offset_of!(sys::rusage, ru_stime) == offset_of!(libc::rusage, ru_stime));
    assert!(offset_of!(sys::rusage, ru_maxrss) == offset_of!(libc::rusage, ru_maxrss));
    assert!(offset_of!(sys::rusage, ru_majflt) == offset_of!(libc::rusage, ru_majflt));
    assert!(offset_of!(sys::rusage, ru_nivcsw) == offset_of!(libc::rusage, ru_nivcsw));
};

/// Pointer-valued constants cannot be compared in a constant.
#[test]
fn pointer_constants_match_libc() {
    assert_eq!(sys::MAP_FAILED, libc::MAP_FAILED);
}

/// The direct `futex` call reports errors in its result and leaves `errno`
/// alone, which is what lets `free` take the lock built on it.
#[test]
fn futex_leaves_errno_untouched() {
    let word = core::sync::atomic::AtomicU32::new(1);
    // SAFETY: `word` is a live futex word; a wait on a value it does not hold
    // returns `EAGAIN` at once, and a wake with no waiters returns zero.
    unsafe {
        *sys::errno_location() = 12345;
        assert_eq!(
            sys::futex(word.as_ptr(), sys::FUTEX_WAIT_PRIVATE, 2),
            -(sys::EAGAIN as isize)
        );
        assert_eq!(sys::futex(word.as_ptr(), sys::FUTEX_WAKE_PRIVATE, 1), 0);
        assert_eq!(*sys::errno_location(), 12345);
        *sys::errno_location() = 0;
    }
}

#[cfg(target_os = "linux")]
#[test]
fn linux_node_list_and_proc_status_parsers_handle_sparse_ranges_and_malformed_input() {
    use crate::pal::backend::{parse_linux_node_list, parse_status_mems_allowed_line};

    let single = parse_linux_node_list(b"0\n").expect("single node 0");
    assert_eq!(single.count(), 1);
    assert!(single.contains(0));

    let single_nonzero = parse_linux_node_list(b" 1 \n").expect("single node 1");
    assert_eq!(single_nonzero.count(), 1);
    assert!(!single_nonzero.contains(0));
    assert!(single_nonzero.contains(1));

    let sparse = parse_linux_node_list(b"0,2,5-7,63,64,255\n").expect("sparse nodes");
    assert_eq!(sparse.count(), 8);
    for expected in [0u8, 2, 5, 6, 7, 63, 64, 255] {
        assert!(sparse.contains(expected), "missing node {expected}");
    }
    assert!(!sparse.contains(1));
    assert!(!sparse.contains(4));
    assert!(!sparse.contains(65));

    // Nodes above 255 are ignored without panicking.
    let clamped = parse_linux_node_list(b"0,254-300\n").expect("clamped high range");
    assert_eq!(clamped.count(), 3);
    assert!(clamped.contains(0));
    assert!(clamped.contains(254));
    assert!(clamped.contains(255));

    // Malformed / inverted / empty / overflowing lists return None.
    for bad in [
        &b""[..],
        b"  \n",
        b"abc",
        b"3-1",
        b"0,",
        b",0",
        b"300",
        b"0-4294967296",
        b"0,99999999999-4294967296",
    ] {
        assert_eq!(
            parse_linux_node_list(bad),
            None,
            "expected None for {bad:?}"
        );
    }

    let status_mask = parse_status_mems_allowed_line(b"Mems_allowed_list:\t0,2-3")
        .expect("Mems_allowed_list line");
    assert_eq!(status_mask.count(), 3);
    assert!(status_mask.contains(0));
    assert!(!status_mask.contains(1));
    assert!(status_mask.contains(2));
    assert!(status_mask.contains(3));
    assert_eq!(
        parse_status_mems_allowed_line(b"Cpus_allowed_list:\t0-31"),
        None
    );
}

#[cfg(all(target_os = "linux", not(miri)))]
#[test]
fn linux_distance_row_picks_the_nearest_candidate_and_shares_out_ties() {
    use crate::pal::backend::nearest_node_in_distance_row as nearest;
    use crate::pal::tests::node_mask as mask;
    use rimalloc_core::NumaNodeMask;

    let online = mask(&[0, 1, 2, 3]);

    // Node 2 has no memory: node 1 is nearest, node 3 is a far memory-only node.
    let row = b"30 12 10 80\n";
    assert_eq!(nearest(2, row, online, mask(&[0, 1, 3])), Some(1));
    // Only candidates count, however near another online node is.
    assert_eq!(nearest(2, row, online, mask(&[0, 3])), Some(0));
    assert_eq!(nearest(2, row, online, mask(&[3])), Some(3));

    // Equidistant candidates are shared out by node number.
    assert_eq!(nearest(2, b"20 20 10 20", online, mask(&[0, 1])), Some(0));
    assert_eq!(nearest(3, b"20 20 20 10", online, mask(&[0, 1])), Some(1));

    // The row follows the online nodes in order, not node numbers.
    assert_eq!(
        nearest(5, b"40 15 10", mask(&[0, 2, 5]), mask(&[0, 2])),
        Some(2)
    );

    // A row that does not line up with the online nodes, a malformed one, and
    // one with no candidate in it all give no answer.
    for bad in [&b"10 20 30"[..], b"10 20 30 40 50", b"10 x 30 40", b""] {
        assert_eq!(nearest(2, bad, online, mask(&[0, 1])), None, "{bad:?}");
    }
    assert_eq!(nearest(2, row, online, NumaNodeMask::EMPTY), None);
    assert_eq!(nearest(2, row, online, mask(&[9])), None);
}

/// The memory-policy mode of the calling thread, or of the mapping at `addr`.
/// `None` if the kernel or a seccomp filter refuses the query.
#[cfg(all(target_os = "linux", not(miri)))]
pub(crate) fn mempolicy_mode(addr: Option<*mut u8>) -> Option<core::ffi::c_int> {
    const MPOL_F_ADDR: sys::c_ulong = 1 << 1;
    let mut mode: core::ffi::c_int = -1;
    let (addr, flags) = addr.map_or((core::ptr::null_mut(), 0), |addr| (addr, MPOL_F_ADDR));
    // SAFETY: `get_mempolicy` writes `mode` only; a null nodemask is not written.
    let ret = unsafe {
        libc::syscall(
            libc::SYS_get_mempolicy,
            &raw mut mode,
            core::ptr::null_mut::<sys::c_ulong>(),
            0 as sys::c_ulong,
            addr,
            flags,
        )
    };
    (ret == 0).then_some(mode & !sys::MPOL_MODE_FLAGS)
}

#[cfg(all(target_os = "linux", not(miri)))]
#[test]
fn linux_numa_node_mask_and_mbind_preferred_work_on_host() {
    use core::num::NonZeroUsize;

    use crate::pal::ActivePal;
    use rimalloc_core::{
        CommitMode, LargePageRequest, Memory as _, OsAllocRequest, Pal, Services as _,
    };
    type Mem = <ActivePal as Pal>::Memory;
    let numa = <ActivePal as Pal>::Services::NUMA;

    // SAFETY: reads/restores thread-local `errno` and maps/frees one OS page.
    unsafe {
        *sys::errno_location() = 777;
        let mask = (numa.nodes)();
        assert_eq!(*sys::errno_location(), 777);
        assert!(!mask.is_empty());
        let first_node = mask.nth(0).expect("at least one allowed NUMA node");

        // Exercise both cold-miss and cached vDSO `current_node` paths and verify
        // `errno` stays untouched (critical for `free()` callers).
        let current1 = (numa.current_node)();
        assert_eq!(*sys::errno_location(), 777);
        let current2 = (numa.current_node)();
        assert_eq!(*sys::errno_location(), 777);
        assert!(current1 <= usize::from(u8::MAX) || current1 == current2);

        // Exercise `mbind(MPOL_PREFERRED)` via `Memory::alloc` and verify errno preservation.
        let page_size = libc::sysconf(libc::_SC_PAGESIZE) as usize;
        let req = OsAllocRequest {
            size: NonZeroUsize::new(page_size).unwrap(),
            try_alignment: NonZeroUsize::new(page_size).unwrap(),
            commit: CommitMode::Commit,
            hint: None,
            overcommit: true,
            large_pages: LargePageRequest::default(),
            os_tag: 0,
            numa_node: Some(first_node),
        };
        let mapped = Mem::alloc(req).expect("NUMA-preferred Linux alloc must succeed");
        assert_eq!(*sys::errno_location(), 777);
        // The mapping now prefers `first_node`, unless a seccomp filter refuses
        // the query or the thread runs under an explicit policy, which wins.
        if matches!(
            mempolicy_mode(None),
            Some(sys::MPOL_DEFAULT | sys::MPOL_LOCAL)
        ) {
            assert_eq!(
                mempolicy_mode(Some(mapped.ptr.as_ptr())),
                Some(sys::MPOL_PREFERRED)
            );
        }
        mapped.ptr.as_ptr().write_bytes(0x5A, page_size);
        assert_eq!(*mapped.ptr.as_ptr().add(page_size - 1), 0x5A);
        Mem::free(mapped.ptr, page_size).expect("Linux free must succeed");
        *sys::errno_location() = 0;
    }
}
