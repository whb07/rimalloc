//! Process timing and operating-system information collection.

use core::sync::atomic::{AtomicI64, Ordering};

use crate::prim::_mi_prim_clock_now;

static CLOCK_DIFF: AtomicI64 = AtomicI64::new(0);
static PROCESS_START: AtomicI64 = AtomicI64::new(0);

#[inline(never)]
pub(crate) extern "C" fn _mi_clock_now() -> i64 {
    _mi_prim_clock_now()
}

#[inline(never)]
fn _mi_clock_start() -> i64 {
    let current = CLOCK_DIFF.load(Ordering::Relaxed);
    if current == 0 {
        let t0 = _mi_clock_now();
        let diff = _mi_clock_now() - t0;
        let _ = CLOCK_DIFF.compare_exchange(0, diff, Ordering::Relaxed, Ordering::Relaxed);
    }
    _mi_clock_now()
}

#[inline(never)]
pub(crate) extern "C" fn _mi_stats_init() {
    if PROCESS_START.load(Ordering::Relaxed) == 0 {
        let start = _mi_clock_start();
        let _ = PROCESS_START.compare_exchange(0, start, Ordering::Relaxed, Ordering::Relaxed);
    }
}

#[cfg(all(not(mi_pal = "hooks"), not(miri)))]
mod hosted {
    use core::sync::atomic::Ordering;

    use crate::allocator::init::_mi_subproc;
    use crate::prim::_mi_prim_process_info;
    use crate::types::mi_process_info_t;

    use super::super::MiSubprocStatsPrefix;
    use super::{CLOCK_DIFF, PROCESS_START, _mi_clock_now};

    pub(in crate::allocator::stats) struct ProcessInfo {
        pub elapsed_msecs: usize,
        pub user_msecs: usize,
        pub system_msecs: usize,
        pub peak_rss: usize,
        pub peak_commit: usize,
        pub page_faults: usize,
    }

    #[inline(never)]
    fn clock_end(start: i64) -> i64 {
        _mi_clock_now() - start - CLOCK_DIFF.load(Ordering::Relaxed)
    }

    fn clamp_msecs_to_size(value: i64) -> usize {
        if value <= 0 {
            0
        } else {
            value.min(isize::MAX as i64) as usize
        }
    }

    pub(in crate::allocator::stats) fn process_info() -> ProcessInfo {
        let mut pinfo = mi_process_info_t {
            elapsed: clock_end(PROCESS_START.load(Ordering::Relaxed)),
            ..Default::default()
        };
        let subproc = _mi_subproc().cast::<MiSubprocStatsPrefix>();
        if !subproc.is_null() {
            // SAFETY: `subproc` is the live process-main subproc prefix whose
            // `stats.committed` fields are updated atomically across threads.
            let current = unsafe {
                crate::atomic::mi_atomic_loadi64_relaxed(core::ptr::addr_of!(
                    (*subproc).stats.committed.current
                ))
            };
            let peak = unsafe {
                crate::atomic::mi_atomic_loadi64_relaxed(core::ptr::addr_of!(
                    (*subproc).stats.committed.peak
                ))
            };
            pinfo.current_commit = current.max(0) as usize;
            pinfo.peak_commit = peak.max(0) as usize;
        }
        pinfo.current_rss = pinfo.current_commit;
        pinfo.peak_rss = pinfo.peak_commit;
        unsafe {
            _mi_prim_process_info(&mut pinfo);
        }
        ProcessInfo {
            elapsed_msecs: clamp_msecs_to_size(pinfo.elapsed),
            user_msecs: clamp_msecs_to_size(pinfo.utime),
            system_msecs: clamp_msecs_to_size(pinfo.stime),
            peak_rss: pinfo.peak_rss,
            peak_commit: pinfo.peak_commit,
            page_faults: pinfo.page_faults,
        }
    }
}

#[cfg(all(not(mi_pal = "hooks"), not(miri)))]
pub(super) use hosted::process_info;
