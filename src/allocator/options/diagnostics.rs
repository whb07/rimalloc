//! Bounded diagnostic formatting, delayed startup buffering, and abort path.

use core::fmt;
use core::marker::PhantomData;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::allocator::init::{is_main_thread_tid, is_preloading};
use crate::allocator::scalar::DiagnosticError;
use crate::internal::DEBUG_MODE;
use crate::internal::atomic::AllocMutex;
use crate::internal::stack_str::StackStr;
use crate::pal::{Pal, Services as _, ThreadSlot, Tls as _};

use super::{OptionId, storage};

const MAX_DELAY_OUTPUT: usize = 16 * 1024;

struct DelayedOutput {
    buf: [u8; MAX_DELAY_OUTPUT],
    len: usize,
    flushed: bool,
}

impl DelayedOutput {
    const fn new() -> Self {
        Self {
            buf: [0; MAX_DELAY_OUTPUT],
            len: 0,
            flushed: false,
        }
    }
}

static DELAYED_OUTPUT: AllocMutex<DelayedOutput> = AllocMutex::new(DelayedOutput::new());
/// Whether messages go to the platform's diagnostic output. Until then they
/// are kept in `DELAYED_OUTPUT`.
static OUT_TO_STDERR: AtomicBool = AtomicBool::new(false);
struct MessageThrottle {
    /// Maximum number of messages (`usize::MAX` means unlimited, matching `< 0`).
    limit: AtomicUsize,
    count: AtomicUsize,
}

impl MessageThrottle {
    const fn decode_limit(raw_limit: i64) -> usize {
        if raw_limit < 0 {
            usize::MAX
        } else {
            raw_limit as usize
        }
    }

    const fn new(raw_limit: i64) -> Self {
        Self {
            limit: AtomicUsize::new(Self::decode_limit(raw_limit)),
            count: AtomicUsize::new(0),
        }
    }

    fn configure(&self, raw_limit: i64) {
        self.limit
            .store(Self::decode_limit(raw_limit), Ordering::Release);
    }

    /// Always show when verbose; otherwise only when `show_errors` is enabled
    /// and `count` has not exceeded `limit`.
    fn should_show<P: Pal>(&self) -> bool {
        if OptionId::Verbose.is_enabled::<P>() {
            return true;
        }
        if !OptionId::ShowErrors.is_enabled::<P>() {
            return false;
        }
        let limit = self.limit.load(Ordering::Acquire);
        if limit == 0 {
            return false;
        }
        let count = self.count.fetch_add(1, Ordering::AcqRel);
        count < limit
    }
}

static ERROR_THROTTLE: MessageThrottle =
    MessageThrottle::new(storage::option_spec(OptionId::MaxErrors).default);
static WARNING_THROTTLE: MessageThrottle =
    MessageThrottle::new(storage::option_spec(OptionId::MaxWarnings).default);

fn out_buf<P: Pal>(msg: &[u8]) {
    let mut n = msg.len();
    if n == 0 || n >= MAX_DELAY_OUTPUT {
        return;
    }

    let already_flushed = {
        let mut delayed = DELAYED_OUTPUT.lock::<P>();
        if delayed.flushed {
            true
        } else {
            let start = delayed.len;
            if start < MAX_DELAY_OUTPUT {
                if start + n >= MAX_DELAY_OUTPUT {
                    n = MAX_DELAY_OUTPUT - start - 1;
                }
                delayed.buf[start..start + n].copy_from_slice(&msg[..n]);
                delayed.len = start + n;
            }
            false
        }
    };
    if already_flushed {
        out_stderr::<P>(msg);
    }
}

fn out_stderr<P: Pal>(msg: &[u8]) {
    if !msg.is_empty() {
        P::Services::write_stderr(msg);
    }
}

fn out<P: Pal>(msg: &[u8]) {
    if OUT_TO_STDERR.load(Ordering::Acquire) {
        out_stderr::<P>(msg);
    } else {
        out_buf::<P>(msg);
    }
}

struct RecurseGuard<P: Pal>(PhantomData<fn() -> P>);

