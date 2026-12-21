//! Thread-local slots in `pthread` keys, for a C library whose loader gives a
//! library opened at run time no initial-exec thread-local storage (Android's
//! bionic). Each slot is a key created on its first non-null write; the C
//! library keeps key values in the thread control block, so reads and writes
//! do not allocate.

use core::arch::asm;
use core::num::NonZeroUsize;

#[path = "lazy_key.rs"]
mod lazy_key;

use lazy_key::LazyKey;

use crate::pal::contract::{self, ThreadSlot};

static KEYS: [LazyKey; ThreadSlot::COUNT] = [const { LazyKey::new() }; ThreadSlot::COUNT];

pub(crate) struct Tls;

// SAFETY: bionic keeps pthread key values in the TCB without allocating on
// get/set; `tpidr_el0` is unique per live thread and pointer-aligned.
unsafe impl contract::Tls for Tls {
    const INIT_AS_NULL: bool = true;
    const LAZY_COLD_SLOTS: bool = true;

    #[inline(always)]
    fn get<const SLOT: usize>() -> *mut u8 {
        KEYS[SLOT].get()
    }

    #[inline(always)]
    fn set<const SLOT: usize>(value: *mut u8) {
        KEYS[SLOT].set(value);
    }

    #[inline(always)]
    fn slot_exists<const SLOT: usize>() -> bool {
        KEYS[SLOT].exists()
    }

    fn process_done() {
        for key in &KEYS {
            key.delete();
        }
    }

    /// The thread pointer.
    #[cfg(target_arch = "aarch64")]
    #[inline(always)]
    fn thread_id() -> NonZeroUsize {
        let tid: usize;
        // SAFETY: reading the thread pointer register has no preconditions and
        // yields the aligned, non-null thread control block address.
        unsafe {
            asm!(
                "mrs {tid}, tpidr_el0",
                tid = out(reg) tid,
                options(nomem, nostack, preserves_flags),
            );
            NonZeroUsize::new_unchecked(tid)
        }
    }
}
