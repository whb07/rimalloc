//! Option descriptors, atomic values, environment parsing, and mutation.

use core::ffi::CStr;
use core::sync::atomic::{AtomicI64, AtomicU8, Ordering};

use crate::allocator::arena::{ARENA_BCHUNK_BITS, ARENA_SLICE_SIZE};
use crate::allocator::config::{GIB, KIB, MIB};
use crate::allocator::init::is_preloading;
use crate::allocator::page::MAX_ALLOC_SIZE;
use crate::internal::GUARDED_MODE;
use crate::internal::atomic::AllocLock;

use super::OptionId;
use super::diagnostics::warning_message;

const DEFAULT_SHOW_ERRORS: i64 = if cfg!(debug_assertions) { 1 } else { 0 };
const DEFAULT_VERBOSE: i64 = 0;
const DEFAULT_ARENA_EAGER_COMMIT: i64 = 2;
const DEFAULT_ARENA_RESERVE: i64 = crate::pal::ARENA_RESERVE_KIB_BY_DEFAULT as i64;
const DEFAULT_ARENA_MAX_OBJECT_SIZE: i64 =
    (((usize::BITS as usize) * ARENA_BCHUNK_BITS * ARENA_SLICE_SIZE) / KIB) as i64;
const DEFAULT_DISALLOW_ARENA_ALLOC: i64 = 0;
const DEFAULT_ALLOW_LARGE_OS_PAGES: i64 = 0;
const DEFAULT_GUARDED_SAMPLE_RATE: i64 = if GUARDED_MODE && !cfg!(debug_assertions) {
    4000
} else {
    0
};
const DEFAULT_PAGEMAP_COMMIT: i64 = crate::pal::PAGEMAP_COMMIT_BY_DEFAULT as i64;
const DEFAULT_PAGE_MAX_RECLAIM: i64 = -1;
const DEFAULT_PAGE_CROSS_THREAD_MAX_RECLAIM: i64 = 32;
const DEFAULT_ALLOW_THP: i64 = crate::pal::ALLOW_THP_BY_DEFAULT as i64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OptionUnit {
    Raw,
    KiB,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct OptionSpec {
    pub(super) option: OptionId,
    pub(super) default: i64,
    pub(super) unit: OptionUnit,
    pub(super) name: &'static str,
    pub(super) legacy_name: Option<&'static str>,
}

impl OptionSpec {
    const fn raw(option: OptionId, default: i64, name: &'static str) -> Self {
        Self {
            option,
            default,
            unit: OptionUnit::Raw,
            name,
            legacy_name: None,
        }
    }

    const fn raw_legacy(
        option: OptionId,
        default: i64,
        name: &'static str,
        legacy: &'static str,
    ) -> Self {
        Self {
            option,
            default,
            unit: OptionUnit::Raw,
            name,
            legacy_name: Some(legacy),
        }
    }

    const fn kib(option: OptionId, default: i64, name: &'static str) -> Self {
        Self {
            option,
            default,
            unit: OptionUnit::KiB,
            name,
            legacy_name: None,
        }
    }

    #[inline(always)]
    pub(super) const fn uses_kib(self) -> bool {
        matches!(self.unit, OptionUnit::KiB)
    }
}

/// Every option, in [`OptionId::index`] order.
pub(super) fn all_options() -> impl Iterator<Item = OptionId> {
    OPTION_SPECS.iter().map(|spec| spec.option)
}

/// Compile-time option metadata and defaults, indexed by [`OptionId::index`].
const OPTION_SPECS: [OptionSpec; OptionId::COUNT] = [
    OptionSpec::raw(OptionId::ShowErrors, DEFAULT_SHOW_ERRORS, "show_errors"),
    OptionSpec::raw(OptionId::ShowStats, 0, "show_stats"),
    OptionSpec::raw(OptionId::Verbose, DEFAULT_VERBOSE, "verbose"),
    OptionSpec::raw_legacy(
        OptionId::ArenaEagerCommit,
        DEFAULT_ARENA_EAGER_COMMIT,
        "arena_eager_commit",
        "eager_region_commit",
    ),
    OptionSpec::raw_legacy(
        OptionId::PurgeDecommits,
        1,
        "purge_decommits",
        "reset_decommits",
    ),
    OptionSpec::raw_legacy(
        OptionId::AllowLargeOsPages,
        DEFAULT_ALLOW_LARGE_OS_PAGES,
        "allow_large_os_pages",
        "large_os_pages",
    ),
    OptionSpec::raw_legacy(OptionId::PurgeDelay, 1000, "purge_delay", "reset_delay"),
    OptionSpec::raw(OptionId::UseNumaNodes, 0, "use_numa_nodes"),
    OptionSpec::raw_legacy(
        OptionId::DisallowOsAlloc,
        0,
        "disallow_os_alloc",
        "limit_os_alloc",
    ),
    OptionSpec::raw(OptionId::OsTag, 100, "os_tag"),
    OptionSpec::raw(OptionId::MaxErrors, 32, "max_errors"),
    OptionSpec::raw(OptionId::MaxWarnings, 32, "max_warnings"),
    OptionSpec::raw(OptionId::DestroyOnExit, 0, "destroy_on_exit"),
    OptionSpec::kib(
        OptionId::ArenaReserve,
        DEFAULT_ARENA_RESERVE,
        "arena_reserve",
    ),
    OptionSpec::raw(OptionId::ArenaPurgeMult, 1, "arena_purge_mult"),
    OptionSpec::raw(
        OptionId::DisallowArenaAlloc,
        DEFAULT_DISALLOW_ARENA_ALLOC,
        "disallow_arena_alloc",
    ),
    OptionSpec::raw(OptionId::GuardedMin, 0, "guarded_min"),
    OptionSpec::raw(OptionId::GuardedMax, GIB as i64, "guarded_max"),
    OptionSpec::raw(OptionId::GuardedPrecise, 0, "guarded_precise"),
    OptionSpec::raw(
        OptionId::GuardedSampleRate,
        DEFAULT_GUARDED_SAMPLE_RATE,
        "guarded_sample_rate",
    ),
    OptionSpec::raw(OptionId::GuardedSampleSeed, 0, "guarded_sample_seed"),
    OptionSpec::raw(OptionId::GenericCollect, 10000, "generic_collect"),
    OptionSpec::raw_legacy(
        OptionId::PageReclaimOnFree,
        0,
        "page_reclaim_on_free",
        "abandoned_reclaim_on_free",
    ),
    OptionSpec::raw(OptionId::PageFullRetain, 0, "page_full_retain"),
    OptionSpec::raw(OptionId::PageMaxCandidates, 4, "page_max_candidates"),
    OptionSpec::raw(OptionId::MaxVaBits, 0, "max_vabits"),
    OptionSpec::raw(
        OptionId::PageMapCommit,
        DEFAULT_PAGEMAP_COMMIT,
        "pagemap_commit",
    ),
    OptionSpec::raw(OptionId::PageCommitOnDemand, 0, "page_commit_on_demand"),
    OptionSpec::raw(
        OptionId::PageMaxReclaim,
        DEFAULT_PAGE_MAX_RECLAIM,
        "page_max_reclaim",
    ),
    OptionSpec::raw(
        OptionId::PageCrossThreadMaxReclaim,
        DEFAULT_PAGE_CROSS_THREAD_MAX_RECLAIM,
        "page_cross_thread_max_reclaim",
    ),
    OptionSpec::raw(OptionId::AllowThp, DEFAULT_ALLOW_THP, "allow_thp"),
    OptionSpec::kib(OptionId::MinimalPurgeSize, 0, "minimal_purge_size"),
    OptionSpec::kib(
        OptionId::ArenaMaxObjectSize,
        DEFAULT_ARENA_MAX_OBJECT_SIZE,
        "arena_max_object_size",
    ),
    OptionSpec::raw(OptionId::ArenaIsNumaLocal, 0, "arena_is_numa_local"),
];

const _: () = {
    let mut i = 0;
    while i < OptionId::COUNT {
        assert!(OPTION_SPECS[i].option.index() == i);
        i += 1;
    }
};

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OptionInit {
    Uninit = 0,
    Defaulted = 1,
    Initialized = 2,
}

static OPTION_VALUES: [AtomicI64; OptionId::COUNT] = {
    let mut values = [const { AtomicI64::new(0) }; OptionId::COUNT];
    let mut i = 0;
    while i < OptionId::COUNT {
        values[i] = AtomicI64::new(OPTION_SPECS[i].default);
        i += 1;
    }
    values
};

static OPTION_INITS: [AtomicU8; OptionId::COUNT] =
    [const { AtomicU8::new(OptionInit::Uninit as u8) }; OptionId::COUNT];

static OPTIONS_LOCK: AllocLock = AllocLock::new();

#[inline]
fn option_value_load(option: OptionId) -> i64 {
    OPTION_VALUES[option.index()].load(Ordering::Relaxed)
}

#[inline]
fn option_value_store(option: OptionId, value: i64) {
    OPTION_VALUES[option.index()].store(value, Ordering::Relaxed);
}

#[inline]
fn option_init_load(option: OptionId) -> OptionInit {
    match OPTION_INITS[option.index()].load(Ordering::Acquire) {
        2 => OptionInit::Initialized,
        1 => OptionInit::Defaulted,
        _ => OptionInit::Uninit,
    }
}

#[inline]
fn option_init_store(option: OptionId, init: OptionInit) {
    OPTION_INITS[option.index()].store(init as u8, Ordering::Release);
}

#[inline]
pub(super) const fn option_spec(option: OptionId) -> &'static OptionSpec {
    &OPTION_SPECS[option.index()]
}