impl<P: Pal> RecurseGuard<P> {
    fn try_enter() -> Option<Self> {
        // A lazy cold slot is created on first use, which is too early while
        // the process is still loading.
        if P::Tls::LAZY_COLD_SLOTS && is_preloading() {
            return None;
        }
        if !P::Tls::get::<{ ThreadSlot::RECURSE }>().is_null() {
            return None;
        }
        P::Tls::set::<{ ThreadSlot::RECURSE }>(ptr::without_provenance_mut(1));
        Some(Self(PhantomData))
    }
}

impl<P: Pal> Drop for RecurseGuard<P> {
    fn drop(&mut self) {
        P::Tls::set::<{ ThreadSlot::RECURSE }>(ptr::null_mut());
    }
}

fn write_parts<P: Pal>(prefix: Option<&str>, message: &str) {
    if let Some(prefix) = prefix {
        out::<P>(prefix.as_bytes());
    }
    out::<P>(message.as_bytes());
}

/// Writes `prefix`, if any, and `message` as one diagnostic message.
#[cfg(rimalloc_os_process)]
#[inline(never)]
pub(crate) fn write_diagnostic_message<P: Pal>(prefix: Option<&str>, message: &str) {
    let Some(_guard) = RecurseGuard::<P>::try_enter() else {
        return;
    };
    write_parts::<P>(prefix, message);
}

fn write_fmt<P: Pal>(prefix: Option<&str>, args: fmt::Arguments<'_>) {
    let Some(_guard) = RecurseGuard::<P>::try_enter() else {
        return;
    };
    let text = StackStr::<1024>::format(args);
    write_parts::<P>(prefix, text.as_str());
}

fn write_thread_prefixed<P: Pal>(prefix: &str, args: fmt::Arguments<'_>) {
    let tid = P::Tls::thread_id().get();
    if !is_main_thread_tid(tid) && prefix.len() <= 32 {
        let tprefix = StackStr::<64>::format(format_args!("{prefix}thread 0x{tid:x}: "));
        write_fmt::<P>(Some(tprefix.as_str()), args);
        return;
    }
    write_fmt::<P>(Some(prefix), args);
}

#[inline(never)]
pub(crate) fn verbose_message<P: Pal>(args: fmt::Arguments<'_>) {
    if !OptionId::Verbose.is_enabled::<P>() {
        return;
    }
    write_fmt::<P>(Some("rimalloc: "), args);
}

#[inline(never)]
pub(crate) fn warning_message<P: Pal>(args: fmt::Arguments<'_>) {
    if !WARNING_THROTTLE.should_show::<P>() {
        return;
    }
    write_thread_prefixed::<P>("rimalloc: warning: ", args);
}

#[inline(never)]
pub(crate) fn error_message<P: Pal>(err: DiagnosticError, args: fmt::Arguments<'_>) {
    crate::pal::probe::error(err as usize);
    if ERROR_THROTTLE.should_show::<P>() {
        write_thread_prefixed::<P>("rimalloc: error: ", args);
    }
    if err == DiagnosticError::Corruption && (DEBUG_MODE || cfg!(feature = "secure")) {
        P::Services::abort();
    }
}

pub(crate) fn print<P: Pal>() {
    write_fmt::<P>(
        None,
        format_args!("rimalloc v{}\n", env!("CARGO_PKG_VERSION")),
    );

    for option in storage::all_options() {
        let value = option.get::<P>();
        let spec = storage::option_spec(option);
        let unit = spec.display_unit();
        write_fmt::<P>(
            None,
            format_args!("option '{}': {value}{unit}\n", spec.name),
        );
    }

    write_fmt::<P>(
        None,
        format_args!(
            "debug level : {}\n",
            if cfg!(debug_assertions) { 2 } else { 0 }
        ),
    );
    write_fmt::<P>(
        None,
        format_args!(
            "secure level: {}\n",
            if crate::internal::SECURE_MODE { 4 } else { 0 }
        ),
    );
    write_fmt::<P>(
        None,
        format_args!("mem tracking: {}\n", crate::internal::TRACK_ENABLED),
    );
    if super::guarded_sampling_enabled::<P>() {
        write_fmt::<P>(None, format_args!("guarded build: enabled\n"));
    } else {
        write_fmt::<P>(None, format_args!("guarded build: disabled\n"));
    }
}

