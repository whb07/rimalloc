//! Bounded text statistics rendering.

use core::ffi::{CStr, c_char};
use core::{fmt, ptr, str};

use crate::allocator::options::_mi_fputs;
use crate::allocator::page::{MI_LARGE_MAX_OBJ_SIZE, MI_MEDIUM_MAX_OBJ_SIZE, MI_SMALL_MAX_OBJ_SIZE};
use crate::internal::cstr;
use crate::os::_mi_os_numa_node_count;

use super::counters::{mi_stats_get_bin_size_typed, stats_bin_iter};
use super::process::process_info;
use super::{mi_stat_count_t, mi_stat_counter_t, mi_stats_t};

/// Collects the statistics text and hands it to the diagnostic output a line
/// at a time.
struct LineOut {
    buf: [c_char; 256],
    used: usize,
}

impl LineOut {
    fn flush(&mut self) {
        self.buf[self.used] = 0;
        // SAFETY: the buffer was just nul-terminated within its bounds.
        unsafe { _mi_fputs(ptr::null(), self.buf.as_ptr()) };
        self.used = 0;
    }

    fn print(&mut self, args: fmt::Arguments<'_>) {
        let _ = fmt::write(self, args);
    }
}

impl fmt::Write for LineOut {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for &byte in text.as_bytes() {
            if self.used >= self.buf.len() - 1 {
                self.flush();
            }
            self.buf[self.used] = byte as c_char;
            self.used += 1;
            if byte == b'\n' {
                self.flush();
            }
        }
        Ok(())
    }
}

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
    out: &mut LineOut,
    fmt: *const c_char,
) {
    let mut buf = [0 as c_char; 32];
    format_amount(&mut buf, n, unit);
    let rendered = c_char_buffer_str(&buf);
    if fmt.is_null() {
        out.print(format_args!("{rendered:>12}"));
        return;
    }
    let fmt_bytes = unsafe { CStr::from_ptr(fmt) }.to_bytes();
    if fmt_bytes == b"%s" {
        out.print(format_args!("{rendered}"));
    } else {
        out.print(format_args!("{rendered:>12}"));
    }
}

fn mi_print_amount(n: i64, unit: i64, out: &mut LineOut) {
    mi_printf_amount(n, unit, out, ptr::null());
}

fn mi_print_count(n: i64, unit: i64, out: &mut LineOut) {
    if unit == 1 {
        out.print(format_args!("{:>12}", " "));
    } else {
        mi_print_amount(n, 0, out);
    }
}

fn mi_stat_print_ex(
    stat: &mi_stat_count_t,
    msg: &str,
    unit: i64,
    out: &mut LineOut,
    notok: Option<&str>,
) {
    out.print(format_args!("  {msg:<10}:"));
    if unit != 0 {
        if unit > 0 {
            mi_print_amount(stat.peak, unit, out);
            mi_print_amount(stat.total, unit, out);
            mi_print_amount(stat.current, unit, out);
            mi_print_amount(unit, 1, out);
            mi_print_count(stat.total, unit, out);
        } else {
            mi_print_amount(stat.peak, -1, out);
            mi_print_amount(stat.total, -1, out);
            mi_print_amount(stat.current, -1, out);
            if unit == -1 {
                out.print(format_args!("{:>24}", ""));
            } else {
                mi_print_amount(-unit, 1, out);
                mi_print_count(stat.total / -unit, 0, out);
            }
        }
        if stat.current != 0 {
            out.print(format_args!("  {}\n", notok.unwrap_or("not all freed")),
            );
        } else {
            out.print(format_args!("  ok\n"));
        }
    } else {
        mi_print_amount(stat.peak, 0, out);
        mi_print_amount(stat.total, 0, out);
        mi_print_amount(stat.current, 0, out);
        out.print(format_args!("\n"));
    }
}

fn mi_stat_print(
    stat: &mi_stat_count_t,
    msg: &str,
    unit: i64,
    out: &mut LineOut,
) {
    mi_stat_print_ex(stat, msg, unit, out, None);
}

fn mi_stat_total_print(
    stat: &mi_stat_count_t,
    msg: &str,
    unit: i64,
    out: &mut LineOut,
) {
    out.print(format_args!("  {msg:<10}:"));
    out.print(format_args!("{:>12}", " "));
    mi_print_amount(stat.total, unit, out);
    out.print(format_args!("\n"));
}

fn mi_stat_counter_print(
    stat: &mi_stat_counter_t,
    msg: &str,
    out: &mut LineOut,
) {
    out.print(format_args!("  {msg:<10}:"));
    mi_print_amount(stat.total, 0, out);
    out.print(format_args!("\n"));
}

fn mi_stat_counter_print_size(
    stat: &mi_stat_counter_t,
    msg: &str,
    out: &mut LineOut,
) {
    out.print(format_args!("  {msg:<10}:"));
    mi_print_amount(stat.total, 1, out);
    out.print(format_args!("\n"));
}

fn mi_stat_average_print(
    count: i64,
    total: i64,
    msg: &str,
    out: &mut LineOut,
) {
    let avg_tens = if count == 0 { 0 } else { total * 10 / count };
    let avg_whole = avg_tens / 10;
    let avg_frac1 = avg_tens % 10;
    out.print(format_args!("  {msg:<10}: {avg_whole:>5}.{avg_frac1} avg\n"),
    );
}

