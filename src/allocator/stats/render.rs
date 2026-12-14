//! Bounded text statistics rendering.

use core::ffi::{CStr, c_char, c_void};
use core::{ptr, str};

use crate::allocator::options::{_mi_fprintf, _mi_fputs};
use crate::allocator::page::{MI_LARGE_MAX_OBJ_SIZE, MI_MEDIUM_MAX_OBJ_SIZE, MI_SMALL_MAX_OBJ_SIZE};
use crate::internal::cstr;
use crate::os::_mi_os_numa_node_count;
use crate::types::{StatsBin, mi_output_fun};

use super::counters::{mi_stats_get_bin_size_typed, mi_stats_snapshot_atomic, stats_bin_iter};
use super::process::{ProcessInfoOutput, mi_process_info_impl};
use super::{MI_BIN_HUGE, mi_stat_count_t, mi_stat_counter_t, mi_stats_t};

#[repr(C)]
struct buffered_s {
    out: Option<mi_output_fun>,
    arg: *mut c_void,
    buf: *mut c_char,
    used: usize,
    count: usize,
}

type buffered_t = buffered_s;

fn c_char_buffer_str(buf: &[c_char]) -> &str {
    // SAFETY: fixed formatting buffers are written only from ASCII format fragments and
    // always NUL-terminated by `mi_vsnprintf_args`; `buf.as_ptr()` is valid for the
    // NUL-terminated read and `CStr::from_ptr` does not retain the pointer.
    unsafe { str::from_utf8_unchecked(CStr::from_ptr(buf.as_ptr()).to_bytes()) }
}

fn format_amount(buf: &mut [c_char; 32], mut n: i64, unit: i64) {
    let suffix = if unit <= 0 { " " } else { "B" };
    let base = if unit == 0 { 1000 } else { 1024 };
    if unit > 0 {
        n = n.saturating_mul(unit);
    }

    let pos = if n < 0 { n.saturating_neg() } else { n };
    if pos < base {
        if n != 1 || suffix != "B" {
            let amount_suffix = if n == 0 { "" } else { suffix };
            cstr::mi_vsnprintf_args(buf, format_args!("{n}   {amount_suffix:<3}"));
        } else {
            buf[0] = 0;
        }
    } else {
        let mut divider = base;
        let mut magnitude = "K";
        if pos >= divider * base {
            divider *= base;
            magnitude = "M";
        }
        if pos >= divider * base {
            divider *= base;
            magnitude = "G";
        }
        let tens = n / (divider / 10);
        let whole = tens / 10;
        let frac1 = (tens % 10).abs();
        let unitdesc = if base == 1024 {
            match magnitude {
                "K" => "KiB",
                "M" => "MiB",
                _ => "GiB",
            }
        } else {
            match magnitude {
                "K" => "K ",
                "M" => "M ",
                _ => "G ",
            }
        };
        cstr::mi_vsnprintf_args(buf, format_args!("{whole}.{frac1} {unitdesc:<3}"));
    }
}

fn mi_printf_amount(
    n: i64,
    unit: i64,
    out: Option<mi_output_fun>,
    arg: *mut c_void,
    fmt: *const c_char,
) {
    let mut buf = [0 as c_char; 32];
    format_amount(&mut buf, n, unit);
    let rendered = c_char_buffer_str(&buf);
    if fmt.is_null() {
        _mi_fprintf(out, arg, format_args!("{rendered:>12}"));
        return;
    }
    let fmt_bytes = unsafe { CStr::from_ptr(fmt) }.to_bytes();
    if fmt_bytes == b"%s" {
        _mi_fprintf(out, arg, format_args!("{rendered}"));
    } else {
        _mi_fprintf(out, arg, format_args!("{rendered:>12}"));
    }
}

fn mi_print_amount(n: i64, unit: i64, out: Option<mi_output_fun>, arg: *mut c_void) {
    mi_printf_amount(n, unit, out, arg, ptr::null());
}

fn mi_print_count(n: i64, unit: i64, out: Option<mi_output_fun>, arg: *mut c_void) {
    if unit == 1 {
        _mi_fprintf(out, arg, format_args!("{:>12}", " "));
    } else {
        mi_print_amount(n, 0, out, arg);
    }
}

