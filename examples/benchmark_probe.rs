//! Runs one allocator resource scenario and emits one JSON-lines record.

use rimalloc::{Rimalloc, Stats};
use std::alloc::{GlobalAlloc, Layout, System};
use std::env;
use std::fs::OpenOptions;
use std::io::Write;
use std::sync::mpsc;
use std::thread;
use std::time::Instant;

#[derive(Clone, Copy)]
enum ProbeAllocator {
    Rimalloc,
    System,
}

impl ProbeAllocator {
    fn parse(value: &str) -> Self {
        match value {
            "rimalloc_public" | "rimalloc_raw" => Self::Rimalloc,
            "system" => Self::System,
            _ => panic!("unsupported probe allocator: {value}"),
        }
    }

    unsafe fn allocate(self, layout: Layout) -> *mut u8 {
        match self {
            Self::Rimalloc => unsafe { Rimalloc.alloc(layout) },
            Self::System => unsafe { System.alloc(layout) },
        }
    }

    unsafe fn deallocate(self, pointer: *mut u8, layout: Layout) {
        match self {
            Self::Rimalloc => unsafe { Rimalloc.dealloc(pointer, layout) },
            Self::System => unsafe { System.dealloc(pointer, layout) },
        }
    }
}

#[derive(Clone)]
struct ProbeConfig {
    scenario: String,
    allocator_name: String,
    allocator: ProbeAllocator,
    artifact_mode: String,
    features: String,
    size: usize,
    alignment: usize,
    operations: usize,
    threads: usize,
    live_set: usize,
    seed: u64,
}

struct ProbeBatch(Vec<(*mut u8, Layout)>);

// SAFETY: a batch exclusively owns its allocation pointers. Channel transfer
// moves the batch, and only the receiving thread frees the pointers.
unsafe impl Send for ProbeBatch {}

fn value(name: &str, default: &str) -> String {
    env::var(name).unwrap_or_else(|_| default.to_owned())
}

fn number<T: std::str::FromStr>(name: &str, default: &str) -> T {
    value(name, default)
        .parse()
        .unwrap_or_else(|_| panic!("invalid {name}"))
}

fn config() -> ProbeConfig {
    let allocator_name = value("MIMALLOC_PROBE_ALLOCATOR", "rimalloc_public");
    ProbeConfig {
        scenario: value("MIMALLOC_PROBE_SCENARIO", "alloc_free"),
        allocator: ProbeAllocator::parse(&allocator_name),
        allocator_name,
        artifact_mode: value("MIMALLOC_PROBE_ARTIFACT_MODE", "default-rust"),
        features: value("MIMALLOC_PROBE_FEATURES", "bench"),
        size: number("MIMALLOC_PROBE_SIZE", "64"),
        alignment: number("MIMALLOC_PROBE_ALIGNMENT", "8"),
        operations: number("MIMALLOC_PROBE_OPERATIONS", "100000"),
        threads: number("MIMALLOC_PROBE_THREADS", "1"),
        live_set: number("MIMALLOC_PROBE_LIVE_SET", "4096"),
        seed: number("MIMALLOC_PROBE_SEED", "16045690984503098046"),
    }
}

fn allocate_batch(allocator: ProbeAllocator, layout: Layout, count: usize) -> ProbeBatch {
    ProbeBatch(
        (0..count)
            .map(|_| {
                let pointer = unsafe { allocator.allocate(layout) };
                assert!(!pointer.is_null(), "probe allocation failed");
                (pointer, layout)
            })
            .collect(),
    )
}

fn free_batch(allocator: ProbeAllocator, allocations: ProbeBatch) {
    for (pointer, layout) in allocations.0 {
        unsafe { allocator.deallocate(pointer, layout) };
    }
}

