//! Option descriptors, atomic values, environment parsing, and mutation.

use core::ffi::CStr;
use core::sync::atomic::{AtomicI64, AtomicU8, Ordering};

use crate::allocator::config::{GIB, KIB, MIB};
use crate::allocator::init::{is_preloading, is_process_initialized};
#[cfg(rimalloc_inspect)]
use crate::allocator::inspect::OptionEntry;
use crate::allocator::page::MAX_ALLOC_SIZE;
use crate::internal::alloc_debug_assert;
use crate::internal::atomic::AllocLock;
use crate::pal::{Memory as _, Pal, Services as _};

use super::OptionId;
use super::diagnostics::warning_message;

const DEFAULT_SHOW_ERRORS: i64 = if cfg!(debug_assertions) { 1 } else { 0 };
const DEFAULT_VERBOSE: i64 = 0;
const DEFAULT_ARENA_EAGER_COMMIT: i64 = 2;
const DEFAULT_DISALLOW_ARENA_ALLOC: i64 = 0;
const DEFAULT_ALLOW_LARGE_OS_PAGES: i64 = 0;
#[cfg(feature = "guarded")]
const DEFAULT_GUARDED_SAMPLE_RATE: i64 = if !cfg!(debug_assertions) { 4000 } else { 0 };
const DEFAULT_PAGE_MAX_RECLAIM: i64 = -1;
const DEFAULT_PAGE_CROSS_THREAD_MAX_RECLAIM: i64 = 32;

const BOOL_VALUES: &[(&str, i64)] = &[
    ("", 1),
    ("1", 1),
    ("true", 1),
    ("yes", 1),
    ("on", 1),
    ("0", 0),
    ("false", 0),
    ("no", 0),
    ("off", 0),
];

const EAGER_COMMIT_VALUES: &[(&str, i64)] = &[
    ("never", 0),
    ("0", 0),
    ("always", 1),
    ("1", 1),
    ("auto", 2),
    ("2", 2),
];

const PAGE_RECLAIM_VALUES: &[(&str, i64)] = &[
    ("disabled", -1),
    ("-1", -1),
    ("same_thread", 0),
    ("0", 0),
    ("cross_thread", 1),
    ("1", 1),
];

const PAGE_COMMIT_VALUES: &[(&str, i64)] = &[
    ("never", 0),
    ("0", 0),
    ("always", 1),
    ("1", 1),
    ("unless_overcommit", 2),
    ("2", 2),
];

const THP_VALUES: &[(&str, i64)] = &[
    ("off", 0),
    ("0", 0),
    ("on", 1),
    ("1", 1),
    ("huge_purge", 2),
    ("2", 2),
];

/// When changes to an option take effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OptionLifetime {
    /// Read once during process startup; must not be mutated after `process_init()`.
    InitOnce,
    /// Snapshotted onto newly initialized thread heaps.
    PerThreadHeap,
    /// Read dynamically at runtime.
    Dynamic,
}

/// Type-directed parser and display schema for an option.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OptionKind {
    Bool,
    Signed {
        min: i64,
        max: i64,
    },
    Unsigned {
        min: u64,
        max: u64,
    },
    /// Stored internally in bytes (capped at `max <= MAX_ALLOC_SIZE`).
    Bytes {
        max: usize,
    },
    Enum(&'static [(&'static str, i64)]),
}

#[derive(Clone, Copy, Debug)]
pub(super) struct OptionSpec {
    pub(super) option: OptionId,
    pub(super) default: i64,
    pub(super) kind: OptionKind,
    pub(super) lifetime: OptionLifetime,
    pub(super) name: &'static str,
}

impl OptionSpec {
    const fn new(
        option: OptionId,
        default: i64,
        kind: OptionKind,
        lifetime: OptionLifetime,
        name: &'static str,
    ) -> Self {
        Self {
            option,
            default,
            kind,
            lifetime,
            name,
        }
    }

    const fn bool_opt(
        option: OptionId,
        default: i64,
        lifetime: OptionLifetime,
        name: &'static str,
    ) -> Self {
        Self::new(option, default, OptionKind::Bool, lifetime, name)
    }

    const fn signed(
        option: OptionId,
        default: i64,
        min: i64,
        max: i64,
        lifetime: OptionLifetime,
        name: &'static str,
    ) -> Self {
        assert!(min <= max);
        Self::new(
            option,
            default,
            OptionKind::Signed { min, max },
            lifetime,
            name,
        )
    }

    const fn unsigned(
        option: OptionId,
        default: i64,
        min: u64,
        max: u64,
        lifetime: OptionLifetime,
        name: &'static str,
    ) -> Self {
        assert!(min <= max && max <= i64::MAX as u64);
        Self::new(
            option,
            default,
            OptionKind::Unsigned { min, max },
            lifetime,
            name,
        )
    }

    const fn bytes(
        option: OptionId,
        default: i64,
        max: usize,
        lifetime: OptionLifetime,
        name: &'static str,
    ) -> Self {
        assert!(max <= MAX_ALLOC_SIZE && max <= i64::MAX as usize);
        Self::new(option, default, OptionKind::Bytes { max }, lifetime, name)
    }