fn mi_stat_print_ex(
    stat: &mi_stat_count_t,
    msg: &str,
    unit: i64,
    out: Option<mi_output_fun>,
    arg: *mut c_void,
    notok: Option<&str>,
) {
    _mi_fprintf(out, arg, format_args!("  {msg:<10}:"));
    if unit != 0 {
        if unit > 0 {
            mi_print_amount(stat.peak, unit, out, arg);
            mi_print_amount(stat.total, unit, out, arg);
            mi_print_amount(stat.current, unit, out, arg);
            mi_print_amount(unit, 1, out, arg);
            mi_print_count(stat.total, unit, out, arg);
        } else {
            mi_print_amount(stat.peak, -1, out, arg);
            mi_print_amount(stat.total, -1, out, arg);
            mi_print_amount(stat.current, -1, out, arg);
            if unit == -1 {
                _mi_fprintf(out, arg, format_args!("{:>24}", ""));
            } else {
                mi_print_amount(-unit, 1, out, arg);
                mi_print_count(stat.total / -unit, 0, out, arg);
            }
        }
        if stat.current != 0 {
            _mi_fprintf(
                out,
                arg,
                format_args!("  {}\n", notok.unwrap_or("not all freed")),
            );
        } else {
            _mi_fprintf(out, arg, format_args!("  ok\n"));
        }
    } else {
        mi_print_amount(stat.peak, 0, out, arg);
        mi_print_amount(stat.total, 0, out, arg);
        mi_print_amount(stat.current, 0, out, arg);
        _mi_fprintf(out, arg, format_args!("\n"));
    }
}

fn mi_stat_print(
    stat: &mi_stat_count_t,
    msg: &str,
    unit: i64,
    out: Option<mi_output_fun>,
    arg: *mut c_void,
) {
    mi_stat_print_ex(stat, msg, unit, out, arg, None);
}

fn mi_stat_total_print(
    stat: &mi_stat_count_t,
    msg: &str,
    unit: i64,
    out: Option<mi_output_fun>,
    arg: *mut c_void,
) {
    _mi_fprintf(out, arg, format_args!("  {msg:<10}:"));
    _mi_fprintf(out, arg, format_args!("{:>12}", " "));
    mi_print_amount(stat.total, unit, out, arg);
    _mi_fprintf(out, arg, format_args!("\n"));
}

fn mi_stat_counter_print(
    stat: &mi_stat_counter_t,
    msg: &str,
    out: Option<mi_output_fun>,
    arg: *mut c_void,
) {
    _mi_fprintf(out, arg, format_args!("  {msg:<10}:"));
    mi_print_amount(stat.total, 0, out, arg);
    _mi_fprintf(out, arg, format_args!("\n"));
}

fn mi_stat_counter_print_size(
    stat: &mi_stat_counter_t,
    msg: &str,
    out: Option<mi_output_fun>,
    arg: *mut c_void,
) {
    _mi_fprintf(out, arg, format_args!("  {msg:<10}:"));
    mi_print_amount(stat.total, 1, out, arg);
    _mi_fprintf(out, arg, format_args!("\n"));
}

fn mi_stat_average_print(
    count: i64,
    total: i64,
    msg: &str,
    out: Option<mi_output_fun>,
    arg: *mut c_void,
) {
    let avg_tens = if count == 0 { 0 } else { total * 10 / count };
    let avg_whole = avg_tens / 10;
    let avg_frac1 = avg_tens % 10;
    _mi_fprintf(
        out,
        arg,
        format_args!("  {msg:<10}: {avg_whole:>5}.{avg_frac1} avg\n"),
    );
}

fn mi_print_header(name: &str, out: Option<mi_output_fun>, arg: *mut c_void) {
    _mi_fprintf(
        out,
        arg,
        format_args!(
            " {name:<11} {:>11} {:>11} {:>11} {:>11} {:>11}\n",
            "peak   ", "total   ", "current   ", "block   ", "total#   "
        ),
    );
}

fn mi_stats_print_bins(
    bins: &[mi_stat_count_t],
    max: StatsBin,
    out: Option<mi_output_fun>,
    arg: *mut c_void,
) -> bool {
    let mut found = false;
    for bin in stats_bin_iter().take(max.as_usize() + 1) {
        let stat = &bins[bin.as_usize()];
        if stat.total > 0 {
            found = true;
            let unit = mi_stats_get_bin_size_typed(bin);
            let pagekind = if unit <= MI_SMALL_MAX_OBJ_SIZE {
                "S"
            } else if unit <= MI_MEDIUM_MAX_OBJ_SIZE {
                "M"
            } else if unit <= MI_LARGE_MAX_OBJ_SIZE {
                "L"
            } else {
                "H"
            };
            let mut label = [0 as c_char; 64];
            cstr::mi_vsnprintf_args(
                &mut label,
                format_args!("bin{pagekind:>2}  {:>3}", bin.as_usize()),
            );
            mi_stat_print(stat, c_char_buffer_str(&label), unit as i64, out, arg);
        }
    }
    if found {
        _mi_fprintf(out, arg, format_args!("\n"));
    }
    found
}