fn local_alloc_free(config: &ProbeConfig, layout: Layout) -> usize {
    let mut completed = 0usize;
    let mut peak = 0usize;
    while completed < config.operations {
        let count = (config.operations - completed).min(config.live_set);
        let batch = allocate_batch(config.allocator, layout, count);
        peak = peak.max(count * layout.size());
        free_batch(config.allocator, batch);
        completed += count;
    }
    peak
}

fn remote_free_1x1(config: &ProbeConfig, layout: Layout) -> usize {
    let allocator = config.allocator;
    let (request_tx, request_rx) = mpsc::sync_channel::<usize>(1);
    let (batch_tx, batch_rx) = mpsc::sync_channel::<ProbeBatch>(1);
    let owner = thread::spawn(move || {
        while let Ok(count) = request_rx.recv() {
            if batch_tx
                .send(allocate_batch(allocator, layout, count))
                .is_err()
            {
                break;
            }
        }
    });
    let mut completed = 0usize;
    let mut peak = 0usize;
    while completed < config.operations {
        let count = (config.operations - completed).min(config.live_set);
        request_tx.send(count).expect("request probe batch");
        let batch = batch_rx.recv().expect("receive probe batch");
        peak = peak.max(count * layout.size());
        free_batch(allocator, batch);
        completed += count;
    }
    drop(request_tx);
    owner.join().expect("probe owner thread");
    peak
}

#[derive(Clone, Copy, Default)]
struct ProcessUsage {
    rss_current: Option<u64>,
    rss_peak: Option<u64>,
    commit_current: Option<u64>,
    commit_peak: Option<u64>,
    faults: u64,
}

#[cfg(target_os = "linux")]
fn parse_proc_status_kib(contents: &str, key: &str) -> Option<u64> {
    for line in contents.lines() {
        if let Some(rest) = line.strip_prefix(key) {
            let kib = rest.split_whitespace().next()?.parse::<u64>().ok()?;
            return Some(kib.saturating_mul(1024));
        }
    }
    None
}

#[cfg(unix)]
fn process_usage() -> ProcessUsage {
    let mut usage = core::mem::MaybeUninit::<libc::rusage>::zeroed();
    let ok = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } == 0;
    let (rusage_peak, faults) = if ok {
        let usage = unsafe { usage.assume_init() };
        let peak = if cfg!(target_os = "macos") {
            usage.ru_maxrss as u64
        } else {
            (usage.ru_maxrss as u64).saturating_mul(1024)
        };
        let faults = (usage.ru_minflt + usage.ru_majflt).max(0) as u64;
        (Some(peak), faults)
    } else {
        (None, 0)
    };

    #[cfg(target_os = "linux")]
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        let rss_current = parse_proc_status_kib(&status, "VmRSS:").or(rusage_peak);
        let rss_peak = parse_proc_status_kib(&status, "VmHWM:").or(rusage_peak);
        let commit_current = parse_proc_status_kib(&status, "VmData:")
            .or_else(|| parse_proc_status_kib(&status, "VmSize:"))
            .or(rss_current);
        let commit_peak = parse_proc_status_kib(&status, "VmPeak:")
            .or(commit_current)
            .or(rss_peak);
        return ProcessUsage {
            rss_current,
            rss_peak,
            commit_current,
            commit_peak,
            faults,
        };
    }

    ProcessUsage {
        rss_current: rusage_peak,
        rss_peak: rusage_peak,
        commit_current: rusage_peak,
        commit_peak: rusage_peak,
        faults,
    }
}

#[cfg(not(unix))]
fn process_usage() -> ProcessUsage {
    ProcessUsage::default()
}

fn option_json(value: Option<u64>) -> String {
    value.map_or_else(|| "null".to_owned(), |number| number.to_string())
}

fn stat_json(stats: Option<&Stats>, value: impl FnOnce(&Stats) -> u64) -> String {
    stats.map_or_else(|| "null".to_owned(), |snapshot| value(snapshot).to_string())
}

fn json_string(value: &str) -> String {
    format!("{:?}", value)
}