/// Logs an assertion failure directly to stderr and aborts the process.
#[cold]
pub(crate) fn assert_fail<P: Pal>(assertion: &str, file: &str, line: u32, func: Option<&str>) -> ! {
    let func = func.unwrap_or("");
    // Write the failure straight to the platform's diagnostic output first:
    // the buffered output path below may itself be what is broken.
    let msg = StackStr::<512>::format(format_args!(
        "rimalloc PANIC or ASSERT FAILED: at {file}:{line}, {func}\n  assertion: {assertion}\n"
    ));
    P::Services::write_stderr(msg.as_bytes());
    write_fmt::<P>(
        None,
        format_args!(
            "rimalloc: assertion failed: at \"{file}\":{line}, {func}\n  assertion: \"{assertion}\"\n"
        ),
    );
    P::Services::abort();
}

#[cfg(debug_assertions)]
#[cold]
pub(crate) fn debug_assert_fail_handler<P: Pal>(assertion: &str, file: &str, line: u32) -> ! {
    assert_fail::<P>(assertion, file, line, None)
}

pub(super) fn configure_warning_limit(max_warnings: i64) {
    WARNING_THROTTLE.configure(max_warnings);
}

pub(super) fn configure_error_limit(max_errors: i64) {
    ERROR_THROTTLE.configure(max_errors);
}

/// Writes delayed startup messages to stderr and switches subsequent messages
/// directly to stderr under lock so concurrent callers cannot drop messages.
pub(super) fn add_stderr_output<P: Pal>() {
    if OUT_TO_STDERR.load(Ordering::Acquire) {
        return;
    }
    let mut delayed = DELAYED_OUTPUT.lock::<P>();
    if delayed.flushed {
        return;
    }
    let count = delayed.len.min(MAX_DELAY_OUTPUT);
    delayed.flushed = true;
    if count > 0 {
        out_stderr::<P>(&delayed.buf[..count]);
    }
    OUT_TO_STDERR.store(true, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;
    type P = crate::pal::ActivePal;

    #[test]
    fn message_throttle_zero_suppresses_and_positive_caps_exact_count() {
        let mut options = super::storage::OptionOverrides::lock::<P>();
        options.set_enabled::<P>(OptionId::Verbose, false);
        options.set_enabled::<P>(OptionId::ShowErrors, true);

        let suppressed = MessageThrottle::new(0);
        assert!(!suppressed.should_show::<P>());
        assert!(!suppressed.should_show::<P>());

        let capped = MessageThrottle::new(2);
        assert!(capped.should_show::<P>());
        // Reconfiguring the limit preserves the already-emitted count.
        capped.configure(2);
        assert!(capped.should_show::<P>());
        assert!(!capped.should_show::<P>());
        assert!(!capped.should_show::<P>());

        let unlimited = MessageThrottle::new(1);
        unlimited.configure(-1);
        for _ in 0..8 {
            assert!(unlimited.should_show::<P>());
        }
    }

    #[cfg(rimalloc_os_process)]
    #[test]
    fn startup_max_warnings_zero_suppresses_invalid_env_warnings() {
        const CHILD_ENV: &str = "RIMALLOC_MAX_WARNINGS_ZERO_CHILD";
        const TEST_NAME: &str = "allocator::options::diagnostics::tests::startup_max_warnings_zero_suppresses_invalid_env_warnings";

        if std::env::var_os(CHILD_ENV).is_some() {
            crate::allocator::options::init::<P>();
            crate::allocator::options::post_init::<P>();
            return;
        }

        let current_exe = std::env::current_exe().expect("current test executable path");
        let mut cmd = std::process::Command::new(current_exe);
        for (key, _) in std::env::vars_os() {
            if key
                .to_str()
                .is_some_and(|k| k.to_ascii_uppercase().starts_with("RIMALLOC_"))
            {
                cmd.env_remove(key);
            }
        }
        let output = cmd
            .arg("--exact")
            .arg(TEST_NAME)
            .arg("--nocapture")
            .env(CHILD_ENV, "1")
            .env("RIMALLOC_SHOW_ERRORS", "1")
            .env("RIMALLOC_MAX_WARNINGS", "0")
            .env("RIMALLOC_MAX_ERRORS", "bogus")
            .env("RIMALLOC_PURGE_DELAY", "bogus")
            .output()
            .expect("run max_warnings=0 child process");
        assert!(
            output.status.success(),
            "max_warnings=0 child failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.stderr.is_empty(),
            "expected zero stderr warnings when RIMALLOC_MAX_WARNINGS=0, got: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
