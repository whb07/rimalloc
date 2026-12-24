//! Checks the selected backend against the `rimalloc_core::Pal` contract.

#[cfg(all(target_os = "macos", not(miri)))]
mod apple;
#[cfg(all(target_os = "macos", not(miri)))]
mod sys_apple;
#[cfg(all(target_os = "freebsd", not(miri)))]
mod sys_freebsd;
#[cfg(all(any(target_os = "linux", target_os = "android"), not(miri)))]
pub(crate) mod sys_linux;
#[cfg(all(windows, not(miri)))]
mod sys_windows;

use core::ptr;

use super::ActivePal as P;
use rimalloc_core::__raw::{config::PAGE_FLAG_MASK, testing::THREADID_ABANDONED_MAPPED};
#[cfg(all(unix, not(miri)))]
use rimalloc_core::Memory as _;
#[cfg(not(miri))]
use rimalloc_core::Services as _;
use rimalloc_core::{Pal, ThreadSlot, Tls as _};

type ActiveTls = <P as Pal>::Tls;

#[cfg(all(target_os = "linux", not(miri)))]
pub(crate) fn node_mask(nodes: &[u8]) -> rimalloc_core::NumaNodeMask {
    let mut mask = rimalloc_core::NumaNodeMask::EMPTY;
    for &node in nodes {
        mask.set(node);
    }
    mask
}

#[cfg(unix)]
fn slots() -> [*mut u8; ThreadSlot::COUNT] {
    [
        ActiveTls::get::<{ ThreadSlot::THEAP_DEFAULT }>(),
        ActiveTls::get::<{ ThreadSlot::THEAP_CACHED }>(),
        ActiveTls::get::<{ ThreadSlot::THREAD_LOCALS }>(),
        ActiveTls::get::<{ ThreadSlot::RECURSE }>(),
    ]
}

fn run_in_new_thread<T: Send + 'static>(body: impl FnOnce() -> T + Send + 'static) -> T {
    match std::thread::spawn(body).join() {
        Ok(value) => value,
        Err(_) => panic!("test thread panicked"),
    }
}

#[test]
fn thread_id_meets_the_contract() {
    let tid = ActiveTls::thread_id().get();
    assert_eq!(tid, ActiveTls::thread_id().get());
    assert_eq!(tid, rimalloc_core::__raw::testing::current_thread_id::<P>());
    assert!(tid > 1);
    assert_eq!(tid & PAGE_FLAG_MASK, 0);
    assert_ne!(tid, THREADID_ABANDONED_MAPPED);

    let child = run_in_new_thread(|| ActiveTls::thread_id().get());
    assert!(child > 1);
    assert_eq!(child & PAGE_FLAG_MASK, 0);
    assert_ne!(child, THREADID_ABANDONED_MAPPED);
    assert_ne!(tid, child);
}

/// A raw `pthread` start routine reads the slots before the new thread has
/// allocated; `std::thread` allocates first, which initializes the thread's
/// heap on targets where this test binary's `malloc` is the allocator under
/// test.
#[cfg(unix)]
#[test]
fn slots_start_at_their_initial_values_on_a_new_thread() {
    use core::ffi::c_void;

    extern "C" fn read_slots(out: *mut c_void) -> *mut c_void {
        // SAFETY: `out` is the spawning thread's array, which outlives the join.
        unsafe {
            out.cast::<[usize; ThreadSlot::COUNT]>()
                .write(slots().map(|slot| slot as usize))
        };
        ptr::null_mut()
    }

    let mut initial = [usize::MAX; ThreadSlot::COUNT];
    // SAFETY: the thread is joined before `initial` is read or dropped.
    unsafe {
        let mut thread = core::mem::zeroed::<libc::pthread_t>();
        let out = ptr::from_mut(&mut initial).cast::<c_void>();
        assert_eq!(
            libc::pthread_create(&raw mut thread, ptr::null(), read_slots, out),
            0
        );
        assert_eq!(libc::pthread_join(thread, ptr::null_mut()), 0);
    }

    let theap_empty = rimalloc_core::__raw::testing::empty_theap().as_ptr() as usize;
    let locals_empty =
        ptr::from_ref(&rimalloc_core::__raw::thread_local::THREAD_LOCALS_EMPTY) as usize;
    let expected = if ActiveTls::INIT_AS_NULL {
        [0; ThreadSlot::COUNT]
    } else {
        [theap_empty, theap_empty, locals_empty, 0]
    };
    assert_eq!(initial, expected);
}

