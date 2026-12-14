//! Bounded diagnostic formatting and callback registration/invocation.

use core::ffi::{CStr, c_char, c_long};
use core::fmt;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};

use crate::allocator::init::{_mi_is_main_thread, _mi_preloading, _mi_thread_id};
use crate::internal::MI_DEBUG;
use crate::internal::atomic::AllocMutex;
use crate::internal::cstr::mi_vsnprintf_args;
use crate::pal::{self, ThreadSlot};
use crate::types::Errno;
use crate::types::MI_MALLOC_VERSION;

use super::{mi_option_t, storage};

const MI_MAX_DELAY_OUTPUT: usize = 16 * 1024;

struct DelayedOutput {
    buf: [u8; MI_MAX_DELAY_OUTPUT + 1],
    len: usize,
    flushed: bool,
}

impl DelayedOutput {
    const fn new() -> Self {
        Self {
            buf: [0; MI_MAX_DELAY_OUTPUT + 1],
            len: 0,
            flushed: false,
        }
    }
}

static DELAYED_OUTPUT: AllocMutex<DelayedOutput> = AllocMutex::new(DelayedOutput::new());
/// Whether messages go to the platform's diagnostic output. Until then they
/// are kept in `DELAYED_OUTPUT`.
static out_to_stderr: AtomicBool = AtomicBool::new(false);
static mi_max_error_count: AtomicIsize = AtomicIsize::new(16);
static mi_max_warning_count: AtomicIsize = AtomicIsize::new(16);
static error_count: AtomicUsize = AtomicUsize::new(0);
static warning_count: AtomicUsize = AtomicUsize::new(0);

fn option_get(option: mi_option_t) -> c_long {
    storage::option_get(option)
}

fn option_is_enabled(option: mi_option_t) -> bool {
    storage::option_is_enabled(option)
}

unsafe fn mi_out_buf(msg: *const c_char) {
    if msg.is_null() {
        return;
    }

    let msg_bytes = unsafe { CStr::from_ptr(msg).to_bytes() };
    let mut n = msg_bytes.len();
    if n == 0 || n >= MI_MAX_DELAY_OUTPUT {
        return;
    }

    let already_flushed = {
        let mut delayed = DELAYED_OUTPUT.lock();
        if delayed.flushed {
            true
        } else {
            let start = delayed.len;
            if start < MI_MAX_DELAY_OUTPUT {
                if start + n >= MI_MAX_DELAY_OUTPUT {
                    n = MI_MAX_DELAY_OUTPUT - start - 1;
                }
                delayed.buf[start..start + n].copy_from_slice(&msg_bytes[..n]);
                delayed.len = start + n;
            }
            false
        }
    };
    if already_flushed {
        unsafe { mi_out_stderr(msg) };
    }
}

/// Writes the delayed messages to the platform's diagnostic output, and marks
/// all subsequent messages to go directly to stderr while still under lock so
/// concurrent callers cannot drop messages during the transition.
fn mi_out_buf_flush() {
    let mut delayed = DELAYED_OUTPUT.lock();
    if delayed.flushed {
        return;
    }
    let count = delayed.len.min(MI_MAX_DELAY_OUTPUT);
    delayed.buf[count] = 0;
    delayed.flushed = true;
    out_to_stderr.store(true, Ordering::Release);
    if count > 0 {
        unsafe { mi_out_stderr(delayed.buf.as_ptr().cast::<c_char>()) };
    }
}

unsafe fn mi_out_stderr(msg: *const c_char) {
    if !msg.is_null() {
        let bytes = unsafe { CStr::from_ptr(msg) }.to_bytes();
        if !bytes.is_empty() {
            pal::write_stderr(bytes);
        }
    }
}

unsafe fn mi_out(msg: *const c_char) {
    if out_to_stderr.load(Ordering::Acquire) {
        unsafe { mi_out_stderr(msg) };
    } else {
        unsafe { mi_out_buf(msg) };
    }
}

#[inline(never)]
fn mi_recurse_enter_prim() -> bool {
    if !pal::tls_get::<{ ThreadSlot::RECURSE }>().is_null() {
        return false;
    }
    pal::tls_set::<{ ThreadSlot::RECURSE }>(ptr::without_provenance_mut(1));
    true
}