fn main() {
    let config = config();
    assert!(config.operations > 0, "operations must be nonzero");
    assert!(config.live_set > 0, "live set must be nonzero");
    let layout =
        Layout::from_size_align(config.size, config.alignment).expect("valid probe layout");
    let use_rimalloc = matches!(config.allocator, ProbeAllocator::Rimalloc);
    let usage_start = process_usage();
    let allocator_start = use_rimalloc.then(Stats::capture);
    let started = Instant::now();
    let logical_peak = match config.scenario.as_str() {
        "alloc_free" => local_alloc_free(&config, layout),
        "remote_free_1x1" => remote_free_1x1(&config, layout),
        scenario => panic!("unsupported probe scenario: {scenario}"),
    };
    let wall_ns = started.elapsed().as_nanos();
    if use_rimalloc {
        Rimalloc.collect(true);
    }
    let usage_end = process_usage();
    let allocator_end = use_rimalloc.then(Stats::capture);
    let page_faults_delta = usage_end.faults.saturating_sub(usage_start.faults);
    let operations_per_second = config.operations as f64 * 1_000_000_000.0 / wall_ns as f64;
    let features = config
        .features
        .split(',')
        .filter(|item| !item.is_empty())
        .map(json_string)
        .collect::<Vec<_>>()
        .join(",");
    let record = format!(
        concat!(
            "{{\"schema\":1,\"scenario\":{},\"allocator\":{},\"artifact_mode\":{},",
            "\"features\":[{}],\"size\":{},\"alignment\":{},\"threads\":{},",
            "\"operations\":{},\"seed\":{},\"wall_ns\":{},\"operations_per_second\":{},",
            "\"logical_live_bytes_start\":0,\"logical_live_bytes_peak\":{},",
            "\"logical_live_bytes_end\":0,\"rss_current_start\":{},\"rss_current_end\":{},",
            "\"rss_peak_end\":{},\"commit_current_start\":{},\"commit_current_end\":{},",
            "\"commit_peak_end\":{},\"page_faults_delta\":{},",
            "\"allocator_reserved_current_start\":{},\"allocator_reserved_current_end\":{},",
            "\"allocator_reserved_peak_end\":{},\"allocator_committed_current_start\":{},",
            "\"allocator_committed_current_end\":{},\"allocator_committed_peak_end\":{},",
            "\"allocator_pages_current_end\":{},\"allocator_pages_abandoned_end\":{},",
            "\"exit_status\":0}}"
        ),
        json_string(&config.scenario),
        json_string(&config.allocator_name),
        json_string(&config.artifact_mode),
        features,
        config.size,
        config.alignment,
        config.threads,
        config.operations,
        config.seed,
        wall_ns,
        operations_per_second,
        logical_peak,
        option_json(usage_start.rss_current),
        option_json(usage_end.rss_current),
        option_json(usage_end.rss_peak),
        option_json(usage_start.commit_current),
        option_json(usage_end.commit_current),
        option_json(usage_end.commit_peak),
        page_faults_delta,
        stat_json(allocator_start.as_ref(), |stats| stats.reserved_bytes),
        stat_json(allocator_end.as_ref(), |stats| stats.reserved_bytes),
        stat_json(allocator_end.as_ref(), |stats| stats.peak_reserved_bytes),
        stat_json(allocator_start.as_ref(), |stats| stats.committed_bytes),
        stat_json(allocator_end.as_ref(), |stats| stats.committed_bytes),
        stat_json(allocator_end.as_ref(), |stats| stats.peak_committed_bytes),
        stat_json(allocator_end.as_ref(), |stats| stats.pages_active),
        stat_json(allocator_end.as_ref(), |stats| stats.pages_abandoned),
    );
    if let Some(path) = env::var_os("MIMALLOC_PROBE_OUTPUT") {
        let mut output = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .expect("open probe output");
        writeln!(output, "{record}").expect("write probe output");
    } else {
        println!("{record}");
    }
}