fn build_mimalloc_env_name(buf: &mut [u8; 65], suffix: &[u8]) -> bool {
    const PREFIX: &[u8] = b"mimalloc_";
    let total = PREFIX.len() + suffix.len();
    if total >= buf.len() {
        return false;
    }
    buf[..PREFIX.len()].copy_from_slice(PREFIX);
    buf[PREFIX.len()..total].copy_from_slice(suffix);
    buf[total] = 0;
    true
}

#[inline]
fn get_env_value_stack<'a>(suffix: &[u8], value_buf: &'a mut [u8; 65]) -> Option<&'a str> {
    if !crate::pal::GETENV_DURING_PRELOAD && is_preloading() {
        return None;
    }
    let mut env_name = [0u8; 65];
    if !build_mimalloc_env_name(&mut env_name, suffix) {
        return None;
    }
    let name = CStr::from_bytes_until_nul(&env_name).ok()?;
    let len = crate::pal::getenv(name, value_buf)?;
    core::str::from_utf8(&value_buf[..len]).ok()
}

#[inline]
fn parse_i64_prefix(s: &str) -> Option<(i128, &str)> {
    let trimmed = s.trim_ascii_start();
    let sign_len = usize::from(trimmed.starts_with(['+', '-']));
    let digits_end = trimmed[sign_len..]
        .find(|c: char| !c.is_ascii_digit())
        .map_or(trimmed.len(), |i| sign_len + i);
    if digits_end == sign_len {
        return None;
    }
    let value = trimmed[..digits_end].parse::<i128>().ok()?;
    Some((value, &trimmed[digits_end..]))
}

