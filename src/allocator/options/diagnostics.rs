//! Bounded diagnostic formatting, delayed startup buffering, and abort path.

use core::fmt;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};

use crate::allocator::init::{current_thread_id, is_main_thread, is_preloading};
use crate::internal::DEBUG_MODE;
use crate::internal::atomic::AllocMutex;
use crate::internal::stack_str::StackStr;
use crate::pal::{self, ThreadSlot};
use crate::types::{ALLOCATOR_VERSION, DiagnosticError};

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
static MAX_ERROR_COUNT: AtomicI64 = AtomicI64::new(16);
static MAX_WARNING_COUNT: AtomicI64 = AtomicI64::new(16);
static ERROR_COUNT: AtomicUsize = AtomicUsize::new(0);
static WARNING_COUNT: AtomicUsize = AtomicUsize::new(0);

fn out_buf(msg: &[u8]) {
    let mut n = msg.len();
    if n == 0 || n >= MAX_DELAY_OUTPUT {
        return;
    }

    let already_flushed = {
        let mut delayed = DELAYED_OUTPUT.lock();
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
        out_stderr(msg);
    }
}

/// Writes the delayed messages to the platform's diagnostic output, and marks
/// all subsequent messages to go directly to stderr while still under lock so
/// concurrent callers cannot drop messages during the transition.
fn out_buf_flush() {
    let mut delayed = DELAYED_OUTPUT.lock();
    if delayed.flushed {
        return;
    }
    let count = delayed.len.min(MAX_DELAY_OUTPUT);
    delayed.flushed = true;
    if count > 0 {
        out_stderr(&delayed.buf[..count]);
    }
    OUT_TO_STDERR.store(true, Ordering::Release);
}

fn out_stderr(msg: &[u8]) {
    if !msg.is_empty() {
        pal::write_stderr(msg);
    }
}

fn out(msg: &[u8]) {
    if OUT_TO_STDERR.load(Ordering::Acquire) {
        out_stderr(msg);
    } else {
        out_buf(msg);
    }
}

struct RecurseGuard;

impl RecurseGuard {
    fn try_enter() -> Option<Self> {
        // A lazy cold slot is created on first use, which is too early while
        // the process is still loading.
        if pal::TLS_LAZY_COLD_SLOTS && is_preloading() {
            return None;
        }
        if !pal::tls_get::<{ ThreadSlot::RECURSE }>().is_null() {
            return None;
        }
        pal::tls_set::<{ ThreadSlot::RECURSE }>(ptr::without_provenance_mut(1));
        Some(Self)
    }
}

impl Drop for RecurseGuard {
    fn drop(&mut self) {
        pal::tls_set::<{ ThreadSlot::RECURSE }>(ptr::null_mut());
    }
}

fn fputs_inner(prefix: Option<&str>, message: &str) {
    if let Some(prefix) = prefix {
        out(prefix.as_bytes());
    }
    out(message.as_bytes());
}

/// Writes `prefix`, if any, and `message` as one diagnostic message.
#[inline(never)]
pub(crate) fn write_diagnostic_message(prefix: Option<&str>, message: &str) {
    let Some(_guard) = RecurseGuard::try_enter() else {
        return;
    };
    fputs_inner(prefix, message);
}

fn fprintf(args: fmt::Arguments<'_>) {
    let text = StackStr::<1024>::format(args);
    write_diagnostic_message(None, text.as_str());
}

fn vfprintf(prefix: &str, args: fmt::Arguments<'_>) {
    let Some(_guard) = RecurseGuard::try_enter() else {
        return;
    };
    let text = StackStr::<1024>::format(args);
    fputs_inner(Some(prefix), text.as_str());
}

/// Calls `f` with `prefix`, extended by the thread id when not on the main thread.
fn with_thread_prefix(prefix: &str, f: impl FnOnce(&str)) {
    if !is_main_thread() && prefix.len() <= 32 {
        let tprefix =
            StackStr::<64>::format(format_args!("{prefix}thread 0x{:x}: ", current_thread_id()));
        f(tprefix.as_str());
        return;
    }
    f(prefix);
}

fn vfprintf_thread(prefix: &str, args: fmt::Arguments<'_>) {
    with_thread_prefix(prefix, |prefix| vfprintf(prefix, args));
}

