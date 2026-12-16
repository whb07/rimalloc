//! Allocator option identifiers, storage accessors, and diagnostic reporting.

mod diagnostics;
mod storage;

#[cfg(rimalloc_os_process)]
pub(crate) use diagnostics::write_diagnostic_message;
pub(crate) use diagnostics::{
    assert_fail, error_message, options_print, verbose_message, warning_message,
};
#[cfg(test)]
pub(crate) use storage::OptionOverrides;

#[repr(usize)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OptionId {
    ShowErrors = 0,
    ShowStats = 1,
    Verbose = 2,
    ArenaEagerCommit = 3,
    PurgeDecommits = 4,
    AllowLargeOsPages = 5,
    PurgeDelay = 6,
    UseNumaNodes = 7,
    DisallowOsAlloc = 8,
    OsTag = 9,
    MaxErrors = 10,
    MaxWarnings = 11,
    DestroyOnExit = 12,
    ArenaReserve = 13,
    ArenaPurgeMult = 14,
    DisallowArenaAlloc = 15,
    GuardedMin = 16,
    GuardedMax = 17,
    GuardedPrecise = 18,
    GuardedSampleRate = 19,
    GuardedSampleSeed = 20,
    GenericCollect = 21,
    PageReclaimOnFree = 22,
    PageFullRetain = 23,
    PageMaxCandidates = 24,
    MaxVaBits = 25,
    PageMapCommit = 26,
    PageCommitOnDemand = 27,
    PageMaxReclaim = 28,
    PageCrossThreadMaxReclaim = 29,
    AllowThp = 30,
    MinimalPurgeSize = 31,
    ArenaMaxObjectSize = 32,
    ArenaIsNumaLocal = 33,
}

impl OptionId {
    pub(crate) const COUNT: usize = 34;

    #[inline(always)]
    pub(crate) const fn index(self) -> usize {
        self as usize
    }

    #[inline]
    pub(crate) fn get_fast(self) -> i64 {
        #[cfg(feature = "bench-diagnostics")]
        crate::allocator::bench_diagnostics::option_read(self);
        storage::option_get_fast(self)
    }
}

#[inline(never)]
pub(crate) fn options_init() {
    for option in storage::all_options() {
        let _ = option.get();
    }

    diagnostics::configure_error_limits(OptionId::MaxErrors.get(), OptionId::MaxWarnings.get());

    // Only a guarded build places guard pages, so only it needs small OS pages.
    if crate::internal::GUARDED_MODE
        && OptionId::GuardedSampleRate.get() > 0
        && OptionId::AllowLargeOsPages.is_enabled()
    {
        OptionId::AllowLargeOsPages.disable();
        warning_message(format_args!(
            "option 'allow_large_os_pages' is disabled to allow for guarded objects\n"
        ));
    }
}

#[inline(never)]
pub(crate) fn options_post_init() {
    diagnostics::add_stderr_output();
    if OptionId::Verbose.is_enabled() {
        options_print();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[cfg(unix)]
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn assert_fail_aborts_instead_of_unwinding() {
        const CHILD_ENV: &str = "RIMALLOC_FFI_PANIC_AUDIT_ASSERT_CHILD";
        const TEST_NAME: &str =
            "allocator::options::tests::assert_fail_aborts_instead_of_unwinding";

        if std::env::var_os(CHILD_ENV).is_some() {
            assert_fail(
                "false",
                "options.rs",
                line!(),
                Some("assert_fail_aborts_instead_of_unwinding"),
            );
        }

        let current_exe = std::env::current_exe().expect("current test executable path");
        let status = Command::new(current_exe)
            .arg("--exact")
            .arg(TEST_NAME)
            .arg("--nocapture")
            .env(CHILD_ENV, "1")
            .status()
            .expect("run assertion-abort child process");

        assert!(
            !status.success(),
            "assert failure child unexpectedly returned"
        );
        #[cfg(unix)]
        assert_eq!(status.signal(), Some(6), "expected SIGABRT from child");
    }
}
