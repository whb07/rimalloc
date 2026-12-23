//! The first thing a process does with the allocator may be a call that needs
//! the platform's page size or an option, before anything has initialized. Each
//! case here is the first call of a process of its own, on a platform whose
//! page size and option defaults differ from the built-in ones.

#![cfg(all(unix, not(miri)))]

use core::ffi::CStr;
use core::ptr::NonNull;
use std::os::unix::ffi::OsStrExt as _;
use std::process::Command;

use rimalloc_core::{
    __raw, Allocator, Config, MemConfig, Memory, MemorySource, OptionDefaults, OsAlloc,
    OsAllocRequest, OsError, Services, Stats,
};

#[path = "support/pal_embedder.rs"]
mod embedder;

const PAGE: usize = 64 * 1024;
const MIB: usize = 1024 * 1024;
const MAX_OBJECT: usize = 3 * MIB;

struct BigPages;

// SAFETY: as `PosixMemory`, with every mapping aligned to the larger page.
unsafe impl Memory for BigPages {
    const SOURCE: MemorySource = MemorySource::Committed;
    const FOREIGN_POINTERS: bool = true;
    const ADDRESS_BASE: bool = false;
    const OPTION_DEFAULTS: OptionDefaults = OptionDefaults::DEFAULT
        .with_arena_reserve(32 * MIB)
        .with_arena_max_object_size(MAX_OBJECT)
        .with_allow_thp(true);

    fn mem_config() -> MemConfig {
        MemConfig::new(PAGE, PAGE, MemConfig::DEFAULT.virtual_address_bits())
    }

    unsafe fn alloc(req: OsAllocRequest) -> Result<OsAlloc, OsError> {
        let size = req.size.get();
        assert!(size.is_multiple_of(PAGE), "{size:#x} is not whole pages");
        let align = req.try_alignment.get().max(PAGE);
        Ok(OsAlloc {
            ptr: embedder::os_alloc(size, align).ok_or(OsError::ENOMEM)?,
            is_large: false,
            is_zero: true,
        })
    }

    embedder::forward_memory!(embedder::PosixMemory: free, commit, decommit, reset, protect);
}

struct EnvServices;

// SAFETY: `abort` never returns, and nothing here uses the allocator.
unsafe impl Services for EnvServices {
    fn abort() -> ! {
        embedder::abort()
    }

    fn write_stderr(msg: &[u8]) {
        embedder::diagnostic(msg);
    }

    fn getenv(name: &CStr, buf: &mut [u8]) -> Result<Option<usize>, ()> {
        let name = name.to_str().map_err(|_| ())?.to_ascii_uppercase();
        let Some(value) = std::env::var_os(name) else {
            return Ok(None);
        };
        let value = value.as_bytes();
        buf.get_mut(..value.len()).ok_or(())?.copy_from_slice(value);
        Ok(Some(value.len()))
    }
}

type P = embedder::PosixPal<BigPages, EnvServices>;

static ALLOC: Allocator<P> = Allocator::new();

/// Allocates and checks one aligned block.
fn aligned(size: usize, align: usize) {
    let p = ALLOC.alloc_aligned_raw(size, align).expect("host memory");
    assert!(p.addr().get().is_multiple_of(align), "{p:p} for {align:#x}");
    // SAFETY: the block is live, `size` bytes, and freed once.
    unsafe {
        p.as_ptr().write_bytes(1, size);
        ALLOC.free_raw(Some(p));
    }
}

/// Runs `first` as the first use of the allocator in a new process, on its main
/// test thread, and returns what that process wrote to stderr.
fn first_call(name: &str, env: &[(&str, &str)], first: fn()) -> String {
    const CHILD: &str = "PAL_EARLY_READS_CHILD";
    if std::env::var_os(CHILD).is_some() {
        first();
        // The allocator works after it.
        aligned(100, 64);
        return String::new();
    }
    let mut command = Command::new(std::env::current_exe().expect("test binary"));
    for (key, _) in std::env::vars_os() {
        if key.as_bytes().starts_with(b"RIMALLOC_") {
            command.env_remove(key);
        }
    }
    let output = command
        .env(CHILD, "1")
        .envs(env.iter().copied())
        .args(["--exact", name, "--nocapture"])
        .output()
        .expect("spawn child");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.success(),
        "{name}: {}\n{stderr}",
        output.status
    );
    stderr
}