#[inline(never)]
pub(crate) fn verbose_message(args: fmt::Arguments<'_>) {
    if !storage::option_is_enabled(OptionId::Verbose) {
        return;
    }
    vfprintf("mimalloc: ", args);
}

/// Error/warning throttle: always show when verbose, otherwise only when
/// `show_errors` is enabled and `count` has not exceeded `max_count`.
fn should_show(max_count: &AtomicI64, count: &AtomicUsize) -> bool {
    if storage::option_is_enabled(OptionId::Verbose) {
        return true;
    }
    if !storage::option_is_enabled(OptionId::ShowErrors) {
        return false;
    }
    let max_count = max_count.load(Ordering::Acquire);
    let count = count.fetch_add(1, Ordering::AcqRel);
    !(max_count >= 0 && (count as u64) > (max_count as u64))
}

fn show_error_message(args: fmt::Arguments<'_>) {
    if !should_show(&MAX_ERROR_COUNT, &ERROR_COUNT) {
        return;
    }
    vfprintf_thread("mimalloc: error: ", args);
}

#[inline(never)]
pub(crate) fn warning_message(args: fmt::Arguments<'_>) {
    if !should_show(&MAX_WARNING_COUNT, &WARNING_COUNT) {
        return;
    }
    vfprintf_thread("mimalloc: warning: ", args);
}

#[inline(never)]
pub(crate) fn error_message(err: DiagnosticError, args: fmt::Arguments<'_>) {
    show_error_message(args);
    error_default(err);
}

fn error_default(err: DiagnosticError) {
    if err == DiagnosticError::Corruption && (DEBUG_MODE || cfg!(feature = "secure")) {
        pal::abort();
    }
}

pub(crate) fn options_print() {
    let vermajor = ALLOCATOR_VERSION / 10000;
    let verminor = (ALLOCATOR_VERSION % 10000) / 100;
    let verpatch = ALLOCATOR_VERSION % 100;
    fprintf(format_args!(
        "v{vermajor}.{verminor}.{verpatch} (Rust translation)\n"
    ));

    for option in storage::all_options() {
        let value = storage::option_get(option);
        let spec = storage::option_spec(option);
        let unit = if spec.uses_kib() { "KiB" } else { "" };
        fprintf(format_args!("option '{}': {value} {unit}\n", spec.name));
    }

    fprintf(format_args!(
        "debug level : {}\n",
        if cfg!(debug_assertions) { 2 } else { 0 }
    ));
    fprintf(format_args!(
        "secure level: {}\n",
        if crate::internal::SECURE_MODE { 4 } else { 0 }
    ));
    fprintf(format_args!(
        "mem tracking: {}\n",
        crate::internal::TRACK_ENABLED
    ));
    if storage::option_get(OptionId::GuardedSampleRate) != 0 {
        fprintf(format_args!("guarded build: enabled\n"));
    } else {
        fprintf(format_args!("guarded build: disabled\n"));
    }
}

/// Logs an assertion failure directly to stderr and aborts the process.
#[cold]
pub(crate) fn assert_fail(assertion: &str, file: &str, line: u32, func: Option<&str>) -> ! {
    let func = func.unwrap_or("");
    // Write the failure straight to the platform's diagnostic output first:
    // the buffered output path below may itself be what is broken.
    let msg = StackStr::<512>::format(format_args!(
        "mimalloc PANIC or ASSERT FAILED: at {file}:{line}, {func}\n  assertion: {assertion}\n"
    ));
    pal::write_stderr(msg.as_bytes());
    fprintf(format_args!(
        "mimalloc: assertion failed: at \"{file}\":{line}, {func}\n  assertion: \"{assertion}\"\n"
    ));
    pal::abort();
}

pub(super) fn configure_error_limits(max_errors: i64, max_warnings: i64) {
    MAX_ERROR_COUNT.store(max_errors, Ordering::Release);
    MAX_WARNING_COUNT.store(max_warnings, Ordering::Release);
    ERROR_COUNT.store(0, Ordering::Release);
    WARNING_COUNT.store(0, Ordering::Release);
}

pub(super) fn add_stderr_output() {
    if OUT_TO_STDERR.load(Ordering::Acquire) {
        return;
    }
    out_buf_flush();
}