    const fn enum_opt(
        option: OptionId,
        default: i64,
        variants: &'static [(&'static str, i64)],
        lifetime: OptionLifetime,
        name: &'static str,
    ) -> Self {
        Self::new(option, default, OptionKind::Enum(variants), lifetime, name)
    }

    #[inline(always)]
    pub(super) const fn display_unit(self) -> &'static str {
        match self.kind {
            OptionKind::Bytes { .. } => " bytes",
            OptionKind::Bool
            | OptionKind::Signed { .. }
            | OptionKind::Unsigned { .. }
            | OptionKind::Enum(_) => "",
        }
    }

    #[inline(always)]
    pub(super) const fn default_for<P: Pal>(self) -> i64 {
        match self.option {
            OptionId::ArenaReserve => {
                let v = P::Memory::ARENA_RESERVE_BYTES_BY_DEFAULT;
                if v > i64::MAX as usize {
                    i64::MAX
                } else {
                    v as i64
                }
            }
            OptionId::ArenaMaxObjectSize => {
                let v = P::Memory::ARENA_MAX_OBJECT_SIZE_BYTES_BY_DEFAULT;
                if v > i64::MAX as usize {
                    i64::MAX
                } else {
                    v as i64
                }
            }
            OptionId::PageMapCommit => P::Memory::PAGEMAP_COMMIT_BY_DEFAULT as i64,
            OptionId::AllowThp => P::Memory::ALLOW_THP_BY_DEFAULT as i64,
            _ => self.default,
        }
    }
}

/// Every option, in [`OptionId::index`] order.
pub(super) fn all_options() -> impl Iterator<Item = OptionId> {
    OPTION_SPECS.iter().map(|spec| spec.option)
}

