//! Allocator option identifiers, storage accessors, and diagnostic reporting.

mod diagnostics;
mod storage;

#[cfg(mi_os_process)]
pub(crate) use diagnostics::_mi_fputs;
pub(crate) use diagnostics::{
    _mi_error_message_fmt, _mi_verbose_message, _mi_warning_message_fmt, assert_fail,
};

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

    pub(crate) const ALL: [Self; Self::COUNT] = [
        Self::ShowErrors,
        Self::ShowStats,
        Self::Verbose,
        Self::ArenaEagerCommit,
        Self::PurgeDecommits,
        Self::AllowLargeOsPages,
        Self::PurgeDelay,
        Self::UseNumaNodes,
        Self::DisallowOsAlloc,
        Self::OsTag,
        Self::MaxErrors,
        Self::MaxWarnings,
        Self::DestroyOnExit,
        Self::ArenaReserve,
        Self::ArenaPurgeMult,
        Self::DisallowArenaAlloc,
        Self::GuardedMin,
        Self::GuardedMax,
        Self::GuardedPrecise,
        Self::GuardedSampleRate,
        Self::GuardedSampleSeed,
        Self::GenericCollect,
        Self::PageReclaimOnFree,
        Self::PageFullRetain,
        Self::PageMaxCandidates,
        Self::MaxVaBits,
        Self::PageMapCommit,
        Self::PageCommitOnDemand,
        Self::PageMaxReclaim,
        Self::PageCrossThreadMaxReclaim,
        Self::AllowThp,
        Self::MinimalPurgeSize,
        Self::ArenaMaxObjectSize,
        Self::ArenaIsNumaLocal,
    ];

    #[inline(always)]
    pub(crate) const fn index(self) -> usize {
        self as usize
    }
}

/// Interpreted arena eager-commit policy from [`OptionId::ArenaEagerCommit`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EagerCommitMode {
    Disabled,
    Enabled,
    Auto,
}

#[inline]
pub(crate) fn option_get_fast(option: OptionId) -> i64 {
    #[cfg(feature = "bench-diagnostics")]
    crate::allocator::bench_diagnostics::option_read(option);
    storage::option_get_fast(option)
}

#[inline]
pub(crate) fn option_get(option: OptionId) -> i64 {
    storage::option_get(option)
}

#[inline]
pub(crate) fn option_get_clamp(option: OptionId, min: i64, max: i64) -> i64 {
    storage::option_get_clamp(option, min, max)
}

#[inline]
pub(crate) fn option_get_size(option: OptionId) -> usize {
    storage::option_get_size(option)
}

#[inline]
pub(crate) fn option_set(option: OptionId, value: i64) {
    storage::option_set(option, value);
}

#[inline]
pub(crate) fn option_is_enabled(option: OptionId) -> bool {
    storage::option_is_enabled(option)
}

#[inline]
pub(crate) fn option_set_enabled(option: OptionId, enable: bool) {
    storage::option_set_enabled(option, enable);
}

#[inline]
pub(crate) fn option_enable(option: OptionId) {
    storage::option_enable(option);
}

#[inline]
pub(crate) fn option_disable(option: OptionId) {
    storage::option_disable(option);
}

#[inline]
pub(crate) fn option_eager_commit_mode() -> EagerCommitMode {
    match option_get(OptionId::ArenaEagerCommit) {
        2 => EagerCommitMode::Auto,
        1 => EagerCommitMode::Enabled,
        _ => EagerCommitMode::Disabled,
    }
}

pub(crate) fn options_print() {
    diagnostics::options_print();
}

#[inline(never)]
pub(crate) fn options_init() {
    for option in OptionId::ALL {
        let _ = option_get(option);
    }

    diagnostics::configure_error_limits(
        option_get(OptionId::MaxErrors),
        option_get(OptionId::MaxWarnings),
    );

    if option_get(OptionId::GuardedSampleRate) > 0 && option_is_enabled(OptionId::AllowLargeOsPages)
    {
        option_disable(OptionId::AllowLargeOsPages);
        _mi_warning_message_fmt(format_args!(
            "option 'allow_large_os_pages' is disabled to allow for guarded objects\n"
        ));
    }
}

#[inline(never)]
pub(crate) fn options_post_init() {
    diagnostics::add_stderr_output();
    if option_is_enabled(OptionId::Verbose) {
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
    fn mimalloc_assert_fail_aborts_instead_of_unwinding() {
        const CHILD_ENV: &str = "MI_FFI_PANIC_AUDIT_ASSERT_CHILD";
        const TEST_NAME: &str =
            "allocator::options::tests::mimalloc_assert_fail_aborts_instead_of_unwinding";

        if std::env::var_os(CHILD_ENV).is_some() {
            assert_fail(
                "false",
                "options.rs",
                line!(),
                Some("mimalloc_assert_fail_aborts_instead_of_unwinding"),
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
