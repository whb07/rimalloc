//! Process timing and operating-system information collection.

use crate::pal;

#[inline]
pub(crate) fn _mi_clock_now() -> i64 {
    pal::clock_now()
}

#[cfg(mi_os_process)]
mod hosted {
    use core::ptr;
    use core::sync::atomic::{AtomicI64, Ordering};

    use crate::allocator::init::_mi_subproc;
    use crate::pal::{self, ProcessInfo};

    use super::_mi_clock_now;

    const CLOCK_UNINIT: i64 = i64::MIN;

    static CLOCK_DIFF: AtomicI64 = AtomicI64::new(CLOCK_UNINIT);
    static PROCESS_START: AtomicI64 = AtomicI64::new(CLOCK_UNINIT);

    fn clock_start() -> i64 {
        if CLOCK_DIFF.load(Ordering::Relaxed) == CLOCK_UNINIT {
            let t0 = _mi_clock_now();
            let diff = _mi_clock_now().saturating_sub(t0);
            let _ = CLOCK_DIFF.compare_exchange(
                CLOCK_UNINIT,
                diff,
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
        }
        _mi_clock_now()
    }

    pub(crate) fn _mi_stats_init() {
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
        _mi_clock_now().saturating_sub(start).saturating_sub(diff)
    }

    pub(in crate::allocator::stats) fn process_info() -> ProcessInfo {
        let mut pinfo = ProcessInfo {
            elapsed: clock_end(PROCESS_START.load(Ordering::Relaxed)),
            ..Default::default()
        };
        let subproc = _mi_subproc();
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
}

#[cfg(mi_os_process)]
pub(crate) use hosted::_mi_stats_init;
#[cfg(mi_os_process)]
pub(super) use hosted::process_info;