/// Compile-time option metadata and defaults, indexed by [`OptionId::index`].
const OPTION_SPECS: &[OptionSpec] = &[
    OptionSpec::bool_opt(
        OptionId::ShowErrors,
        DEFAULT_SHOW_ERRORS,
        OptionLifetime::Dynamic,
        "show_errors",
    ),
    OptionSpec::bool_opt(
        OptionId::ShowStats,
        0,
        OptionLifetime::Dynamic,
        "show_stats",
    ),
    OptionSpec::bool_opt(
        OptionId::Verbose,
        DEFAULT_VERBOSE,
        OptionLifetime::Dynamic,
        "verbose",
    ),
    OptionSpec::enum_opt(
        OptionId::ArenaEagerCommit,
        DEFAULT_ARENA_EAGER_COMMIT,
        EAGER_COMMIT_VALUES,
        OptionLifetime::Dynamic,
        "arena_eager_commit",
    ),
    OptionSpec::bool_opt(
        OptionId::PurgeDecommits,
        1,
        OptionLifetime::Dynamic,
        "purge_decommits",
    ),
    OptionSpec::bool_opt(
        OptionId::AllowLargeOsPages,
        DEFAULT_ALLOW_LARGE_OS_PAGES,
        OptionLifetime::Dynamic,
        "allow_large_os_pages",
    ),
    OptionSpec::signed(
        OptionId::PurgeDelay,
        1000,
        i64::MIN,
        i64::MAX,
        OptionLifetime::Dynamic,
        "purge_delay",
    ),
    OptionSpec::unsigned(
        OptionId::UseNumaNodes,
        0,
        0,
        u8::MAX as u64,
        OptionLifetime::InitOnce,
        "use_numa_nodes",
    ),
    OptionSpec::bool_opt(
        OptionId::DisallowOsAlloc,
        0,
        OptionLifetime::Dynamic,
        "disallow_os_alloc",
    ),
    OptionSpec::signed(
        OptionId::OsTag,
        100,
        i64::MIN,
        i64::MAX,
        OptionLifetime::Dynamic,
        "os_tag",
    ),
    OptionSpec::signed(
        OptionId::MaxErrors,
        32,
        -1,
        i64::MAX,
        OptionLifetime::InitOnce,
        "max_errors",
    ),
    OptionSpec::signed(
        OptionId::MaxWarnings,
        32,
        -1,
        i64::MAX,
        OptionLifetime::InitOnce,
        "max_warnings",
    ),
    OptionSpec::bool_opt(
        OptionId::DestroyOnExit,
        0,
        OptionLifetime::Dynamic,
        "destroy_on_exit",
    ),
    OptionSpec::bytes(
        OptionId::ArenaReserve,
        0,
        MAX_ALLOC_SIZE,
        OptionLifetime::Dynamic,
        "arena_reserve",
    ),
    OptionSpec::bool_opt(
        OptionId::DisallowArenaAlloc,
        DEFAULT_DISALLOW_ARENA_ALLOC,
        OptionLifetime::Dynamic,
        "disallow_arena_alloc",
    ),
    #[cfg(feature = "guarded")]
    OptionSpec::bytes(
        OptionId::GuardedMin,
        0,
        MAX_ALLOC_SIZE,
        OptionLifetime::PerThreadHeap,
        "guarded_min",
    ),
    #[cfg(feature = "guarded")]
    OptionSpec::bytes(
        OptionId::GuardedMax,
        GIB as i64,
        MAX_ALLOC_SIZE,
        OptionLifetime::PerThreadHeap,
        "guarded_max",
    ),
    #[cfg(feature = "guarded")]
    OptionSpec::bool_opt(
        OptionId::GuardedPrecise,
        0,
        OptionLifetime::Dynamic,
        "guarded_precise",
    ),
    #[cfg(feature = "guarded")]
    OptionSpec::unsigned(
        OptionId::GuardedSampleRate,
        DEFAULT_GUARDED_SAMPLE_RATE,
        0,
        i64::MAX as u64,
        OptionLifetime::PerThreadHeap,
        "guarded_sample_rate",
    ),
    #[cfg(feature = "guarded")]
    OptionSpec::unsigned(
        OptionId::GuardedSampleSeed,
        0,
        0,
        i64::MAX as u64,
        OptionLifetime::PerThreadHeap,
        "guarded_sample_seed",
    ),
    OptionSpec::unsigned(
        OptionId::GenericCollect,
        10000,
        1,
        1_000_000,
        OptionLifetime::Dynamic,
        "generic_collect",
    ),
    OptionSpec::enum_opt(
        OptionId::PageReclaimOnFree,
        0,
        PAGE_RECLAIM_VALUES,
        OptionLifetime::Dynamic,
        "page_reclaim_on_free",
    ),
    OptionSpec::signed(
        OptionId::PageFullRetain,
        2,
        -1,
        32,
        OptionLifetime::PerThreadHeap,
        "page_full_retain",
    ),
    OptionSpec::unsigned(
        OptionId::PageMaxCandidates,
        4,
        0,
        i64::MAX as u64,
        OptionLifetime::Dynamic,
        "page_max_candidates",
    ),
    OptionSpec::unsigned(
        OptionId::MaxVaBits,
        0,
        0,
        64,
        OptionLifetime::InitOnce,
        "max_vabits",
    ),
    OptionSpec::bool_opt(
        OptionId::PageMapCommit,
        0,
        OptionLifetime::InitOnce,
        "pagemap_commit",
    ),
    OptionSpec::enum_opt(
        OptionId::PageCommitOnDemand,
        0,
        PAGE_COMMIT_VALUES,
        OptionLifetime::Dynamic,
        "page_commit_on_demand",
    ),
    OptionSpec::signed(
        OptionId::PageMaxReclaim,
        DEFAULT_PAGE_MAX_RECLAIM,
        -1,
        i64::MAX,
        OptionLifetime::Dynamic,
        "page_max_reclaim",
    ),
    OptionSpec::signed(
        OptionId::PageCrossThreadMaxReclaim,
        DEFAULT_PAGE_CROSS_THREAD_MAX_RECLAIM,
        -1,
        i64::MAX,
        OptionLifetime::Dynamic,
        "page_cross_thread_max_reclaim",
    ),
    OptionSpec::enum_opt(
        OptionId::AllowThp,
        0,
        THP_VALUES,
        OptionLifetime::Dynamic,
        "allow_thp",
    ),
    OptionSpec::bytes(
        OptionId::MinimalPurgeSize,
        0,
        MAX_ALLOC_SIZE,
        OptionLifetime::Dynamic,
        "minimal_purge_size",
    ),
    OptionSpec::bytes(
        OptionId::ArenaMaxObjectSize,
        0,
        MAX_ALLOC_SIZE,
        OptionLifetime::Dynamic,
        "arena_max_object_size",
    ),
    OptionSpec::bool_opt(
        OptionId::ArenaIsNumaLocal,
        1,
        OptionLifetime::Dynamic,
        "arena_is_numa_local",
    ),
    OptionSpec::bool_opt(
        OptionId::ArenaNumaBind,
        0,
        OptionLifetime::Dynamic,
        "arena_numa_bind",
    ),
];

pub(super) const OPTION_COUNT: usize = OPTION_SPECS.len();

const _: () = {
    let mut i = 0;
    while i < OPTION_COUNT {
        assert!(OPTION_SPECS[i].option.index() == i);
        assert!(RIMALLOC_ENV_PREFIX.len() + OPTION_SPECS[i].name.len() < ENV_BUF_LEN);
        i += 1;
    }
    assert!(OPTION_SPECS[OPTION_COUNT - 1].option.index() == OptionId::ArenaNumaBind.index());
};

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OptionInit {
    Uninit = 0,
    Defaulted = 1,
    Initialized = 2,
}

pub(crate) static OPTION_VALUES: [AtomicI64; OptionId::COUNT] = {
    let mut values = [const { AtomicI64::new(0) }; OptionId::COUNT];
    let mut i = 0;
    while i < OptionId::COUNT {
        values[i] = AtomicI64::new(OPTION_SPECS[i].default);
        i += 1;
    }
    values
};

