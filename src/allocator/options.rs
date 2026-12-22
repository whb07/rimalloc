//! Allocator option identifiers, storage accessors, and diagnostic reporting.

#![deny(unsafe_code)]

mod diagnostics;
mod storage;
mod typed;

#[cfg(rimalloc_os_process)]
pub(crate) use diagnostics::write_diagnostic_message;
pub(crate) use diagnostics::{assert_fail, error_message, print, verbose_message, warning_message};
#[cfg(test)]
pub(crate) use storage::OptionOverrides;
#[cfg(rimalloc_inspect)]
pub(crate) use storage::{OPTION_ENTRIES, OPTION_VALUES};
pub(crate) use typed::*;

#[repr(usize)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OptionId {
    ShowErrors,
    ShowStats,
    Verbose,
    ArenaEagerCommit,
    PurgeDecommits,
    AllowLargeOsPages,
    PurgeDelay,
    UseNumaNodes,
    DisallowOsAlloc,
    OsTag,
    MaxErrors,
    MaxWarnings,
    #[cfg(rimalloc_os_process)]
    DestroyOnExit,
    ArenaReserve,
    DisallowArenaAlloc,
    #[cfg(feature = "guarded")]
    GuardedMin,
    #[cfg(feature = "guarded")]
    GuardedMax,
    #[cfg(feature = "guarded")]
    GuardedPrecise,
    #[cfg(feature = "guarded")]
    GuardedSampleRate,
    #[cfg(feature = "guarded")]
    GuardedSampleSeed,
    GenericCollect,
    PageReclaimOnFree,
    PageFullRetain,
    PageMaxCandidates,
    MaxVaBits,
    PageMapCommit,
    PageCommitOnDemand,
    PageMaxReclaim,
    PageCrossThreadMaxReclaim,
    AllowThp,
    MinimalPurgeSize,
    ArenaMaxObjectSize,
    ArenaIsNumaLocal,
    ArenaNumaBind,
}

impl OptionId {
    pub(crate) const COUNT: usize = storage::OPTION_COUNT;

    #[inline(always)]
    pub(crate) const fn index(self) -> usize {
        self as usize
    }
}

/// Whether this build includes guarded allocations and sampling is active.
#[inline]
fn guarded_sampling_enabled() -> bool {
    #[cfg(feature = "guarded")]
    {
        OptionId::GuardedSampleRate.get() > 0
    }
    #[cfg(not(feature = "guarded"))]
    {
        false
    }
}

#[inline(never)]
pub(crate) fn init() {
    // Configure warning throttle before parsing other options (including
    // `MaxErrors`, whose env parsing can emit a warning) so `max_warnings = 0`
    // suppresses startup env-parsing warnings.
    diagnostics::configure_warning_limit(OptionId::MaxWarnings.get());
    diagnostics::configure_error_limit(OptionId::MaxErrors.get());

    for option in storage::all_options() {
        let _ = option.get();
    }

    // Only a guarded build places guard pages, so only it needs small OS pages.
    // `options::effective_allow_large_os_pages()` enforces the runtime suppression
    // uniformly for both startup env and later `Config::set_allow_large_os_pages`.
    if guarded_sampling_enabled() && allow_large_os_pages() {
        warning_message(format_args!(
            "option 'allow_large_os_pages' is disabled to allow for guarded objects\n"
        ));
    }
}

#[inline(never)]
pub(crate) fn post_init() {
    diagnostics::add_stderr_output();
    if OptionId::Verbose.is_enabled() {
        print();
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

    #[test]
    fn effective_allow_large_os_pages_enforces_platform_and_guarded_capability() {
        let mut options = OptionOverrides::lock();
        options.set_enabled(OptionId::AllowLargeOsPages, true);
        assert!(allow_large_os_pages());

        if !crate::pal::EXPLICIT_LARGE_OS_PAGES {
            assert!(!effective_allow_large_os_pages());
            return;
        }

        #[cfg(feature = "guarded")]
        {
            options.set(OptionId::GuardedSampleRate, 1);
            assert!(!effective_allow_large_os_pages());
            options.set(OptionId::GuardedSampleRate, 0);
            assert!(effective_allow_large_os_pages());
        }

        #[cfg(not(feature = "guarded"))]
        {
            assert!(effective_allow_large_os_pages());
        }
    }
}
