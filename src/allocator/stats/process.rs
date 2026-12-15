//! Process timing and operating-system information collection.

use core::ptr;
use core::sync::atomic::{AtomicI64, Ordering};

use crate::allocator::init::current_subproc;
use crate::pal::{self, ProcessInfo};

const CLOCK_UNINIT: i64 = i64::MIN;

static CLOCK_DIFF: AtomicI64 = AtomicI64::new(CLOCK_UNINIT);
static PROCESS_START: AtomicI64 = AtomicI64::new(CLOCK_UNINIT);

fn clock_start() -> i64 {
    if CLOCK_DIFF.load(Ordering::Relaxed) == CLOCK_UNINIT {
        let t0 = pal::clock_now();
        let diff = pal::clock_now().saturating_sub(t0);
        let _ =
            CLOCK_DIFF.compare_exchange(CLOCK_UNINIT, diff, Ordering::Relaxed, Ordering::Relaxed);
    }
    pal::clock_now()
}

pub(crate) fn stats_init() {
    if PROCESS_START.load(Ordering::Relaxed) == CLOCK_UNINIT {
        let start = clock_start();
        let _ = PROCESS_START.compare_exchange(
            CLOCK_UNINIT,
            start,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }
}

fn clock_end(start: i64) -> i64 {
    if start == CLOCK_UNINIT {
        return 0;
    }
    let diff = match CLOCK_DIFF.load(Ordering::Relaxed) {
        CLOCK_UNINIT => 0,
        d => d,
    };
    pal::clock_now().saturating_sub(start).saturating_sub(diff)
}

pub(super) fn process_info() -> ProcessInfo {
    let mut pinfo = ProcessInfo {
        elapsed: clock_end(PROCESS_START.load(Ordering::Relaxed)),
        ..Default::default()
    };
    let subproc = current_subproc();
    if !subproc.is_null() {
        // SAFETY: `subproc` is the live process-main subprocess; `AtomicStats` supports
        // concurrent relaxed reads.
        let committed = unsafe { &*ptr::addr_of!((*subproc).stats.committed) };
        pinfo.current_commit = committed.current().max(0) as usize;
        pinfo.peak_commit = committed.peak().max(0) as usize;
    }
    pinfo.current_rss = pinfo.current_commit;
    pinfo.peak_rss = pinfo.peak_commit;
    pal::process_info(&mut pinfo);
    pinfo
}