#[cfg(rimalloc_inspect)]
pub(crate) static OPTION_ENTRIES: [OptionEntry; OptionId::COUNT] = {
    let mut entries = [const { OptionEntry::new(" ", 0) }; OptionId::COUNT];
    let mut i = 0;
    while i < OptionId::COUNT {
        entries[i] = OptionEntry::new(OPTION_SPECS[i].name, OPTION_SPECS[i].default);
        i += 1;
    }
    entries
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

const RIMALLOC_ENV_PREFIX: &str = "rimalloc_";
const ENV_BUF_LEN: usize = 65;

fn get_env_stack<P: Pal>(
    suffix: &str,
    value_buf: &mut [u8; ENV_BUF_LEN],
) -> Result<Option<usize>, ()> {
    let prefix = RIMALLOC_ENV_PREFIX.as_bytes();
    let suffix = suffix.as_bytes();
    let total = prefix.len() + suffix.len();
    let mut env_name = [0u8; ENV_BUF_LEN];
    if total >= env_name.len() {
        return Ok(None);
    }
    env_name[..prefix.len()].copy_from_slice(prefix);
    env_name[prefix.len()..total].copy_from_slice(suffix);
    env_name[total] = 0;
    let Ok(name) = CStr::from_bytes_until_nul(&env_name) else {
        return Ok(None);
    };
    P::Services::getenv(name, value_buf)
}

/// Parses a non-empty leading run of ASCII digits into a saturating `u64` plus
/// the remaining slice.
#[inline]
fn parse_unsigned_digits(s: &str) -> Option<(u64, &str)> {
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut acc = 0u64;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        acc = acc
            .saturating_mul(10)
            .saturating_add(u64::from(bytes[i] - b'0'));
        i += 1;
    }
    if i == 0 {
        return None;
    }
    Some((acc, &s[i..]))
}

fn parse_option_value(raw: &str, kind: OptionKind) -> Option<i64> {
    let raw = raw.trim_ascii();
    match kind {
        OptionKind::Bool | OptionKind::Enum(_) => {
            let table = match kind {
                OptionKind::Bool => BOOL_VALUES,
                OptionKind::Enum(variants) => variants,
                _ => unreachable!(),
            };
            table
                .iter()
                .find_map(|&(name, value)| raw.eq_ignore_ascii_case(name).then_some(value))
        }
        OptionKind::Signed { min, max } => {
            let (negative, digits) = if let Some(rest) = raw.strip_prefix('-') {
                (true, rest)
            } else if let Some(rest) = raw.strip_prefix('+') {
                (false, rest)
            } else {
                (false, raw)
            };
            let (mag, rest) = parse_unsigned_digits(digits)?;
            if !rest.is_empty() {
                return None;
            }
            let signed = if negative {
                if mag >= (i64::MIN as u64) {
                    i64::MIN
                } else {
                    -(mag as i64)
                }
            } else {
                mag.min(i64::MAX as u64) as i64
            };
            Some(signed.clamp(min, max))
        }
        OptionKind::Unsigned { min, max } => {
            let (mag, rest) = parse_unsigned_digits(raw)?;
            if !rest.is_empty() {
                return None;
            }
            Some(mag.clamp(min, max) as i64)
        }
        OptionKind::Bytes { max } => {
            let (mag, rest) = parse_unsigned_digits(raw)?;
            let scale: u64 = match rest.as_bytes() {
                [] => 1,
                [b] if b.eq_ignore_ascii_case(&b'b') => 1,
                [u, tail @ ..]
                    if tail.is_empty()
                        || tail.eq_ignore_ascii_case(b"b")
                        || tail.eq_ignore_ascii_case(b"ib") =>
                {
                    match u.to_ascii_uppercase() {
                        b'K' => KIB as u64,
                        b'M' => MIB as u64,
                        b'G' => GIB as u64,
                        b'T' => (GIB as u64) * (KIB as u64),
                        _ => return None,
                    }
                }
                _ => return None,
            };
            Some(mag.saturating_mul(scale).min(max as u64) as i64)
        }
    }
}

enum ParsedOptionValue {
    Initialized(i64),
    Defaulted,
    Uninit,
}

struct ParsedOptionEnv {
    parsed: ParsedOptionValue,
    invalid_env: bool,
}

