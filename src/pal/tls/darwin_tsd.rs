//! Darwin thread-specific data.
//!
//! The two hot slots are fixed entries of the per-thread TSD array, as upstream
//! mimalloc uses on macOS: slots 108 and 109, reserved for the retired
//! Objective-C collector. The cold slots are `pthread` keys created on first
//! use. Unlike Mach-O thread-local variables, neither path calls back into
//! `malloc` during thread startup or after dyld's `_tlv_exit` in teardown.

use core::arch::asm;
use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::{AtomicU64, Ordering};

use super::sys;
use crate::pal::contract::{self, ThreadSlot};
use crate::types::mi_threadid_t;

const TSD_SLOT_PTHREAD_SELF: usize = 0;
const TSD_SLOT_THEAP_DEFAULT: usize = 108;
const TSD_SLOT_THEAP_CACHED: usize = 109;

/// Reads entry `SLOT` of the calling thread's TSD array.
#[inline(always)]
fn tsd_get<const SLOT: usize>() -> *mut c_void {
    let value: *mut c_void;
    #[cfg(target_arch = "aarch64")]
    // SAFETY: TPIDRRO_EL0, with the low CPU-number bits cleared, holds the
    // current thread's TSD array, and every Darwin slot index is in bounds.
    unsafe {
        asm!(
            "mrs {value}, tpidrro_el0",
            "bic {value}, {value}, #7",
            "ldr {value}, [{value}, #{offset}]",
            value = out(reg) value,
            offset = const SLOT * size_of::<usize>(),
            options(nostack, preserves_flags, readonly),
        );
    }
    #[cfg(target_arch = "x86_64")]
    // SAFETY: the GS segment base is the current thread's TSD array.
    unsafe {
        asm!(
            "mov {value}, qword ptr gs:[{offset}]",
            value = out(reg) value,
            offset = const SLOT * size_of::<usize>(),
            options(nostack, preserves_flags, readonly),
        );
    }
    value
}

/// Writes entry `SLOT` of the calling thread's TSD array.
#[inline(always)]
fn tsd_set<const SLOT: usize>(value: *mut c_void) {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: as in `tsd_get`; slots 108 and 109 are otherwise unused.
    unsafe {
        asm!(
            "mrs {tsd}, tpidrro_el0",
            "bic {tsd}, {tsd}, #7",
            "str {value}, [{tsd}, #{offset}]",
            tsd = out(reg) _,
            value = in(reg) value,
            offset = const SLOT * size_of::<usize>(),
            options(nostack, preserves_flags),
        );
    }
    #[cfg(target_arch = "x86_64")]
    // SAFETY: as in `tsd_get`.
    unsafe {
        asm!(
            "mov qword ptr gs:[{offset}], {value}",
            value = in(reg) value,
            offset = const SLOT * size_of::<usize>(),
            options(nostack, preserves_flags),
        );
    }
}

/// A `pthread` key created lock-free on the first non-null `set`.
///
/// `pthread_getspecific` and `pthread_setspecific` index the fixed TSD array
/// directly, so they are safe on every thread at any point of its life.
struct LazyKey {
    key: AtomicU64,
}

impl LazyKey {
    const UNINIT: u64 = u64::MAX;
    const INITIALIZING: u64 = u64::MAX - 1;

    const fn new() -> Self {
        Self {
            key: AtomicU64::new(Self::UNINIT),
        }
    }

    #[inline]
    fn exists(&self) -> bool {
        self.key.load(Ordering::Acquire) < Self::INITIALIZING
    }

    #[inline]
    fn get(&self) -> *mut c_void {
        let key = self.key.load(Ordering::Acquire);
        if key >= Self::INITIALIZING {
            return ptr::null_mut();
        }
        // SAFETY: `key` was created by `pthread_key_create` and remains valid.
        unsafe { sys::pthread_getspecific(key) }
    }

    #[inline(never)]
    fn ensure_key(&self) -> Option<u64> {
        loop {
            let key = self.key.load(Ordering::Acquire);
            if key < Self::INITIALIZING {
                return Some(key);
            }
            if key == Self::UNINIT {
                if self
                    .key
                    .compare_exchange(
                        Self::UNINIT,
                        Self::INITIALIZING,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
                {
                    let mut created = Self::UNINIT;
                    // SAFETY: `created` is writable; a `None` destructor keeps
                    // the slot readable during Darwin pthread teardown.
                    let ok = unsafe { sys::pthread_key_create(&raw mut created, None) } == 0
                        && created < Self::INITIALIZING;
                    if ok {
                        self.key.store(created, Ordering::Release);
                        return Some(created);
                    }
                    self.key.store(Self::UNINIT, Ordering::Release);
                    return None;
                }
                continue;
            }
            core::hint::spin_loop();
        }
    }

    #[inline]
    fn set(&self, value: *mut c_void) {
        let key = self.key.load(Ordering::Acquire);
        let key = if key < Self::INITIALIZING {
            key
        } else if value.is_null() {
            return;
        } else {
            let Some(created) = self.ensure_key() else {
                return;
            };
            created
        };
        // SAFETY: `key` is a valid pthread key created by `ensure_key`.
        let _ = unsafe { sys::pthread_setspecific(key, value) };
    }
}

static THEAP_MAIN: LazyKey = LazyKey::new();
static THREAD_LOCALS: LazyKey = LazyKey::new();
static RECURSE: LazyKey = LazyKey::new();

#[inline(always)]
fn cold_key<const SLOT: usize>() -> &'static LazyKey {
    match SLOT {
        ThreadSlot::THEAP_MAIN => &THEAP_MAIN,
        ThreadSlot::THREAD_LOCALS => &THREAD_LOCALS,
        _ => &RECURSE,
    }
}

pub(crate) struct Tls;

impl contract::Tls for Tls {
    const INIT_AS_NULL: bool = true;
    const LAZY_COLD_SLOTS: bool = true;

    #[inline(always)]
    fn get<const SLOT: usize>() -> *mut c_void {
        match SLOT {
            ThreadSlot::THEAP_DEFAULT => tsd_get::<TSD_SLOT_THEAP_DEFAULT>(),
            ThreadSlot::THEAP_CACHED => tsd_get::<TSD_SLOT_THEAP_CACHED>(),
            _ => cold_key::<SLOT>().get(),
        }
    }

    #[inline(always)]
    fn set<const SLOT: usize>(value: *mut c_void) {
        match SLOT {
            ThreadSlot::THEAP_DEFAULT => tsd_set::<TSD_SLOT_THEAP_DEFAULT>(value),
            ThreadSlot::THEAP_CACHED => tsd_set::<TSD_SLOT_THEAP_CACHED>(value),
            _ => cold_key::<SLOT>().set(value),
        }
    }

    #[inline(always)]
    fn slot_exists<const SLOT: usize>() -> bool {
        match SLOT {
            ThreadSlot::THEAP_DEFAULT | ThreadSlot::THEAP_CACHED => true,
            _ => cold_key::<SLOT>().exists(),
        }
    }

    /// The thread's `pthread_t`, which TSD entry 0 holds.
    #[inline(always)]
    fn thread_id() -> mi_threadid_t {
        tsd_get::<TSD_SLOT_PTHREAD_SELF>() as mi_threadid_t
    }
}
