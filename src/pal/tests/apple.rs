//! Behaviour of the macOS backend against the running system.

use core::ffi::{c_int, c_void};
use core::num::NonZeroUsize;
use core::ptr;

use rimalloc_core::{CommitMode, LargePageRequest, OsAllocRequest, ProcessInfo};

use crate::pal::backend::{mmap_tag_fd, sys};
use crate::pal::{ActivePal as P, Memory as _, Pal, ThreadSlot, Tls as _};
use rimalloc_core::Services as _;

#[test]
fn darwin_memory_configuration_matches_host() {
    let config = <P as Pal>::Memory::mem_config();
    // SAFETY: sysconf takes scalar query identifiers.
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    assert_eq!(config.page_size(), page_size);
    assert_eq!(config.large_page_size(), 0);
    assert_eq!(config.alloc_granularity(), page_size);
}

#[test]
fn darwin_process_peak_rss_is_reported_in_bytes() {
    let mut before = core::mem::MaybeUninit::<libc::rusage>::uninit();
    let mut after = core::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: both rusage buffers are writable and have the required layout.
    unsafe {
        assert_eq!(libc::getrusage(libc::RUSAGE_SELF, before.as_mut_ptr()), 0);
        let info = <P as Pal>::Services::process_info(ProcessInfo::default());
        assert_eq!(libc::getrusage(libc::RUSAGE_SELF, after.as_mut_ptr()), 0);
        assert!(info.current_rss > 0);
        assert!(info.peak_rss >= before.assume_init().ru_maxrss as usize);
        assert!(info.peak_rss <= after.assume_init().ru_maxrss as usize);
    }
}

/// Property regression: Darwin `mmap_tag_fd` must encode valid VM tags (`100..=255`)
/// as `VM_MAKE_TAG(tag)` (`tag << 24`) and clamp out-of-range tags to `254 << 24`.
#[test]
fn prop_darwin_mmap_fd_vm_tag_encoding() {
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    let mut rng = StdRng::seed_from_u64(0xDA2F_0001);
    for _ in 0..64 {
        let tag: i64 = match rng.gen_range(0..4) {
            0 => rng.gen_range(-100..100),
            1 => rng.gen_range(100..=255),
            2 => rng.gen_range(256..1000),
            _ => [99, 100, 254, 255, 256][rng.gen_range(0..5)],
        };
        let fd = mmap_tag_fd(tag);
        let expected_tag = if (100..=255).contains(&tag) {
            tag as c_int
        } else {
            254
        };
        assert_eq!(fd, expected_tag << 24, "wrong VM tag fd for os_tag={tag}");
    }
}

unsafe extern "C" {
    fn mach_vm_page_query(
        task: u32,
        address: u64,
        disposition: *mut c_int,
        refs: *mut c_int,
    ) -> c_int;
}

fn page_is_reusable(p: *mut c_void) -> bool {
    let mut disposition = 0;
    let mut refs = 0;
    // SAFETY: query the current task with valid writable scalar output buffers.
    unsafe {
        assert_eq!(
            mach_vm_page_query(sys::mach_task_self_, p as u64, &mut disposition, &mut refs),
            0
        );
    }
    disposition & 0x800 != 0 // VM_PAGE_QUERY_PAGE_REUSABLE from mach/vm_statistics.h
}

/// Rosetta accepts the reusable-page advice without changing page accounting.
fn is_translated() -> bool {
    let mut translated: c_int = 0;
    let mut size = size_of::<c_int>();
    // SAFETY: the name is NUL-terminated and the output buffer holds `size` bytes.
    let rc = unsafe {
        libc::sysctlbyname(
            c"sysctl.proc_translated".as_ptr(),
            (&raw mut translated).cast(),
            &mut size,
            ptr::null_mut(),
            0,
        )
    };
    rc == 0 && translated == 1
}

#[test]
fn darwin_decommit_marks_pages_reusable_and_reuse_clears_it() {
    // SAFETY: the test owns the complete mapping and releases it exactly once.
    unsafe {
        let size = libc::sysconf(libc::_SC_PAGESIZE) as usize;
        let req = OsAllocRequest {
            size: NonZeroUsize::new(size).unwrap(),
            try_alignment: NonZeroUsize::new(size).unwrap(),
            commit: CommitMode::Commit,
            hint: None,
            overcommit: true,
            large_pages: LargePageRequest::default(),
            os_tag: 254,
            numa_node: None,
        };
        let mapped = <P as Pal>::Memory::alloc(req).expect("Darwin alloc must succeed");
        let p = mapped.ptr;
        p.as_ptr().write_bytes(0xa5, size);
        assert!(!page_is_reusable(p.as_ptr().cast::<c_void>()));
        let outcome = <P as Pal>::Memory::decommit(p, size).expect("Darwin decommit must succeed");
        let reusable = page_is_reusable(p.as_ptr().cast::<c_void>());
        if outcome.needs_recommit {
            <P as Pal>::Memory::commit(p, size).expect("Darwin commit must succeed");
        }
        <P as Pal>::Memory::reuse(p, size).expect("Darwin reuse must succeed");
        let reused = !page_is_reusable(p.as_ptr().cast::<c_void>());
        p.as_ptr().write_bytes(0x5a, size);
        assert_eq!(p.as_ptr().add(size - 1).read(), 0x5a);
        <P as Pal>::Memory::free(p, size).expect("Darwin free must succeed");
        if !is_translated() {
            assert!(reusable, "decommitted pages must be reclaimable by Darwin");
            assert!(reused, "reuse must restore normal page accounting");
        }
    }
}

#[test]
fn thread_exit_without_custom_heap_does_not_create_theap_main_lazy_key() {
    const CHILD_ENV: &str = "RIMALLOC_APPLE_LAZY_KEY_CHILD";
    if std::env::var_os(CHILD_ENV).is_some() {
        assert!(
            !<P as Pal>::Tls::slot_exists::<{ ThreadSlot::THEAP_MAIN }>(),
            "THEAP_MAIN lazy key should start uncreated"
        );
        std::thread::spawn(|| unsafe {
            let p = rimalloc_core::__raw::alloc::malloc::<P>(64);
            assert!(!p.is_null());
            rimalloc_core::__raw::free::free::<P>(p);
        })
        .join()
        .expect("worker thread");
        assert!(
            !<P as Pal>::Tls::slot_exists::<{ ThreadSlot::THEAP_MAIN }>(),
            "worker thread exit must not allocate THEAP_MAIN lazy pthread key"
        );
        return;
    }

    let exe = std::env::current_exe().expect("test executable path");
    let status = std::process::Command::new(exe)
        .env(CHILD_ENV, "1")
        .args([
            "--exact",
            "pal::tests::apple::thread_exit_without_custom_heap_does_not_create_theap_main_lazy_key",
            "--nocapture",
        ])
        .status()
        .expect("spawn child test");
    assert!(status.success(), "child process failed: {status}");
}