fn parse_option_from_env<P: Pal>(spec: &OptionSpec) -> ParsedOptionEnv {
    if !P::Services::GETENV_DURING_PRELOAD && is_preloading() {
        return ParsedOptionEnv {
            parsed: ParsedOptionValue::Uninit,
            invalid_env: false,
        };
    }

    let mut value_buf = [0u8; ENV_BUF_LEN];
    match get_env_stack::<P>(spec.name, &mut value_buf) {
        Ok(Some(len)) => {
            if let Some(value) = core::str::from_utf8(&value_buf[..len])
                .ok()
                .and_then(|raw| parse_option_value(raw, spec.kind))
            {
                ParsedOptionEnv {
                    parsed: ParsedOptionValue::Initialized(value),
                    invalid_env: false,
                }
            } else {
                ParsedOptionEnv {
                    parsed: ParsedOptionValue::Defaulted,
                    invalid_env: true,
                }
            }
        }
        Err(()) => ParsedOptionEnv {
            parsed: ParsedOptionValue::Defaulted,
            invalid_env: true,
        },
        Ok(None) => ParsedOptionEnv {
            parsed: if is_preloading() {
                ParsedOptionValue::Uninit
            } else {
                ParsedOptionValue::Defaulted
            },
            invalid_env: false,
        },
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

    #[cfg(feature = "guarded")]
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

    #[cfg(not(feature = "guarded"))]
    let _ = mark_peer_initialized;
}

impl OptionId {
    #[inline]
    pub(super) fn get_fast(self) -> i64 {
        #[cfg(feature = "bench-diagnostics")]
        crate::allocator::bench_diagnostics::option_read(self);
        option_value_load(self)
    }

    pub(super) fn get<P: Pal>(self) -> i64 {
        let spec = option_spec(self);
        if option_init_load(self) == OptionInit::Uninit {
            // Parse environment variables outside the lock before publishing
            // `Defaulted`/`Initialized`, so concurrent readers never observe an
            // in-flight default and an explicit `OptionId::set` is never clobbered.
            let parsed = parse_option_from_env::<P>(spec);
            if !matches!(parsed.parsed, ParsedOptionValue::Uninit) {
                let won = {
                    let _lock = OPTIONS_LOCK.lock::<P>();
                    if option_init_load(self) != OptionInit::Uninit {
                        false
                    } else {
                        match parsed.parsed {
                            ParsedOptionValue::Initialized(value) => {
                                set_option_locked(self, value, false)
                            }
                            ParsedOptionValue::Defaulted => {
                                // A guarded bound that its peer's environment
                                // value clamped keeps the clamp (see
                                // `set_option_locked`): the range never inverts.
                                let default = spec.default_for::<P>();
                                let value = match self {
                                    #[cfg(feature = "guarded")]
                                    OptionId::GuardedMax => {
                                        default.max(option_value_load(OptionId::GuardedMin))
                                    }
                                    #[cfg(feature = "guarded")]
                                    OptionId::GuardedMin => {
                                        default.min(option_value_load(OptionId::GuardedMax))
                                    }
                                    _ => default,
                                };
                                option_value_store(self, value);
                                option_init_store(self, OptionInit::Defaulted);
                            }
                            ParsedOptionValue::Uninit => unreachable!(),
                        }
                        true
                    }
                };

                if won && parsed.invalid_env {
                    warning_message::<P>(format_args!(
                        "environment option rimalloc_{} has an invalid value.\n",
                        option_spec(self).name,
                    ));
                }
            } else {
                // Still preloading before env init: return platform default.
                return spec.default_for::<P>();
            }
        }

        option_value_load(self)
    }

    pub(super) fn get_clamp<P: Pal>(self, min: i64, max: i64) -> i64 {
        self.get::<P>().clamp(min, max)
    }

    pub(super) fn get_size<P: Pal>(self) -> usize {
        let x = self.get::<P>();
        if x <= 0 {
            0
        } else {
            (x as usize).min(MAX_ALLOC_SIZE)
        }
    }

    pub(crate) fn set<P: Pal>(self, value: i64) {
        alloc_debug_assert!(
            option_spec(self).lifetime != OptionLifetime::InitOnce || !is_process_initialized(),
            "cannot mutate InitOnce option after process initialization"
        );
        let _lock = OPTIONS_LOCK.lock::<P>();
        set_option_locked(self, value, true);
    }

    #[inline]
    pub(super) fn is_enabled<P: Pal>(self) -> bool {
        self.get::<P>() != 0
    }

    #[inline]
    pub(crate) fn set_enabled<P: Pal>(self, enable: bool) {
        self.set::<P>(i64::from(enable));
    }
}

/// Test-only scope for changing process-global options. Holding one serializes the tests that
/// change them; dropping it puts every option set through it, and that option's clamped peer,
/// back as it was, initialization state included.
pub struct OptionOverrides<P: Pal> {
    saved: [(i64, u8); OptionId::COUNT],
    changed: u64,
    _serial: crate::internal::atomic::AllocLockGuard<'static, P>,
}

impl<P: Pal> OptionOverrides<P> {
    pub fn lock() -> Self {
        static SERIAL: crate::internal::atomic::AllocLock =
            crate::internal::atomic::AllocLock::new();
        const { assert!(OptionId::COUNT <= u64::BITS as usize) };
        let serial = SERIAL.lock::<P>();
        let _lock = OPTIONS_LOCK.lock::<P>();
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

    pub fn set(&mut self, option: OptionId, value: i64) {
        let bit = 1 << option.index();
        #[cfg(feature = "guarded")]
        {
            // Setting one guarded bound can move the other (`set_option_locked`).
            let peers = (1 << OptionId::GuardedMin.index()) | (1 << OptionId::GuardedMax.index());
            self.changed |= if bit & peers != 0 { peers } else { bit };
        }
        #[cfg(not(feature = "guarded"))]
        {
            self.changed |= bit;
        }
        // Call `set_option_locked` directly so tests may override `InitOnce`
        // options without tripping the production post-init assertion.
        let _lock = OPTIONS_LOCK.lock::<P>();
        set_option_locked(option, value, true);
    }

    pub fn set_enabled(&mut self, option: OptionId, enable: bool) {
        self.set(option, i64::from(enable));
    }
}

impl<P: Pal> Drop for OptionOverrides<P> {
    fn drop(&mut self) {
        let _lock = OPTIONS_LOCK.lock::<P>();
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
    #[cfg(any(feature = "guarded", not(miri)))]
    type P = crate::test_pal::TestPal;

    #[test]
    fn parse_bool_option_accepts_canonical_words_and_empty_only() {
        for truthy in ["", "  ", "1", "true", "TRUE", " yes ", "On"] {
            assert_eq!(parse_option_value(truthy, OptionKind::Bool), Some(1));
        }
        for falsy in ["0", "false", "FALSE", " no ", "Off"] {
            assert_eq!(parse_option_value(falsy, OptionKind::Bool), Some(0));
        }
        for invalid in ["2", "-1", "yesno", "10", "true!"] {
            assert_eq!(parse_option_value(invalid, OptionKind::Bool), None);
        }
    }

    #[test]
    fn parse_signed_and_unsigned_reject_bool_words_and_clamp_bounds() {
        let signed = OptionKind::Signed { min: -1, max: 32 };
        assert_eq!(parse_option_value("", signed), None);
        assert_eq!(parse_option_value("true", signed), None);
        assert_eq!(parse_option_value("on", signed), None);
        assert_eq!(parse_option_value(" -5 ", signed), Some(-1));
        assert_eq!(parse_option_value("+50", signed), Some(32));
        assert_eq!(parse_option_value("0", signed), Some(0));
        assert_eq!(
            parse_option_value("-99999999999999999999999", signed),
            Some(-1)
        );
        assert_eq!(
            parse_option_value("99999999999999999999999", signed),
            Some(32)
        );
        assert_eq!(parse_option_value("12K", signed), None);

        let full_signed = OptionKind::Signed {
            min: i64::MIN,
            max: i64::MAX,
        };
        assert_eq!(
            parse_option_value("-9223372036854775808", full_signed),
            Some(i64::MIN)
        );
        assert_eq!(
            parse_option_value("-9223372036854775807", full_signed),
            Some(i64::MIN + 1)
        );
        assert_eq!(
            parse_option_value("-9223372036854775809", full_signed),
            Some(i64::MIN)
        );
        assert_eq!(
            parse_option_value("9223372036854775807", full_signed),
            Some(i64::MAX)
        );
        assert_eq!(
            parse_option_value("9223372036854775808", full_signed),
            Some(i64::MAX)
        );

        let unsigned = OptionKind::Unsigned {
            min: 1000,
            max: 1_000_000,
        };
        assert_eq!(parse_option_value("", unsigned), None);
        assert_eq!(parse_option_value("true", unsigned), None);
        assert_eq!(parse_option_value("-1", unsigned), None);
        assert_eq!(parse_option_value("+1000", unsigned), None);
        assert_eq!(parse_option_value("0", unsigned), Some(1000));
        assert_eq!(parse_option_value(" 5000 ", unsigned), Some(5000));
        assert_eq!(
            parse_option_value("99999999999999999999999", unsigned),
            Some(1_000_000)
        );

        // `generic_collect` keeps C's `1..=1_000_000` range.
        let generic_collect = option_spec(OptionId::GenericCollect).kind;
        assert_eq!(parse_option_value("1", generic_collect), Some(1));
        assert_eq!(parse_option_value("0", generic_collect), Some(1));
        assert_eq!(parse_option_value("999", generic_collect), Some(999));
    }

    #[test]
    fn parse_bytes_option_uses_bytes_and_rejects_malformed_suffixes() {
        let bytes = OptionKind::Bytes {
            max: MAX_ALLOC_SIZE,
        };
        assert_eq!(parse_option_value("", bytes), None);
        assert_eq!(parse_option_value("true", bytes), None);
        assert_eq!(parse_option_value("on", bytes), None);
        assert_eq!(parse_option_value("-5", bytes), None);
        assert_eq!(parse_option_value("10ib", bytes), None);
        assert_eq!(parse_option_value("10bb", bytes), None);
        assert_eq!(parse_option_value("10ki", bytes), None);
        assert_eq!(parse_option_value("10€", bytes), None);
        assert_eq!(parse_option_value("10K€", bytes), None);
        assert_eq!(parse_option_value("10aé", bytes), None);

        assert_eq!(parse_option_value("0", bytes), Some(0));
        assert_eq!(parse_option_value("1", bytes), Some(1));
        assert_eq!(parse_option_value(" 16B ", bytes), Some(16));
        assert_eq!(parse_option_value("1K", bytes), Some(KIB as i64));
        assert_eq!(parse_option_value("1KB", bytes), Some(KIB as i64));
        assert_eq!(parse_option_value("1KiB", bytes), Some(KIB as i64));
        assert_eq!(parse_option_value("10kib", bytes), Some((10 * KIB) as i64));
        assert_eq!(parse_option_value("2M", bytes), Some((2 * MIB) as i64));
        assert_eq!(parse_option_value("2MB", bytes), Some((2 * MIB) as i64));
        assert_eq!(parse_option_value("2MiB", bytes), Some((2 * MIB) as i64));
        assert_eq!(parse_option_value("1G", bytes), Some(GIB as i64));
        assert_eq!(parse_option_value("1GiB", bytes), Some(GIB as i64));
        let tib = ((GIB as u64) * (KIB as u64)).min(MAX_ALLOC_SIZE as u64) as i64;
        assert_eq!(parse_option_value("1T", bytes), Some(tib));
        assert_eq!(parse_option_value("1TB", bytes), Some(tib));
        assert_eq!(parse_option_value("1TiB", bytes), Some(tib));
        assert_eq!(
            parse_option_value("18446744073709551616", bytes),
            Some(MAX_ALLOC_SIZE as i64)
        );
        assert_eq!(
            parse_option_value("18446744073709551616K", bytes),
            Some(MAX_ALLOC_SIZE as i64)
        );
    }

    #[test]
    fn parse_enum_option_accepts_named_and_numeric_values_and_rejects_out_of_domain() {
        let eager = OptionKind::Enum(EAGER_COMMIT_VALUES);
        assert_eq!(parse_option_value("never", eager), Some(0));
        assert_eq!(parse_option_value("0", eager), Some(0));
        assert_eq!(parse_option_value("ALWAYS", eager), Some(1));
        assert_eq!(parse_option_value("1", eager), Some(1));
        assert_eq!(parse_option_value(" auto ", eager), Some(2));
        assert_eq!(parse_option_value("2", eager), Some(2));
        assert_eq!(parse_option_value("3", eager), None);
        assert_eq!(parse_option_value("", eager), None);

        let thp = OptionKind::Enum(THP_VALUES);
        assert_eq!(parse_option_value("off", thp), Some(0));
        assert_eq!(parse_option_value("on", thp), Some(1));
        assert_eq!(parse_option_value("huge_purge", thp), Some(2));
        assert_eq!(parse_option_value("2", thp), Some(2));
        assert_eq!(parse_option_value("3", thp), None);

        let reclaim = OptionKind::Enum(PAGE_RECLAIM_VALUES);
        assert_eq!(parse_option_value("disabled", reclaim), Some(-1));
        assert_eq!(parse_option_value("-1", reclaim), Some(-1));
        assert_eq!(parse_option_value("same_thread", reclaim), Some(0));
        assert_eq!(parse_option_value("cross_thread", reclaim), Some(1));
        assert_eq!(parse_option_value("2", reclaim), None);
        assert_eq!(parse_option_value("-2", reclaim), None);

        let commit = OptionKind::Enum(PAGE_COMMIT_VALUES);
        assert_eq!(parse_option_value("never", commit), Some(0));
        assert_eq!(parse_option_value("always", commit), Some(1));
        assert_eq!(parse_option_value("unless_overcommit", commit), Some(2));
        assert_eq!(parse_option_value("3", commit), None);
    }

    #[cfg(feature = "guarded")]
    #[test]
    fn env_init_clamp_preserves_uninit_peer_for_guarded_bounds() {
        // Setting either bound through the guard has it restore both.
        let mut options = OptionOverrides::<P>::lock();
        options.set(OptionId::GuardedMin, 0);
        let _lock = OPTIONS_LOCK.lock::<P>();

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

    /// A bound clamped by its peer's environment value, and then defaulted
    /// because its own variable is unset, keeps the clamp.
    #[cfg(feature = "guarded")]
    #[test]
    fn defaulting_a_guarded_bound_keeps_its_peer_clamp() {
        crate::Allocator::<P>::new().init();
        if std::env::var_os("RIMALLOC_GUARDED_MAX").is_some()
            || std::env::var_os("RIMALLOC_GUARDED_MIN").is_some()
        {
            return;
        }
        // Setting either bound through the guard has it restore both.
        let mut options = OptionOverrides::<P>::lock();
        options.set(OptionId::GuardedMin, 0);
        let two_gib = (2 * GIB) as i64;
        {
            let _lock = OPTIONS_LOCK.lock::<P>();
            option_value_store(OptionId::GuardedMax, GIB as i64);
            option_init_store(OptionId::GuardedMax, OptionInit::Uninit);
            // What reading `RIMALLOC_GUARDED_MIN=2GiB` does.
            set_option_locked(OptionId::GuardedMin, two_gib, false);
            assert_eq!(option_init_load(OptionId::GuardedMax), OptionInit::Uninit);
        }
        assert_eq!(OptionId::GuardedMax.get::<P>(), two_gib);
        assert_eq!(
            option_init_load(OptionId::GuardedMax),
            OptionInit::Defaulted
        );
        assert_eq!(OptionId::GuardedMin.get::<P>(), two_gib);

        // The other direction: a small maximum from the environment pulls an
        // unset minimum down with it.
        {
            let _lock = OPTIONS_LOCK.lock::<P>();
            option_value_store(OptionId::GuardedMin, 0);
            option_init_store(OptionId::GuardedMin, OptionInit::Uninit);
            option_value_store(OptionId::GuardedMax, 4096);
            option_init_store(OptionId::GuardedMax, OptionInit::Initialized);
        }
        assert_eq!(OptionId::GuardedMin.get::<P>(), 0);
        assert_eq!(OptionId::GuardedMax.get::<P>(), 4096);
    }

    /// Property test: `parse_option_value` must never panic on arbitrary UTF-8 inputs
    /// across all `OptionKind` variants and must enforce every kind's output bounds.
    #[test]
    fn prop_parse_option_value_never_panics_on_arbitrary_utf8_and_enforces_bounds() {
        use rand::rngs::StdRng;
        use rand::{Rng, SeedableRng};

        let alphabet = [
            "0",
            "1",
            "2",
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
            "true",
            "off",
            "auto",
            "é",
            "€",
            "🦀",
            "x",
            "999999999999999999999999",
        ];
        let iters = if cfg!(miri) { 48 } else { 512 };
        let mut rng = StdRng::seed_from_u64(0x0971_0001);
        let bytes_kind = OptionKind::Bytes {
            max: MAX_ALLOC_SIZE,
        };
        let signed_kind = OptionKind::Signed { min: -1, max: 32 };
        let unsigned_kind = OptionKind::Unsigned {
            min: 1000,
            max: 1_000_000,
        };
        let enum_kind = OptionKind::Enum(PAGE_RECLAIM_VALUES);
        for _ in 0..iters {
            let parts = rng.gen_range(0..=5usize);
            let mut s = std::string::String::new();
            for _ in 0..parts {
                s.push_str(alphabet[rng.gen_range(0..alphabet.len())]);
            }
            if let Some(val) = parse_option_value(&s, OptionKind::Bool) {
                assert!(val == 0 || val == 1, "out-of-bounds Bool {val} for {s:?}");
            }
            if let Some(val) = parse_option_value(&s, signed_kind) {
                assert!(
                    (-1..=32).contains(&val),
                    "out-of-bounds Signed {val} for {s:?}"
                );
            }
            if let Some(val) = parse_option_value(&s, unsigned_kind) {
                assert!(
                    (1000..=1_000_000).contains(&val),
                    "out-of-bounds Unsigned {val} for {s:?}"
                );
            }
            if let Some(val) = parse_option_value(&s, bytes_kind) {
                assert!(
                    (0..=MAX_ALLOC_SIZE as i64).contains(&val),
                    "out-of-bounds Bytes {val} for {s:?}"
                );
            }
            if let Some(val) = parse_option_value(&s, enum_kind) {
                assert!(
                    (-1..=1).contains(&val),
                    "out-of-bounds Enum {val} for {s:?}"
                );
            }
        }
    }

    #[cfg(not(miri))]
    #[test]
    fn env_reads_rimalloc_prefix_only_and_warns_on_invalid_values() {
        const CHILD_ENV: &str = "RIMALLOC_ENV_PREFIX_CHILD";
        const TEST_NAME: &str = "allocator::options::storage::tests::env_reads_rimalloc_prefix_only_and_warns_on_invalid_values";

        if std::env::var_os(CHILD_ENV).is_some() {
            // 1. `RIMALLOC_*` values parse (including empty bool and named enum).
            assert_eq!(OptionId::ShowStats.get::<P>(), 1);
            assert_eq!(OptionId::PageReclaimOnFree.get::<P>(), 1);
            // 2. Invalid, empty non-bool, and overlong `RIMALLOC_*` values use defaults
            //    and emit invalid-value warnings rather than truncating or misparsing.
            assert_eq!(OptionId::PurgeDelay.get::<P>(), 1000);
            assert_eq!(OptionId::MaxErrors.get::<P>(), 32);
            assert_eq!(OptionId::DisallowOsAlloc.get::<P>(), 0);
            // 3. `MIMALLOC_*` variables are ignored (default `os_tag` is 100).
            assert_eq!(OptionId::OsTag.get::<P>(), 100);
            crate::allocator::options::post_init::<P>();
            return;
        }

        let current_exe = std::env::current_exe().expect("current test executable path");
        let mut cmd = std::process::Command::new(current_exe);
        for (key, _) in std::env::vars_os() {
            if key.to_str().is_some_and(|k| {
                let upper = k.to_ascii_uppercase();
                upper.starts_with("RIMALLOC_") || upper.starts_with("MIMALLOC_")
            }) {
                cmd.env_remove(key);
            }
        }
        let overlong_false = format!("{}false", " ".repeat(ENV_BUF_LEN));
        let output = cmd
            .arg("--exact")
            .arg(TEST_NAME)
            .arg("--nocapture")
            .env(CHILD_ENV, "1")
            .env("RIMALLOC_SHOW_ERRORS", "1")
            .env("RIMALLOC_SHOW_STATS", "")
            .env("RIMALLOC_PAGE_RECLAIM_ON_FREE", "cross_thread")
            .env("RIMALLOC_PURGE_DELAY", "bogus")
            .env("RIMALLOC_MAX_ERRORS", "")
            .env("RIMALLOC_DISALLOW_OS_ALLOC", overlong_false)
            .env("MIMALLOC_PURGE_DELAY", "500")
            .env("MIMALLOC_OS_TAG", "42")
            .output()
            .expect("run env prefix child process");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "env prefix child failed: {stderr}");
        for expected in [
            "environment option rimalloc_purge_delay has an invalid value.",
            "environment option rimalloc_max_errors has an invalid value.",
            "environment option rimalloc_disallow_os_alloc has an invalid value.",
        ] {
            assert!(
                stderr.contains("rimalloc: warning:") && stderr.contains(expected),
                "expected warning `{expected}`, got: {stderr}"
            );
        }
        assert!(
            !stderr.contains("mimalloc_"),
            "ignored MIMALLOC_* variables must not emit warnings: {stderr}"
        );
    }
}
