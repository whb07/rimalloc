//! Darwin thread-specific data.
//!
//! The two hot slots are fixed entries of the per-thread TSD array, as upstream
//! mimalloc 3.3.2 uses on macOS: slots 108 and 109 (reserved in Apple's
//! `tsd_private.h` as `__PTK_FRAMEWORK_SWIFT_KEY8/9`, unused by current Swift
//! runtimes; retired ObjC GC used slots 80..89). The cold slots are `pthread`
//! keys created on first use. Unlike Mach-O thread-local variables, neither
//! path calls back into `malloc` during thread startup or after dyld's
//! `_tlv_exit` in teardown.

use core::arch::asm;
use core::num::NonZeroUsize;

#[path = "lazy_key.rs"]
mod lazy_key;

use lazy_key::LazyKey;

use crate::pal::contract::{self, ThreadSlot};

const TSD_SLOT_PTHREAD_SELF: usize = 0;
const TSD_SLOT_THEAP_DEFAULT: usize = 108;
const TSD_SLOT_THEAP_CACHED: usize = 109;

/// Reads entry `SLOT` of the calling thread's TSD array.
#[inline(always)]
fn tsd_get<const SLOT: usize>() -> *mut u8 {
    let value: *mut u8;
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
fn tsd_set<const SLOT: usize>(value: *mut u8) {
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

static THEAP_MAIN: LazyKey = LazyKey::new();
static THREAD_LOCALS: LazyKey = LazyKey::new();
static RECURSE: LazyKey = LazyKey::new();

const _: () = assert!(ThreadSlot::COUNT == 5);

#[inline(always)]
fn cold_key<const SLOT: usize>() -> &'static LazyKey {
    match SLOT {
        ThreadSlot::THEAP_MAIN => &THEAP_MAIN,
        ThreadSlot::THREAD_LOCALS => &THREAD_LOCALS,
        _ => &RECURSE,
    }
}

pub(crate) struct Tls;

// SAFETY: Darwin TSD slots 108/109 and lazy pthread keys move raw words without
// re-entering the allocator; `pthread_t` in TSD slot 0 is unique and aligned.
unsafe impl contract::Tls for Tls {
    const INIT_AS_NULL: bool = true;
    const LAZY_COLD_SLOTS: bool = true;

    #[inline(always)]
    fn get<const SLOT: usize>() -> *mut u8 {
        match SLOT {
            ThreadSlot::THEAP_DEFAULT => tsd_get::<TSD_SLOT_THEAP_DEFAULT>(),
            ThreadSlot::THEAP_CACHED => tsd_get::<TSD_SLOT_THEAP_CACHED>(),
            _ => cold_key::<SLOT>().get(),
        }
    }

    #[inline(always)]
    fn set<const SLOT: usize>(value: *mut u8) {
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

    fn process_done() {
        THEAP_MAIN.delete();
        THREAD_LOCALS.delete();
        RECURSE.delete();
    }

    /// The thread's `pthread_t`, which TSD entry 0 holds.
    #[inline(always)]
    fn thread_id() -> NonZeroUsize {
        let tid = tsd_get::<TSD_SLOT_PTHREAD_SELF>() as usize;
        // SAFETY: Darwin's `pthread_t` pointer in TSD slot 0 is non-null and
        // pointer-aligned (>= 8), so it exceeds 1 with its low two bits clear.
        unsafe { NonZeroUsize::new_unchecked(tid) }
    }
}