fn mi_print_header(name: &str, out: &mut LineOut) {
    out.print(format_args!(
            " {name:<11} {:>11} {:>11} {:>11} {:>11} {:>11}\n",
            "peak   ", "total   ", "current   ", "block   ", "total#   "
        ),
    );
}

fn mi_stats_print_bins(
    bins: &[mi_stat_count_t],
    out: &mut LineOut,
) -> bool {
    let mut found = false;
    for bin in stats_bin_iter() {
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
            mi_stat_print(stat, c_char_buffer_str(&label), unit as i64, out);
        }
    }
    if found {
        out.print(format_args!("\n"));
    }
    found
}

pub(super) fn _mi_stats_print(stats: &mi_stats_t) {
    let out = &mut LineOut {
        buf: [0; 256],
        used: 0,
    };

    out.print(format_args!("subproc 0\n"));

    if stats.malloc_normal.total + stats.malloc_huge.total != 0 {
        mi_print_header("blocks", out);
        mi_stats_print_bins(&stats.malloc_bins, out);
        mi_stat_print(
            &stats.malloc_normal,
            "binned",
            if stats.malloc_normal_count.total == 0 {
                -1
            } else {
                1
            },
            out,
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
        );
        let mut total = mi_stat_count_t {
            current: stats.malloc_normal.current + stats.malloc_huge.current,
            total: stats.malloc_normal.total + stats.malloc_huge.total,
            peak: stats.malloc_normal.peak,
        };
        total.peak = total
            .peak
            .max(stats.malloc_normal.current + stats.malloc_huge.peak);
        mi_stat_print_ex(&total, "total", 1, out, Some(""));
        mi_stat_total_print(&stats.malloc_requested, "malloc req", 1, out);
        out.print(format_args!("\n"));
    }

    if stats.pages.total != 0 {
        mi_print_header("pages", out);
        mi_stat_print_ex(&stats.page_committed, "touched", 1, out, Some(""));
        mi_stat_print(&stats.pages, "pages", 0, out);
        mi_stat_print(&stats.pages_abandoned, "abandoned", 0, out);
        mi_stat_counter_print(&stats.pages_reclaim_on_alloc, "reclaima", out);
        mi_stat_counter_print(&stats.pages_reclaim_on_free, "reclaimf", out);
        mi_stat_counter_print(&stats.pages_reabandon_full, "reabandon", out);
        mi_stat_counter_print(&stats.pages_extended, "extended", out);
        mi_stat_counter_print(&stats.pages_retire, "retire", out);
        mi_stat_average_print(
            stats.page_searches_count.total,
            stats.page_searches.total,
            "searches",
            out,
        );
        out.print(format_args!("\n"));
    }

    if stats.arena_count.total > 0 {
        mi_print_header("arenas", out);
        mi_stat_print_ex(&stats.reserved, "reserved", 1, out, Some(""));
        mi_stat_print_ex(&stats.committed, "committed", 1, out, Some(""));
        mi_stat_counter_print_size(&stats.reset, "reset", out);
        mi_stat_counter_print_size(&stats.purged, "purged", out);
        mi_stat_counter_print(&stats.arena_count, "arenas", out);
        mi_stat_counter_print(&stats.mmap_calls, "mmaps", out);
        mi_stat_counter_print(&stats.commit_calls, "commits", out);
        mi_stat_counter_print(&stats.reset_calls, "resets", out);
        mi_stat_counter_print(&stats.purge_calls, "purges", out);
        mi_stat_counter_print(&stats.malloc_guarded_count, "guarded", out);
        mi_stat_print_ex(&stats.theaps, "theaps", 0, out, Some(""));
        mi_stat_print_ex(&stats.heaps, "heaps", 0, out, Some(""));
        mi_stat_counter_print(&stats.heaps_delete_wait, "heap waits", out);
        out.print(format_args!("\n"));

        mi_print_header("process", out);
        mi_stat_print_ex(&stats.threads, "threads", 0, out, Some(""));
        out.print(format_args!("  {:<10}: {:>5}\n", "numa nodes", _mi_os_numa_node_count()),
        );
        mi_process_info_print_out(out);
    }
    out.print(format_args!("\n"));
}

fn mi_process_info_print_out(out: &mut LineOut) {
    let info = process_info();
    out.print(format_args!(
            "  {:<10}: {:>5}.{:03} s\n",
            "elapsed",
            info.elapsed_msecs / 1000,
            info.elapsed_msecs % 1000
        ),
    );
    out.print(format_args!(
            "  {:<10}: user: {}.{:03} s, system: {}.{:03} s, faults: {}, peak rss: ",
            "process",
            info.user_msecs / 1000,
            info.user_msecs % 1000,
            info.system_msecs / 1000,
            info.system_msecs % 1000,
            info.page_faults
        ),
    );
    mi_printf_amount(info.peak_rss as i64, 1, out, c"%s".as_ptr());
    if info.peak_commit > 0 {
        out.print(format_args!(", peak commit: "));
        mi_printf_amount(info.peak_commit as i64, 1, out, c"%s".as_ptr());
    }
    out.print(format_args!("\n"));
}
