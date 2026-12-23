//! Hosted-only unit tests that exercise real OS virtual memory (`reserve`,
//! `commit`, `decommit`, `protect`, guard pages), `errno` preservation, raw
//! `pthread_create`, ELF TLS, and `crate::__capi`.

mod alloc;
mod init;
#[cfg(all(unix, not(miri)))]
mod os;

/// Runs `body` inside an isolated child invocation of the current test binary
/// (identified by `marker`) so process-global allocator state does not race
/// sibling unit tests.
#[cfg(all(not(miri), any(unix, feature = "guarded", feature = "std")))]
pub(super) fn run_in_child(marker: &str, test: &str, body: impl FnOnce()) {
    if std::env::var_os(marker).is_none() {
        let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .env(marker, "1")
            .args(["--exact", test, "--nocapture"])
            .status()
            .expect("spawn test child");
        assert!(status.success(), "{test} child failed: {status}");
        return;
    }
    body();
}