fn parse_option_value(raw: &str, unit: OptionUnit) -> Option<i64> {
    if raw.is_empty()
        || raw == "1"
        || raw.eq_ignore_ascii_case("TRUE")
        || raw.eq_ignore_ascii_case("YES")
        || raw.eq_ignore_ascii_case("ON")
    {
        return Some(1);
    }
    if raw == "0"
        || raw.eq_ignore_ascii_case("FALSE")
        || raw.eq_ignore_ascii_case("NO")
        || raw.eq_ignore_ascii_case("OFF")
    {
        return Some(0);
    }

    let (mut value, mut rest) = parse_i64_prefix(raw)?;
    if matches!(unit, OptionUnit::KiB) {
        let (mut size, mut overflow) = if value < 0 {
            (0usize, false)
        } else {
            match usize::try_from(value) {
                Ok(v) => (v, false),
                Err(_) => (usize::MAX, true),
            }
        };
        let scale = match rest.as_bytes().first().map(u8::to_ascii_uppercase) {
            Some(b'K') => Some(1),
            Some(b'M') => Some(KIB),
            Some(b'G') => Some(MIB),
            Some(b'T') => Some(GIB),
            _ => None,
        };
        if let Some(scale) = scale {
            rest = &rest[1..];
            match size.checked_mul(scale) {
                Some(scaled) => size = scaled,
                None => overflow = true,
            }
        } else {
            size = size.div_ceil(KIB);
        }
        if rest.eq_ignore_ascii_case("ib") || rest.eq_ignore_ascii_case("b") {
            rest = "";
        }
        let max_kib = MAX_ALLOC_SIZE / KIB;
        if overflow || size > max_kib {
            size = max_kib;
        }
        value = size as i128;
    }

    if rest.is_empty() {
        Some(value.clamp(i64::MIN as i128, i64::MAX as i128) as i64)
    } else {
        None
    }
}