fn mi_buffered_flush(buf: &mut buffered_t) {
    if buf.buf.is_null() {
        return;
    }
    unsafe {
        *buf.buf.add(buf.used) = 0;
        _mi_fputs(buf.out, buf.arg, ptr::null(), buf.buf);
    }
    buf.used = 0;
}

/// # Safety
/// A non-null `msg` must point to a readable NUL-terminated string. A non-null `arg` must point to
/// the live, aligned, uniquely writable `buffered_t` created by `_mi_stats_print`, including its
/// writable backing buffer. This C callback must not unwind.
unsafe extern "C" fn mi_buffered_out(msg: *const c_char, arg: *mut c_void) {
    if msg.is_null() || arg.is_null() {
        return;
    }
    unsafe {
        let buf = &mut *(arg as *mut buffered_t);
        let mut src = msg;
        while *src != 0 {
            let c = *src;
            if buf.used >= buf.count {
                mi_buffered_flush(buf);
            }
            *buf.buf.add(buf.used) = c;
            buf.used += 1;
            if c == b'\n' as c_char {
                mi_buffered_flush(buf);
            }
            src = src.add(1);
        }
    }
}

/// # Safety
/// `stats` must be null or point to live, aligned initialized stats. During the snapshot, each
/// source counter must either be exclusively stable or have all concurrent access use the atomic
/// stats protocol. A non-null output callback and `arg0` must remain valid for synchronous
/// invocation and the callback must not unwind.
pub(super) unsafe fn _mi_stats_print(
    name: &str,
    id: usize,
    stats: *const mi_stats_t,
    out0: Option<mi_output_fun>,
    arg0: *mut c_void,
) {
    if stats.is_null() {
        return;
    }
    // SAFETY: the caller keeps the non-null source live and each counter is either exclusively
    // stable or accessed concurrently only through the atomic stats protocol.
    let snapshot = unsafe { mi_stats_snapshot_atomic(stats) };
    let stats = &snapshot;

    let mut buf = [0 as c_char; 256];
    let mut buffer = buffered_t {
        out: out0,
        arg: arg0,
        buf: ptr::null_mut(),
        used: 0,
        count: 255,
    };
    buffer.buf = buf.as_mut_ptr();
    let out: Option<mi_output_fun> = Some(mi_buffered_out as mi_output_fun);
    let arg = (&mut buffer as *mut buffered_t).cast::<c_void>();

    _mi_fprintf(out, arg, format_args!("{name} {id}\n"));

    if stats.malloc_normal.total + stats.malloc_huge.total != 0 {
        mi_print_header("blocks", out, arg);
        mi_stats_print_bins(
            &stats.malloc_bins,
            unsafe { StatsBin::new_unchecked(MI_BIN_HUGE as u16) },
            out,
            arg,
        );
        mi_stat_print(
            &stats.malloc_normal,
            "binned",
            if stats.malloc_normal_count.total == 0 {
                -1
            } else {
                1
            },
            out,
            arg,
        );
        mi_stat_print(
            &stats.malloc_huge,
            "huge",
            if stats.malloc_huge_count.total == 0 {
                -1
            } else {
                1
            },
            out,
            arg,
        );
        let mut total = mi_stat_count_t {
            current: stats.malloc_normal.current + stats.malloc_huge.current,
            total: stats.malloc_normal.total + stats.malloc_huge.total,
            peak: stats.malloc_normal.peak,
        };
        total.peak = total
            .peak
            .max(stats.malloc_normal.current + stats.malloc_huge.peak);
        mi_stat_print_ex(&total, "total", 1, out, arg, Some(""));
        mi_stat_total_print(&stats.malloc_requested, "malloc req", 1, out, arg);
        _mi_fprintf(out, arg, format_args!("\n"));
    }

    if stats.pages.total != 0 {
        mi_print_header("pages", out, arg);
        mi_stat_print_ex(&stats.page_committed, "touched", 1, out, arg, Some(""));
        mi_stat_print(&stats.pages, "pages", 0, out, arg);
        mi_stat_print(&stats.pages_abandoned, "abandoned", 0, out, arg);
        mi_stat_counter_print(&stats.pages_reclaim_on_alloc, "reclaima", out, arg);
        mi_stat_counter_print(&stats.pages_reclaim_on_free, "reclaimf", out, arg);
        mi_stat_counter_print(&stats.pages_reabandon_full, "reabandon", out, arg);
        mi_stat_counter_print(&stats.pages_unabandon_busy_wait, "waits", out, arg);
        mi_stat_counter_print(&stats.pages_extended, "extended", out, arg);
        mi_stat_counter_print(&stats.pages_retire, "retire", out, arg);
        mi_stat_average_print(
            stats.page_searches_count.total,
            stats.page_searches.total,
            "searches",
            out,
            arg,
        );
        _mi_fprintf(out, arg, format_args!("\n"));
    }

    if stats.arena_count.total > 0 {
        mi_print_header("arenas", out, arg);
        mi_stat_print_ex(&stats.reserved, "reserved", 1, out, arg, Some(""));
        mi_stat_print_ex(&stats.committed, "committed", 1, out, arg, Some(""));
        mi_stat_counter_print_size(&stats.reset, "reset", out, arg);
        mi_stat_counter_print_size(&stats.purged, "purged", out, arg);
        mi_stat_counter_print(&stats.arena_count, "arenas", out, arg);
        mi_stat_counter_print(&stats.arena_rollback_count, "rollback", out, arg);
        mi_stat_counter_print(&stats.mmap_calls, "mmaps", out, arg);
        mi_stat_counter_print(&stats.commit_calls, "commits", out, arg);
        mi_stat_counter_print(&stats.reset_calls, "resets", out, arg);
        mi_stat_counter_print(&stats.purge_calls, "purges", out, arg);
        mi_stat_counter_print(&stats.malloc_guarded_count, "guarded", out, arg);
        mi_stat_print_ex(&stats.theaps, "theaps", 0, out, arg, Some(""));
        mi_stat_print_ex(&stats.heaps, "heaps", 0, out, arg, Some(""));
        mi_stat_counter_print(&stats.heaps_delete_wait, "heap waits", out, arg);
        _mi_fprintf(out, arg, format_args!("\n"));

        mi_print_header("process", out, arg);
        mi_stat_print_ex(&stats.threads, "threads", 0, out, arg, Some(""));
        _mi_fprintf(
            out,
            arg,
            format_args!("  {:<10}: {:>5}\n", "numa nodes", _mi_os_numa_node_count()),
        );
        unsafe { mi_process_info_print_out_impl(out, arg) };
    }
    _mi_fprintf(out, arg, format_args!("\n"));
}

