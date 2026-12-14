//! Bounded text statistics rendering.

use core::{fmt, str};

use crate::allocator::options::_mi_fputs;
use crate::allocator::os::_mi_os_numa_node_count;
use crate::allocator::page::{MI_LARGE_MAX_OBJ_SIZE, MI_MEDIUM_MAX_OBJ_SIZE, MI_SMALL_MAX_OBJ_SIZE};
use crate::internal::stack_str::StackStr;

use super::counters::{stats_bin_iter, stats_get_bin_size_typed};
use super::process::process_info;
use super::{LocalStats, StatCount, StatCounter};

/// Collects the statistics text and hands it to the diagnostic output a line
/// at a time.
struct LineOut {
    buf: [u8; 256],
    used: usize,
}

impl LineOut {
    fn flush(&mut self) {
        if let Ok(line) = str::from_utf8(&self.buf[..self.used]) {
            _mi_fputs(None, line);
        }
        self.used = 0;
    }

    fn print(&mut self, args: fmt::Arguments<'_>) {
        let _ = fmt::write(self, args);
    }
}

impl fmt::Write for LineOut {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for &byte in text.as_bytes() {
            if self.used >= self.buf.len() {
                self.flush();
            }
            self.buf[self.used] = byte;
            self.used += 1;
            if byte == b'\n' {
                self.flush();
            }
        }
        Ok(())
    }
}

/// How an amount value is scaled and formatted.
#[derive(Clone, Copy)]
enum AmountScale {
    /// Dimensionless count (base 1000: K/M/G, blank small unit suffix).
    Count,
    /// Byte total scaled by `factor` (base 1024: B/KiB/MiB/GiB).
    Bytes(i64),
    /// Byte total with no "B" suffix for sub-KiB values (base 1024).
    BytesNoSuffix,
}

/// How a full [`StatCount`] row (peak/total/current/block/total#/status) is rendered.
#[derive(Clone, Copy)]
enum StatUnit {
    /// Plain dimensionless count (omits block/total#/status columns).
    Count,
    /// Byte counter with blank block/total# columns and status column.
    Bytes,
    /// Byte counter without a "B" suffix on sub-KiB values and blank block/total# columns.
    BytesNoSuffix,
    /// Block counter where each block is `block_size` bytes (prints block & total# columns).
    Blocks(i64),
}