enum OptionEnvWarning {
    Deprecated(&'static str, &'static str),
    Invalid(&'static str),
}

enum ParsedOptionValue {
    Initialized(i64),
    Defaulted,
    Uninit,
}

struct ParsedOptionEnv {
    parsed: ParsedOptionValue,
    warning: Option<OptionEnvWarning>,
}

fn parse_option_from_env(spec: &OptionSpec) -> ParsedOptionEnv {
    let mut value_buf = [0u8; 65];
    let mut found = get_env_value_stack(spec.name.as_bytes(), &mut value_buf);
    let mut warning = None;

    if found.is_none()
        && let Some(legacy) = spec.legacy_name
    {
        found = get_env_value_stack(legacy.as_bytes(), &mut value_buf);
        if found.is_some() {
            warning = Some(OptionEnvWarning::Deprecated(legacy, spec.name));
        }
    }

    if let Some(raw) = found {
        if let Some(value) = parse_option_value(raw, spec.unit) {
            ParsedOptionEnv {
                parsed: ParsedOptionValue::Initialized(value),
                warning,
            }
        } else {
            ParsedOptionEnv {
                parsed: ParsedOptionValue::Defaulted,
                warning: Some(OptionEnvWarning::Invalid(spec.name)),
            }
        }
    } else if !is_preloading() {
        ParsedOptionEnv {
            parsed: ParsedOptionValue::Defaulted,
            warning: None,
        }
    } else {
        ParsedOptionEnv {
            parsed: ParsedOptionValue::Uninit,
            warning: None,
        }
    }
}

/// Stores `value` for `option` while holding `OPTIONS_LOCK`, clamping the
/// paired `GuardedMin`/`GuardedMax` bound inline under the same lock so no
/// concurrent reader or writer observes an inverted range.
///
/// When `mark_peer_initialized` is `false` (during environment initialization),
/// clamping an uninitialized peer keeps its `OptionInit::Uninit` state so its
/// own environment variable is still parsed when initialized next.
fn set_option_locked(option: OptionId, value: i64, mark_peer_initialized: bool) {
    option_value_store(option, value);
    option_init_store(option, OptionInit::Initialized);

    match option {
        OptionId::GuardedMin if option_value_load(OptionId::GuardedMax) < value => {
            option_value_store(OptionId::GuardedMax, value);
            if mark_peer_initialized {
                option_init_store(OptionId::GuardedMax, OptionInit::Initialized);
            }
        }
        OptionId::GuardedMax if option_value_load(OptionId::GuardedMin) > value => {
            option_value_store(OptionId::GuardedMin, value);
            if mark_peer_initialized {
                option_init_store(OptionId::GuardedMin, OptionInit::Initialized);
            }
        }
        _ => {}
    }
}

impl OptionId {
    #[inline]
    pub(super) fn get_fast(self) -> i64 {
        #[cfg(feature = "bench-diagnostics")]
        crate::allocator::bench_diagnostics::option_read(self);
        option_value_load(self)
    }