#[inline(always)]
/// # Safety
/// A non-null output callback and `arg` must remain valid for synchronous invocation and the
/// callback must not unwind.
pub(super) unsafe fn mi_process_info_print_out_impl(out: Option<mi_output_fun>, arg: *mut c_void) {
    let mut elapsed = 0usize;
    let mut user_time = 0usize;
    let mut sys_time = 0usize;
    let mut current_rss = 0usize;
    let mut peak_rss = 0usize;
    let mut current_commit = 0usize;
    let mut peak_commit = 0usize;
    let mut page_faults = 0usize;
    unsafe {
        mi_process_info_impl(ProcessInfoOutput {
            elapsed_msecs: &mut elapsed,
            user_msecs: &mut user_time,
            system_msecs: &mut sys_time,
            current_rss: &mut current_rss,
            peak_rss: &mut peak_rss,
            current_commit: &mut current_commit,
            peak_commit: &mut peak_commit,
            page_faults: &mut page_faults,
        });
    }
    _mi_fprintf(
        out,
        arg,
        format_args!(
            "  {:<10}: {:>5}.{:03} s\n",
            "elapsed",
            elapsed / 1000,
            elapsed % 1000
        ),
    );
    _mi_fprintf(
        out,
        arg,
        format_args!(
            "  {:<10}: user: {}.{:03} s, system: {}.{:03} s, faults: {}, peak rss: ",
            "process",
            user_time / 1000,
            user_time % 1000,
            sys_time / 1000,
            sys_time % 1000,
            page_faults
        ),
    );
    mi_printf_amount(peak_rss as i64, 1, out, arg, c"%s".as_ptr());
    if peak_commit > 0 {
        _mi_fprintf(out, arg, format_args!(", peak commit: "));
        mi_printf_amount(peak_commit as i64, 1, out, arg, c"%s".as_ptr());
    }
    _mi_fprintf(out, arg, format_args!("\n"));
}