#[test]
fn an_aligned_allocation_comes_first() {
    // One page aligned, and large enough to be sized in whole pages.
    first_call("an_aligned_allocation_comes_first", &[], || {
        aligned(5 * MIB + 1, PAGE);
    });
}

#[test]
fn a_page_multiple_aligned_below_the_page_comes_first() {
    // Naturally aligned only if the page size were the built-in 4 KiB.
    first_call(
        "a_page_multiple_aligned_below_the_page_comes_first",
        &[],
        || aligned(5 * MIB + 4096, 4096),
    );
}

#[test]
fn the_rounded_size_comes_first() {
    first_call("the_rounded_size_comes_first", &[], || {
        let size = __raw::page::bins::rounded_alloc_size::<P>(5 * MIB + 1);
        assert!(size > 5 * MIB && size.is_multiple_of(PAGE), "{size:#x}");
    });
}

#[test]
fn the_page_size_comes_first() {
    first_call("the_page_size_comes_first", &[], || {
        assert_eq!(__raw::os::load_mem_config::<P>().page_size(), PAGE);
    });
}

#[test]
fn platform_defaults_are_read_first() {
    first_call("platform_defaults_are_read_first", &[], || {
        assert_eq!(Config::<P>::arena_max_object_size(), MAX_OBJECT);
        assert!(Config::<P>::allow_thp());
        assert_eq!(Config::<P>::purge_delay_ms(), 1000);
    });
}

#[test]
fn the_environment_is_read_first() {
    first_call(
        "the_environment_is_read_first",
        &[
            ("RIMALLOC_PURGE_DELAY", "77"),
            ("RIMALLOC_ALLOW_THP", "0"),
            ("RIMALLOC_SHOW_STATS", "1"),
        ],
        || {
            let check = || {
                assert_eq!(Config::<P>::purge_delay_ms(), 77);
                assert!(!Config::<P>::allow_thp());
                assert!(Config::<P>::show_stats_on_exit());
            };
            check();
            ALLOC.init();
            check();
        },
    );
}

#[test]
fn a_setting_made_first_wins_over_the_environment() {
    first_call(
        "a_setting_made_first_wins_over_the_environment",
        &[("RIMALLOC_PURGE_DELAY", "77"), ("RIMALLOC_ALLOW_THP", "1")],
        || {
            Config::<P>::set_purge_delay_ms(5);
            Config::<P>::set_allow_thp(false);
            assert_eq!(Config::<P>::purge_delay_ms(), 5);
            ALLOC.init();
            assert_eq!(Config::<P>::purge_delay_ms(), 5);
            assert!(!Config::<P>::allow_thp());
        },
    );
}

#[test]
fn collecting_or_reading_statistics_comes_first() {
    first_call("collecting_or_reading_statistics_comes_first", &[], || {
        assert_eq!(Stats::capture::<P>().reserved_bytes, 0);
        ALLOC.collect(true);
        assert!(!ALLOC.owns(NonNull::<u64>::dangling().as_ptr().cast()));
    });
}

/// One warning for each invalid value, however often the options are read
/// before and after initialization, and none if the environment turns them off.
#[test]
fn an_invalid_value_is_reported_once() {
    const NAME: &str = "an_invalid_value_is_reported_once";
    let first = || {
        for _ in 0..3 {
            assert_eq!(Config::<P>::purge_delay_ms(), 1000);
        }
        ALLOC.init();
        assert_eq!(Config::<P>::purge_delay_ms(), 1000);
    };
    let invalid = ("RIMALLOC_PURGE_DELAY", "soon");
    let warnings = |stderr: &str| {
        stderr
            .matches("rimalloc_purge_delay has an invalid")
            .count()
    };
    let shown = first_call(NAME, &[invalid, ("RIMALLOC_SHOW_ERRORS", "1")], first);
    if std::env::var_os("PAL_EARLY_READS_CHILD").is_some() {
        return;
    }
    assert_eq!(warnings(&shown), 1, "{shown}");
    for off in [
        ("RIMALLOC_SHOW_ERRORS", "0"),
        ("RIMALLOC_MAX_WARNINGS", "0"),
    ] {
        let hidden = first_call(NAME, &[invalid, ("RIMALLOC_SHOW_ERRORS", "1"), off], first);
        assert_eq!(warnings(&hidden), 0, "{off:?}: {hidden}");
    }
}