    pub(super) fn get(self) -> i64 {
        if option_init_load(self) == OptionInit::Uninit {
            // Parse environment variables outside the lock before publishing
            // `Defaulted`/`Initialized`, so concurrent readers never observe an
            // in-flight default and an explicit `OptionId::set` is never clobbered.
            let parsed = parse_option_from_env(option_spec(self));
            if !matches!(parsed.parsed, ParsedOptionValue::Uninit) {
                let won = {
                    let _lock = OPTIONS_LOCK.lock();
                    if option_init_load(self) != OptionInit::Uninit {
                        false
                    } else {
                        match parsed.parsed {
                            ParsedOptionValue::Initialized(value) => {
                                set_option_locked(self, value, false)
                            }
                            ParsedOptionValue::Defaulted => {
                                option_init_store(self, OptionInit::Defaulted);
                            }
                            ParsedOptionValue::Uninit => unreachable!(),
                        }
                        true
                    }
                };

                if won && let Some(warning) = parsed.warning {
                    match warning {
                        OptionEnvWarning::Deprecated(legacy, name) => {
                            warning_message(format_args!(
                                "environment option \"mimalloc_{legacy}\" is deprecated -- use \"mimalloc_{name}\" instead.\n"
                            ));
                        }
                        OptionEnvWarning::Invalid(name) => {
                            warning_message(format_args!(
                                "environment option mimalloc_{name} has an invalid value.\n"
                            ));
                        }
                    }
                }
            }
        }

        option_value_load(self)
    }

    pub(super) fn get_clamp(self, min: i64, max: i64) -> i64 {
        self.get().clamp(min, max)
    }

    pub(super) fn get_size(self) -> usize {
        let x = self.get();
        let mut size = if x < 0 { 0 } else { x as usize };
        if option_spec(self).uses_kib() {
            match size.checked_mul(KIB) {
                Some(bytes) if bytes <= MAX_ALLOC_SIZE => size = bytes,
                _ => size = MAX_ALLOC_SIZE,
            }
        }
        size
    }

    pub(crate) fn set(self, value: i64) {
        let _lock = OPTIONS_LOCK.lock();
        set_option_locked(self, value, true);
    }

    #[inline]
    pub(super) fn is_enabled(self) -> bool {
        self.get() != 0
    }

    #[inline]
    pub(crate) fn set_enabled(self, enable: bool) {
        self.set(i64::from(enable));
    }

    #[inline]
    pub(crate) fn enable(self) {
        self.set_enabled(true);
    }