fn format_amount(mut n: i64, scale: AmountScale) -> StackStr<32> {
    let (suffix, base) = match scale {
        AmountScale::Count => (" ", 1000),
        AmountScale::Bytes(factor) => {
            n = n.saturating_mul(factor);
            ("B", 1024)
        }
        AmountScale::BytesNoSuffix => (" ", 1024),
    };

    let pos = if n < 0 { n.saturating_neg() } else { n };
    if pos < base {
        if n != 1 || suffix != "B" {
            let amount_suffix = if n == 0 { "" } else { suffix };
            StackStr::format(format_args!("{n}   {amount_suffix:<3}"))
        } else {
            StackStr::new()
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
        StackStr::format(format_args!("{whole}.{frac1} {unitdesc:<3}"))
    }
}

fn print_amount(n: i64, scale: AmountScale, out: &mut LineOut, padded: bool) {
    let rendered = format_amount(n, scale);
    let rendered = rendered.as_str();
    if padded {
        out.print(format_args!("{rendered:>12}"));
    } else {
        out.print(format_args!("{rendered}"));
    }
}

fn stat_print_ex(
    stat: &StatCount,
    msg: &str,
    unit: StatUnit,
    out: &mut LineOut,
    notok: Option<&str>,
) {
    out.print(format_args!("  {msg:<10}:"));
    match unit {
        StatUnit::Count => {
            print_amount(stat.peak, AmountScale::Count, out, true);
            print_amount(stat.total, AmountScale::Count, out, true);
            print_amount(stat.current, AmountScale::Count, out, true);
            out.print(format_args!("\n"));
        }
        StatUnit::Bytes | StatUnit::BytesNoSuffix | StatUnit::Blocks(_) => {
            match unit {
                StatUnit::Bytes => {
                    print_amount(stat.peak, AmountScale::Bytes(1), out, true);
                    print_amount(stat.total, AmountScale::Bytes(1), out, true);
                    print_amount(stat.current, AmountScale::Bytes(1), out, true);
                    out.print(format_args!("{:>24}", ""));
                }
                StatUnit::BytesNoSuffix => {
                    print_amount(stat.peak, AmountScale::BytesNoSuffix, out, true);
                    print_amount(stat.total, AmountScale::BytesNoSuffix, out, true);
                    print_amount(stat.current, AmountScale::BytesNoSuffix, out, true);
                    out.print(format_args!("{:>24}", ""));
                }
                StatUnit::Blocks(block_size) => {
                    let scale = AmountScale::Bytes(block_size);
                    print_amount(stat.peak, scale, out, true);
                    print_amount(stat.total, scale, out, true);
                    print_amount(stat.current, scale, out, true);
                    print_amount(block_size, AmountScale::Bytes(1), out, true);
                    if block_size == 1 {
                        out.print(format_args!("{:>12}", " "));
                    } else {
                        print_amount(stat.total, AmountScale::Count, out, true);
                    }
                }
                StatUnit::Count => unreachable!(),
            }
            if stat.current != 0 {
                out.print(format_args!("  {}\n", notok.unwrap_or("not all freed")));
            } else {
                out.print(format_args!("  ok\n"));
            }
        }
    }
}

fn stat_print(stat: &StatCount, msg: &str, unit: StatUnit, out: &mut LineOut) {
    stat_print_ex(stat, msg, unit, out, None);
}

fn stat_total_print(stat: &StatCount, msg: &str, scale: AmountScale, out: &mut LineOut) {
    out.print(format_args!("  {msg:<10}:"));
    out.print(format_args!("{:>12}", " "));
    print_amount(stat.total, scale, out, true);
    out.print(format_args!("\n"));
}

fn stat_counter_print(stat: &StatCounter, msg: &str, out: &mut LineOut) {
    out.print(format_args!("  {msg:<10}:"));
    print_amount(stat.total, AmountScale::Count, out, true);
    out.print(format_args!("\n"));
}

fn stat_counter_print_size(stat: &StatCounter, msg: &str, out: &mut LineOut) {
    out.print(format_args!("  {msg:<10}:"));
    print_amount(stat.total, AmountScale::Bytes(1), out, true);
    out.print(format_args!("\n"));
}

fn stat_average_print(count: i64, total: i64, msg: &str, out: &mut LineOut) {
    let avg_tens = if count == 0 { 0 } else { total * 10 / count };
    let avg_whole = avg_tens / 10;
    let avg_frac1 = avg_tens % 10;
    out.print(format_args!("  {msg:<10}: {avg_whole:>5}.{avg_frac1} avg\n"));
}

fn print_header(name: &str, out: &mut LineOut) {
    out.print(format_args!(
        " {name:<11} {:>11} {:>11} {:>11} {:>11} {:>11}\n",
        "peak   ", "total   ", "current   ", "block   ", "total#   "
    ));
}

fn stats_print_bins(bins: &[StatCount], out: &mut LineOut) -> bool {
    let mut found = false;
    for bin in stats_bin_iter() {
        let stat = &bins[bin.as_usize()];
        if stat.total > 0 {
            found = true;
            let unit = stats_get_bin_size_typed(bin);
            let pagekind = if unit <= MI_SMALL_MAX_OBJ_SIZE {
                "S"
            } else if unit <= MI_MEDIUM_MAX_OBJ_SIZE {
                "M"
            } else if unit <= MI_LARGE_MAX_OBJ_SIZE {
                "L"
            } else {
                "H"
            };
            let label =
                StackStr::<64>::format(format_args!("bin{pagekind:>2}  {:>3}", bin.as_usize()));
            stat_print(stat, label.as_str(), StatUnit::Blocks(unit as i64), out);
        }
    }
    if found {
        out.print(format_args!("\n"));
    }
    found
}

pub(super) fn stats_print(stats: &LocalStats) {
    let out = &mut LineOut {
        buf: [0; 256],
        used: 0,
    };

    out.print(format_args!("subproc 0\n"));

    if stats.malloc_normal.total + stats.malloc_huge.total != 0 {
        print_header("blocks", out);
        stats_print_bins(&stats.malloc_bins, out);
        stat_print(
            &stats.malloc_normal,
            "binned",
            if stats.malloc_normal_count.total == 0 {
                StatUnit::BytesNoSuffix
            } else {
                StatUnit::Bytes
            },
            out,
        );
        stat_print(
            &stats.malloc_huge,
            "huge",
            if stats.malloc_huge_count.total == 0 {
                StatUnit::BytesNoSuffix
            } else {
                StatUnit::Bytes
            },
            out,
        );
        let mut total = StatCount {
            current: stats.malloc_normal.current + stats.malloc_huge.current,
            total: stats.malloc_normal.total + stats.malloc_huge.total,
            peak: stats.malloc_normal.peak,
        };
        total.peak = total
            .peak
            .max(stats.malloc_normal.current + stats.malloc_huge.peak);
        stat_print_ex(&total, "total", StatUnit::Bytes, out, Some(""));
        stat_total_print(
            &stats.malloc_requested,
            "malloc req",
            AmountScale::Bytes(1),
            out,
        );
        out.print(format_args!("\n"));
    }

    if stats.pages.total != 0 {
        print_header("pages", out);
        stat_print_ex(&stats.page_committed, "touched", StatUnit::Bytes, out, Some(""));
        stat_print(&stats.pages, "pages", StatUnit::Count, out);
        stat_print(&stats.pages_abandoned, "abandoned", StatUnit::Count, out);
        stat_counter_print(&stats.pages_reclaim_on_alloc, "reclaima", out);
        stat_counter_print(&stats.pages_reclaim_on_free, "reclaimf", out);
        stat_counter_print(&stats.pages_reabandon_full, "reabandon", out);
        stat_counter_print(&stats.pages_extended, "extended", out);
        stat_counter_print(&stats.pages_retire, "retire", out);
        stat_average_print(
            stats.page_searches_count.total,
            stats.page_searches.total,
            "searches",
            out,
        );
        out.print(format_args!("\n"));
    }

    if stats.arena_count.total > 0 {
        print_header("arenas", out);
        stat_print_ex(&stats.reserved, "reserved", StatUnit::Bytes, out, Some(""));
        stat_print_ex(&stats.committed, "committed", StatUnit::Bytes, out, Some(""));
        stat_counter_print_size(&stats.reset, "reset", out);
        stat_counter_print_size(&stats.purged, "purged", out);
        stat_counter_print(&stats.arena_count, "arenas", out);
        stat_counter_print(&stats.mmap_calls, "mmaps", out);
        stat_counter_print(&stats.commit_calls, "commits", out);
        stat_counter_print(&stats.reset_calls, "resets", out);
        stat_counter_print(&stats.purge_calls, "purges", out);
        stat_counter_print(&stats.malloc_guarded_count, "guarded", out);
        stat_print_ex(&stats.theaps, "theaps", StatUnit::Count, out, Some(""));
        stat_print_ex(&stats.heaps, "heaps", StatUnit::Count, out, Some(""));
        stat_counter_print(&stats.heaps_delete_wait, "heap waits", out);
        out.print(format_args!("\n"));

        print_header("process", out);
        stat_print_ex(&stats.threads, "threads", StatUnit::Count, out, Some(""));
        out.print(format_args!(
            "  {:<10}: {:>5}\n",
            "numa nodes",
            _mi_os_numa_node_count()
        ));
        process_info_print_out(out);
    }
    out.print(format_args!("\n"));
}

fn process_info_print_out(out: &mut LineOut) {
    let info = process_info();
    let elapsed_msecs = info.elapsed_msecs();
    let user_msecs = info.user_msecs();
    let system_msecs = info.system_msecs();
    out.print(format_args!(
        "  {:<10}: {:>5}.{:03} s\n",
        "elapsed",
        elapsed_msecs / 1000,
        elapsed_msecs % 1000
    ));
    out.print(format_args!(
        "  {:<10}: user: {}.{:03} s, system: {}.{:03} s, faults: {}, peak rss: ",
        "process",
        user_msecs / 1000,
        user_msecs % 1000,
        system_msecs / 1000,
        system_msecs % 1000,
        info.page_faults
    ));
    print_amount(info.peak_rss as i64, AmountScale::Bytes(1), out, false);
    if info.peak_commit > 0 {
        out.print(format_args!(", peak commit: "));
        print_amount(info.peak_commit as i64, AmountScale::Bytes(1), out, false);
    }
    out.print(format_args!("\n"));
}
