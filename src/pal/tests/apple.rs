//! Behaviour of the macOS backend against the running system.

use core::ffi::{c_int, c_long, c_void};
use core::ptr;

use crate::allocator::options::mi_option_t;
use crate::pal::backend::{mmap_tag_fd, sys};
use crate::pal::{
    _mi_prim_alloc, _mi_prim_alloc_huge_os_pages, _mi_prim_commit, _mi_prim_decommit,
    _mi_prim_free, _mi_prim_mem_init, _mi_prim_process_info, _mi_prim_reuse, mi_os_mem_config_t,
};
use crate::types::mi_process_info_t;

#[test]
fn darwin_memory_configuration_matches_host() {
    let mut config = mi_os_mem_config_t::default();
    // SAFETY: config is writable; sysconf takes scalar query identifiers.
    unsafe {
        _mi_prim_mem_init(&mut config);
        let page_size = libc::sysconf(libc::_SC_PAGESIZE) as usize;
        let pages = libc::sysconf(libc::_SC_PHYS_PAGES) as usize;
        assert_eq!(config.page_size, page_size);
        assert_eq!(config.large_page_size, 0);
        assert_eq!(config.alloc_granularity, page_size);
        assert_eq!(config.physical_memory_in_kib, pages * (page_size / 1024));
    }
}

#[test]
fn darwin_process_peak_rss_is_reported_in_bytes() {
    let mut before = core::mem::MaybeUninit::<libc::rusage>::uninit();
    let mut after = core::mem::MaybeUninit::<libc::rusage>::uninit();
    let mut info = mi_process_info_t::default();
    // SAFETY: all three output buffers are writable and have the required layouts.
    unsafe {
        assert_eq!(libc::getrusage(libc::RUSAGE_SELF, before.as_mut_ptr()), 0);
        _mi_prim_process_info(&mut info);
        assert_eq!(libc::getrusage(libc::RUSAGE_SELF, after.as_mut_ptr()), 0);
        assert!(info.current_rss > 0);
        assert!(info.peak_rss >= before.assume_init().ru_maxrss as usize);
        assert!(info.peak_rss <= after.assume_init().ru_maxrss as usize);
    }
}

#[test]
fn darwin_huge_os_pages_returns_error_not_zero() {
    let mut is_zero = true;
    let mut addr = ptr::without_provenance_mut::<c_void>(0x1000);
    // SAFETY: `is_zero` and `addr` are writable; huge OS pages are unsupported
    // on Darwin and must report a non-zero error with a cleared output pointer.
    let err = unsafe {
        _mi_prim_alloc_huge_os_pages(
            ptr::null_mut(),
            1024 * 1024 * 1024,
            -1,
            &mut is_zero,
            &mut addr,
        )
    };
    assert_ne!(err, 0);
    assert!(addr.is_null());
}

/// Property regression: Darwin `mmap_tag_fd` must encode valid VM tags (`100..=255`)
/// as `VM_MAKE_TAG(tag)` (`tag << 24`) and clamp out-of-range tags to `254 << 24`.
#[test]
fn prop_darwin_mmap_fd_vm_tag_encoding() {
    use crate::allocator::options::{mi_option_get, mi_option_set};
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    let original = mi_option_get(mi_option_t::mi_option_os_tag);
    let mut rng = StdRng::seed_from_u64(0xDA2F_0001);
    for _ in 0..64 {
        let tag: i64 = match rng.gen_range(0..4) {
            0 => rng.gen_range(-100..100),
            1 => rng.gen_range(100..=255),
            2 => rng.gen_range(256..1000),
            _ => [99, 100, 254, 255, 256][rng.gen_range(0..5)],
        };
        mi_option_set(mi_option_t::mi_option_os_tag, tag as c_long);
        let fd = mmap_tag_fd();
        let expected_tag = if (100..=255).contains(&tag) {
            tag as c_int
        } else {
            254
        };
        assert_eq!(fd, expected_tag << 24, "wrong VM tag fd for os_tag={tag}");
    }
    mi_option_set(mi_option_t::mi_option_os_tag, original);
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
        let mut p = ptr::null_mut();
        let mut large = false;
        let mut zero = false;
        assert_eq!(
            _mi_prim_alloc(
                ptr::null_mut(),
                size,
                size,
                true,
                false,
                &mut large,
                &mut zero,
                &mut p
            ),
            0
        );
        assert!(!p.is_null());
        p.cast::<u8>().write_bytes(0xa5, size);
        assert!(!page_is_reusable(p));
        let mut needs_recommit = false;
        assert_eq!(_mi_prim_decommit(p, size, &mut needs_recommit), 0);
        let reusable = page_is_reusable(p);
        if needs_recommit {
            assert_eq!(_mi_prim_commit(p, size, &mut zero), 0);
        }
        assert_eq!(_mi_prim_reuse(p, size), 0);
        let reused = !page_is_reusable(p);
        p.cast::<u8>().write_bytes(0x5a, size);
        assert_eq!(p.cast::<u8>().add(size - 1).read(), 0x5a);
        assert_eq!(_mi_prim_free(p, size), 0);
        if !is_translated() {
            assert!(reusable, "decommitted pages must be reclaimable by Darwin");
            assert!(reused, "reuse must restore normal page accounting");
        }
    }
}

#[test]
fn thread_exit_without_custom_heap_does_not_create_theap_main_lazy_key() {
    use crate::pal::{ThreadSlot, tls_slot_exists};

    const CHILD_ENV: &str = "RIMALLOC_APPLE_LAZY_KEY_CHILD";
    if std::env::var_os(CHILD_ENV).is_some() {
        assert!(
            !tls_slot_exists::<{ ThreadSlot::THEAP_MAIN }>(),
            "THEAP_MAIN lazy key should start uncreated"
        );
        std::thread::spawn(|| unsafe {
            let p = crate::allocator::alloc::mi_malloc(64);
            assert!(!p.is_null());
            crate::allocator::free::mi_free(p);
        })
        .join()
        .expect("worker thread");
        assert!(
            !tls_slot_exists::<{ ThreadSlot::THEAP_MAIN }>(),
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