    #[inline]
    pub(crate) fn disable(self) {
        self.set_enabled(false);
    }
}

/// Test-only scope for changing process-global options. Holding one serializes the tests that
/// change them; dropping it puts every option set through it, and that option's clamped peer,
/// back as it was, initialization state included.
#[cfg(test)]
pub(crate) struct OptionOverrides {
    saved: [(i64, u8); OptionId::COUNT],
    changed: u64,
    _serial: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl OptionOverrides {
    pub(crate) fn lock() -> Self {
        static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
        const { assert!(OptionId::COUNT <= u64::BITS as usize) };
        let serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let _lock = OPTIONS_LOCK.lock();
        Self {
            saved: core::array::from_fn(|i| {
                (
                    OPTION_VALUES[i].load(Ordering::Relaxed),
                    OPTION_INITS[i].load(Ordering::Acquire),
                )
            }),
            changed: 0,
            _serial: serial,
        }
    }

    pub(crate) fn set(&mut self, option: OptionId, value: i64) {
        // Setting one guarded bound can move the other (`set_option_locked`).
        let peers = (1 << OptionId::GuardedMin.index()) | (1 << OptionId::GuardedMax.index());
        let bit = 1 << option.index();
        self.changed |= if bit & peers != 0 { peers } else { bit };
        option.set(value);
    }

    pub(crate) fn set_enabled(&mut self, option: OptionId, enable: bool) {
        self.set(option, i64::from(enable));
    }
}

#[cfg(test)]
impl Drop for OptionOverrides {
    fn drop(&mut self) {
        let _lock = OPTIONS_LOCK.lock();
        for (i, &(value, init)) in self.saved.iter().enumerate() {
            if self.changed & (1 << i) != 0 {
                OPTION_VALUES[i].store(value, Ordering::Relaxed);
                OPTION_INITS[i].store(init, Ordering::Release);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_kib_option_clamps_values_above_usize_max() {
        let max_kib = (MAX_ALLOC_SIZE / KIB) as i64;
        assert_eq!(
            parse_option_value("18446744073709551616", OptionUnit::KiB),
            Some(max_kib)
        );
        assert_eq!(
            parse_option_value("18446744073709551616K", OptionUnit::KiB),
            Some(max_kib)
        );
        assert_eq!(parse_option_value("-5", OptionUnit::KiB), Some(0));
    }

    #[test]
    fn parse_kib_option_rejects_non_ascii_utf8_suffix_without_panicking() {
        assert_eq!(parse_option_value("10€", OptionUnit::KiB), None);
        assert_eq!(parse_option_value("10K€", OptionUnit::KiB), None);
        assert_eq!(parse_option_value("10aé", OptionUnit::KiB), None);
        assert_eq!(parse_option_value("10KiB", OptionUnit::KiB), Some(10));
        assert_eq!(parse_option_value("10kib", OptionUnit::KiB), Some(10));
    }

    #[test]
    fn env_init_clamp_preserves_uninit_peer_for_guarded_bounds() {
        // Setting either bound through the guard has it restore both.
        let mut options = OptionOverrides::lock();
        options.set(OptionId::GuardedMin, 0);
        let _lock = OPTIONS_LOCK.lock();

        option_init_store(OptionId::GuardedMin, OptionInit::Uninit);
        option_value_store(OptionId::GuardedMax, GIB as i64);
        option_init_store(OptionId::GuardedMax, OptionInit::Uninit);

        let two_gib = (2 * GIB) as i64;
        set_option_locked(OptionId::GuardedMin, two_gib, false);
        assert_eq!(option_value_load(OptionId::GuardedMax), two_gib);
        assert_eq!(
            option_init_load(OptionId::GuardedMax),
            OptionInit::Uninit,
            "env clamping must not mark an uninitialized peer as initialized"
        );

        let three_gib = (3 * GIB) as i64;
        set_option_locked(OptionId::GuardedMin, three_gib, true);
        assert_eq!(option_value_load(OptionId::GuardedMax), three_gib);
        assert_eq!(
            option_init_load(OptionId::GuardedMax),
            OptionInit::Initialized
        );
    }

    /// Property test: `parse_option_value` must never panic on arbitrary UTF-8 inputs
    /// (including multi-byte suffix characters and overflowing digits) and any accepted
    /// `KiB` value must stay bounded by `MAX_ALLOC_SIZE / KIB`.
    #[test]
    fn prop_parse_kib_option_never_panics_on_arbitrary_utf8_and_bounds() {
        use rand::rngs::StdRng;
        use rand::{Rng, SeedableRng};

        let alphabet = [
            "0",
            "1",
            "9",
            "-",
            "+",
            " ",
            "\t",
            "k",
            "K",
            "m",
            "M",
            "g",
            "G",
            "t",
            "T",
            "b",
            "B",
            "i",
            "I",
            "ib",
            "iB",
            "é",
            "€",
            "🦀",
            "x",
            "999999999999999999999999",
        ];
        let iters = if cfg!(miri) { 48 } else { 512 };
        let mut rng = StdRng::seed_from_u64(0x0971_0001);
        let max_kib = (MAX_ALLOC_SIZE / KIB) as i64;
        for _ in 0..iters {
            let parts = rng.gen_range(0..=5usize);
            let mut s = std::string::String::new();
            for _ in 0..parts {
                s.push_str(alphabet[rng.gen_range(0..alphabet.len())]);
            }
            if let Some(val) = parse_option_value(&s, OptionUnit::KiB) {
                assert!(
                    (0..=max_kib).contains(&val),
                    "out-of-bounds KiB value {val} for input {s:?}"
                );
            }
            let _ = parse_option_value(&s, OptionUnit::Raw);
        }
    }
}