#[test]
fn a_slot_is_private_to_its_thread() {
    run_in_new_thread(|| {
        // Only diagnostic output reads the recursion flag, so it may stay set
        // while another thread starts.
        let mut marker = 0_usize;
        ActiveTls::set::<{ ThreadSlot::RECURSE }>(ptr::from_mut(&mut marker).cast());
        let elsewhere = run_in_new_thread(|| ActiveTls::get::<{ ThreadSlot::RECURSE }>() as usize);
        let here = ActiveTls::get::<{ ThreadSlot::RECURSE }>() as usize;
        ActiveTls::set::<{ ThreadSlot::RECURSE }>(ptr::null_mut());

        assert_eq!(elsewhere, 0);
        assert_eq!(here, ptr::from_mut(&mut marker) as usize);
    });
}

/// An explicit `thread_done` must disarm the exit hook, or the destructor
/// would run on a heap that has already been released.
#[cfg(all(unix, not(miri)))]
#[test]
fn explicit_thread_done_disarms_the_exit_hook() {
    use rimalloc_core::__raw::testing::thread_init;

    let key = super::backend::thread_exit_key();
    let cleared = run_in_new_thread(move || {
        let mut cleared = true;
        for _ in 0..3 {
            thread_init::<P>();
            // SAFETY: initialization registered the process-lifetime key;
            // `pthread_getspecific` only reads this thread's value.
            assert!(!unsafe { libc::pthread_getspecific(key) }.is_null());
            unsafe { rimalloc_core::Allocator::<P>::new().thread_exit() };
            // SAFETY: the key stays registered after thread teardown. Only the
            // pointer value is inspected, never the released heap.
            cleared &= unsafe { libc::pthread_getspecific(key) }.is_null();
        }
        // Restore a live association even when testing a broken version, so
        // its stale destructor cannot run while the failure is reported.
        thread_init::<P>();
        cleared
    });
    assert!(
        cleared,
        "explicit teardown left a released thread heap armed"
    );
}

#[cfg(not(miri))]
#[test]
fn process_hooks_are_registered_with_the_loader() {
    // The attach hook is what ends preloading.
    assert!(!rimalloc_core::__raw::init::is_preloading());
}

#[cfg(all(unix, not(miri)))]
#[test]
fn write_stderr_preserves_errno_even_when_write_fails() {
    // Isolate FD 2 manipulation in a subprocess so parallel unit tests in the
    // parent process never observe a closed or replaced stderr descriptor.
    const CHILD_ENV: &str = "RIMALLOC_WRITE_STDERR_ERRNO_CHILD";
    const TEST: &str = "pal::tests::write_stderr_preserves_errno_even_when_write_fails";
    crate::host_tests::run_in_child(CHILD_ENV, TEST, || {
        // SAFETY: this child process runs only this single-threaded check.
        unsafe {
            assert_eq!(libc::close(2), 0);
            *super::backend::sys::errno_location() = 42;
            <P as Pal>::Services::write_stderr(b"errno-check");
            let after = *super::backend::sys::errno_location();
            *super::backend::sys::errno_location() = 0;
            assert_eq!(after, 42, "write_stderr clobbered thread errno");
        }
    });
}

#[cfg(not(miri))]
#[test]
fn the_system_entropy_source_works() {
    let mut a = [0u8; 32];
    let mut b = [0u8; 32];
    assert!(<P as Pal>::Services::random_buf(&mut a));
    assert!(<P as Pal>::Services::random_buf(&mut b));
    assert_ne!(a, [0; 32]);
    assert_ne!(a, b);
}