#[inline]
fn mi_recurse_enter() -> bool {
    // A lazy cold slot is created on first use, which is too early while the
    // process is still loading.
    if pal::TLS_LAZY_COLD_SLOTS && _mi_preloading() {
        return false;
    }
    mi_recurse_enter_prim()
}

#[inline(never)]
fn mi_recurse_exit_prim() {
    pal::tls_set::<{ ThreadSlot::RECURSE }>(ptr::null_mut());
}

#[inline]
fn mi_recurse_exit() {
    if pal::TLS_LAZY_COLD_SLOTS && _mi_preloading() {
        return;
    }
    mi_recurse_exit_prim();
}

/// Writes `prefix`, if any, and `message` as one diagnostic message.
///
/// # Safety
/// `prefix` must be null or a nul-terminated string, and `message` a
/// nul-terminated string.
#[inline(never)]
pub(crate) unsafe fn _mi_fputs(prefix: *const c_char, message: *const c_char) {
    if !mi_recurse_enter() {
        return;
    }
    unsafe {
        if !prefix.is_null() {
            mi_out(prefix);
        }
        mi_out(message);
    }
    mi_recurse_exit();
}

fn _mi_fprintf(args: fmt::Arguments<'_>) {
    let mut text = [0 as c_char; 1024];
    mi_vsnprintf_args(&mut text, args);
    // SAFETY: `mi_vsnprintf_args` nul-terminated `text`.
    unsafe { _mi_fputs(ptr::null(), text.as_ptr()) };
}

fn mi_vfprintf(prefix: *const c_char, args: fmt::Arguments<'_>) {
    let mut text = [0 as c_char; 1024];
    if !mi_recurse_enter() {
        return;
    }
    mi_vsnprintf_args(&mut text, args);
    mi_recurse_exit();
    // SAFETY: `mi_vsnprintf_args` nul-terminated `text`.
    unsafe { _mi_fputs(prefix, text.as_ptr()) };
}

/// Calls `f` with `prefix`, extended by the thread id when not on the main thread.
fn with_thread_prefix(prefix: &CStr, f: impl FnOnce(*const c_char)) {
    if !_mi_is_main_thread()
        && let Ok(prefix_str) = prefix.to_str()
        && prefix_str.len() <= 32
    {
        let mut tprefix = [0 as c_char; 64];
        mi_vsnprintf_args(
            &mut tprefix,
            format_args!("{prefix_str}thread 0x{:x}: ", _mi_thread_id() as usize),
        );
        f(tprefix.as_ptr());
        return;
    }
    f(prefix.as_ptr());
}

fn mi_vfprintf_thread(prefix: &CStr, args: fmt::Arguments<'_>) {
    with_thread_prefix(prefix, |prefix| mi_vfprintf(prefix, args));
}

#[inline(never)]
pub(crate) fn _mi_verbose_message(args: fmt::Arguments<'_>) {
    if !option_is_enabled(mi_option_t::mi_option_verbose) {
        return;
    }
    mi_vfprintf(c"mimalloc: ".as_ptr(), args);
}

/// Error/warning throttle: always show when verbose, otherwise only when
/// `show_errors` is enabled and `count` has not exceeded `max_count`.
fn mi_should_show(max_count: &AtomicIsize, count: &AtomicUsize) -> bool {
    if option_is_enabled(mi_option_t::mi_option_verbose) {
        return true;
    }
    if !option_is_enabled(mi_option_t::mi_option_show_errors) {
        return false;
    }
    let max_count = max_count.load(Ordering::Acquire);
    let count = count.fetch_add(1, Ordering::AcqRel);
    !(max_count >= 0 && (count as isize) > max_count)
}

fn mi_show_error_message(args: fmt::Arguments<'_>) {
    if !mi_should_show(&mi_max_error_count, &error_count) {
        return;
    }
    mi_vfprintf_thread(c"mimalloc: error: ", args);
}

#[inline(never)]
pub(crate) fn _mi_warning_message_fmt(args: fmt::Arguments<'_>) {
    if !mi_should_show(&mi_max_warning_count, &warning_count) {
        return;
    }
    mi_vfprintf_thread(c"mimalloc: warning: ", args);
}

#[inline(never)]
pub(crate) fn _mi_error_message_fmt(err: Errno, args: fmt::Arguments<'_>) {
    mi_show_error_message(args);
    mi_error_default(err);
}

pub(super) fn mi_error_default(err: Errno) {
    if err == Errno::EFAULT && (MI_DEBUG > 0 || cfg!(feature = "secure")) {
        pal::abort();
    }
}

pub(super) fn mi_options_print() {
    let vermajor = MI_MALLOC_VERSION / 10000;
    let verminor = (MI_MALLOC_VERSION % 10000) / 100;
    let verpatch = MI_MALLOC_VERSION % 100;
    _mi_fprintf(
        format_args!("v{vermajor}.{verminor}.{verpatch} (Rust translation)\n"),
    );

    for i in 0..storage::option_count() {
        let option = storage::option_at(i);
        let value = option_get(option);
        let desc = storage::option_descriptor(i);
        // SAFETY: option names are static ASCII strings from the translated option table.
        let name = unsafe { core::str::from_utf8_unchecked(CStr::from_ptr(desc.name).to_bytes()) };
        _mi_fprintf(
            format_args!(
                "option '{name}': {value} {}\n",
                if storage::option_uses_kib(option) {
                    "KiB"
                } else {
                    ""
                }
            ),
        );
    }

    _mi_fprintf(
        format_args!(
            "debug level : {}\n",
            if cfg!(debug_assertions) { 2 } else { 0 }
        ),
    );
    _mi_fprintf(format_args!(
        "secure level: {}\n",
        crate::internal::MI_SECURE
    ));
    _mi_fprintf(format_args!(
        "mem tracking: {}\n",
        crate::internal::MI_TRACK_ENABLED != 0
    ));
    if option_get(mi_option_t::mi_option_guarded_sample_rate) != 0 {
        _mi_fprintf(format_args!("guarded build: enabled\n"));
    } else {
        _mi_fprintf(format_args!("guarded build: disabled\n"));
    }
}

/// # Safety
///
/// `assertion`, `fname`, and `func`, when non-null, must point to valid
/// nul-terminated C strings. This function aborts and does not return.
#[cold]
pub(super) unsafe fn mi_assert_fail(
    assertion: *const c_char,
    fname: *const c_char,
    line: u32,
    func: *const c_char,
) -> ! {
    let assertion = if assertion.is_null() {
        ""
    } else {
        unsafe { CStr::from_ptr(assertion).to_str().unwrap_or("") }
    };
    let fname = if fname.is_null() {
        ""
    } else {
        unsafe { CStr::from_ptr(fname).to_str().unwrap_or("") }
    };
    let func = if func.is_null() {
        ""
    } else {
        unsafe { CStr::from_ptr(func).to_str().unwrap_or("") }
    };
    // Write the failure straight to the platform's diagnostic output first:
    // the registered output path below may itself be what is broken.
    let mut buf = [0 as c_char; 512];
    let written = mi_vsnprintf_args(
        &mut buf,
        format_args!(
            "mimalloc PANIC or ASSERT FAILED: at {}:{}, {}\n  assertion: {}\n",
            fname, line, func, assertion
        ),
    ) as usize;
    // SAFETY: `mi_vsnprintf_args` wrote `written` initialized bytes into `buf`.
    let bytes = unsafe { core::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), written) };
    pal::write_stderr(bytes);
    _mi_fprintf(
        format_args!(
            "mimalloc: assertion failed: at \"{}\":{}, {}\n  assertion: \"{}\"\n",
            fname, line, func, assertion
        ),
    );
    pal::abort();
}

pub(super) fn configure_error_limits(max_errors: c_long, max_warnings: c_long) {
    mi_max_error_count.store(max_errors as isize, Ordering::Release);
    mi_max_warning_count.store(max_warnings as isize, Ordering::Release);
    error_count.store(0, Ordering::Release);
    warning_count.store(0, Ordering::Release);
}

pub(super) fn add_stderr_output() {
    if out_to_stderr.load(Ordering::Acquire) {
        return;
    }
    mi_out_buf_flush();
}