#[cfg(all(unix, not(miri)))]
#[test]
fn decommit_failure_returns_err() {
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    // Unaligned address (1 byte into a page) makes `madvise` fail with EINVAL
    // without touching any valid mapping.
    let invalid = core::ptr::NonNull::new(ptr::without_provenance_mut::<u8>(page + 1)).unwrap();
    // SAFETY: testing error path of `Memory::decommit` on an invalid unaligned address.
    let res = unsafe { <P as Pal>::Memory::decommit(invalid, page) };
    assert!(res.is_err(), "unaligned decommit must fail");
}

/// A value longer than the buffer is truncated, as upstream's `environ` path
/// does, so the option parser still sees it. The variable is set in a child
/// process: changing the environment in this multi-threaded test binary would
/// race other tests reading it.
#[cfg(all(
    not(miri),
    any(target_os = "linux", target_os = "macos", target_os = "freebsd")
))]
#[test]
fn getenv_reports_too_long_present_and_missing() {
    const MARKER: &str = "RIMALLOC_TEST_GETENV_CHILD";
    const NAME: &str = "RIMALLOC_TEST_LONG_ENV";
    const EMPTY: &str = "RIMALLOC_TEST_EMPTY_ENV";
    if std::env::var_os(MARKER).is_none() {
        let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .env(MARKER, "1")
            .env(NAME, "x".repeat(100))
            .env(EMPTY, "")
            .env_remove("RIMALLOC_TEST_UNSET_ENV")
            .args([
                "--exact",
                "pal::tests::getenv_reports_too_long_present_and_missing",
            ])
            .stderr(std::process::Stdio::null())
            .status()
            .expect("spawn test child");
        assert!(status.success(), "getenv child failed: {status}");
        return;
    }
    let mut small = [0u8; 65];
    assert_eq!(
        <P as Pal>::Services::getenv(c"rimalloc_test_long_env", &mut small),
        Err(())
    );
    assert_eq!(
        <P as Pal>::Services::getenv(c"rimalloc_test_long_env", &mut []),
        Err(())
    );
    assert_eq!(
        <P as Pal>::Services::getenv(c"rimalloc_test_empty_env", &mut small),
        Ok(Some(0))
    );
    assert_eq!(
        <P as Pal>::Services::getenv(c"rimalloc_test_empty_env", &mut []),
        Ok(Some(0))
    );
    assert_eq!(
        <P as Pal>::Services::getenv(c"RIMALLOC_TEST_UNSET_ENV", &mut []),
        Ok(None)
    );
    rimalloc_core::conformance::check_getenv_case_insensitive::<<P as Pal>::Services>(
        c"rimalloc_test_long_env",
    )
    .expect("case-insensitive getenv conformance");

    // Child stderr is redirected to `/dev/null`, so verify non-empty
    // `write_stderr` reaches the OS write syscall without clobbering `errno`.
    #[cfg(not(miri))]
    {
        super::set_errno(42);
        <P as Pal>::Services::write_stderr(b"rimalloc stderr errno preservation probe\n");
        assert_eq!(super::get_errno(), 42);
    }

    let mut fits = [0u8; 100];
    assert_eq!(
        <P as Pal>::Services::getenv(c"RIMALLOC_TEST_LONG_ENV", &mut fits),
        Ok(Some(100))
    );
    assert!(fits.iter().all(|&b| b == b'x'));
    assert_eq!(
        <P as Pal>::Services::getenv(c"RIMALLOC_TEST_UNSET_ENV", &mut fits),
        Ok(None)
    );
}

#[test]
fn hosted_pal_passes_core_conformance_suite() {
    run_in_new_thread(|| {
        rimalloc_core::conformance::check_pal::<P>().expect("Pal conformance");
        #[cfg(not(miri))]
        rimalloc_core::conformance::check_error_preserved::<P>(super::set_errno, super::get_errno)
            .expect("errno preservation conformance");
    });
}
