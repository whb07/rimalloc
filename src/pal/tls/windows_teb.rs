//! Windows thread-local slots, read straight from the thread environment
//! block.
//!
//! Each of the five words is a `TlsAlloc` index, allocated up front for the
//! hot slots and on first non-null write for the cold slots. Reads and writes
//! access the TEB's `TlsSlots` array (or an already-allocated expansion array)
//! directly without calling into the system, falling back to `TlsSetValue`
//! only to allocate the expansion array on a thread's first non-null write to
//! an expansion index. The thread id is the TEB's address, as in upstream
//! mimalloc.

use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::{AtomicU32, Ordering};

use super::sys;
use crate::pal::contract::{self, ThreadSlot};
use crate::types::ThreadId;

/// The `TlsAlloc` index of each slot; `TLS_OUT_OF_INDEXES` until first written.
static INDEX: [AtomicU32; ThreadSlot::COUNT] =
    [const { AtomicU32::new(sys::TLS_OUT_OF_INDEXES) }; ThreadSlot::COUNT];

/// The index of `slot`, allocating it on first use. `TLS_OUT_OF_INDEXES` if
/// the process has none left.
#[cold]
#[inline(never)]
fn allocate_index(slot: usize) -> u32 {
    // SAFETY: `TlsAlloc` and `TlsFree` have no preconditions.
    unsafe {
        let index = sys::TlsAlloc();
        if index == sys::TLS_OUT_OF_INDEXES {
            return index;
        }
        match INDEX[slot].compare_exchange(
            sys::TLS_OUT_OF_INDEXES,
            index,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => index,
            Err(winner) => {
                // Another thread allocated this slot's index first.
                let _ = sys::TlsFree(index);
                winner
            }
        }
    }
}

/// Returns a pointer to the calling thread's storage word for `index`, or null
/// if `index` is out of range or lives in an expansion array that this thread
/// has not yet allocated.
///
/// # Safety
///
/// The calling thread must have a live TEB.
#[inline(always)]
unsafe fn teb_slot_ptr(index: u32) -> *mut *mut c_void {
    if index < sys::TLS_DIRECT_SLOTS {
        // SAFETY: `index < 64` is within the TEB's direct `TlsSlots` array.
        unsafe {
            sys::teb()
                .add(sys::TEB_TLS_SLOTS)
                .cast::<*mut c_void>()
                .add(index as usize)
        }
    } else if index < sys::TLS_DIRECT_SLOTS + sys::TLS_EXPANSION_SLOTS {
        // SAFETY: `TlsExpansionSlots` is either null or a 1024-entry array.
        let expansion = unsafe {
            sys::teb()
                .add(sys::TEB_TLS_EXPANSION_SLOTS)
                .cast::<*mut *mut c_void>()
                .read()
        };
        if expansion.is_null() {
            ptr::null_mut()
        } else {
            // SAFETY: `index - 64 < 1024`.
            unsafe { expansion.add((index - sys::TLS_DIRECT_SLOTS) as usize) }
        }
    } else {
        ptr::null_mut()
    }
}

pub(crate) struct Tls;

impl contract::Tls for Tls {
    const INIT_AS_NULL: bool = true;
    const LAZY_COLD_SLOTS: bool = true;

    /// Allocates the hot-path TLS indices up front during process attach so
    /// first use and thread teardown never need `TlsAlloc` for them.
    fn process_init() {
        for slot in [ThreadSlot::THEAP_DEFAULT, ThreadSlot::THEAP_CACHED] {
            if INDEX[slot].load(Ordering::Acquire) == sys::TLS_OUT_OF_INDEXES {
                let _ = allocate_index(slot);
            }
        }
    }

    fn slot_exists<const SLOT: usize>() -> bool {
        const {
            assert!(SLOT < ThreadSlot::COUNT, "ThreadSlot index out of range");
        }
        INDEX[SLOT].load(Ordering::Acquire) != sys::TLS_OUT_OF_INDEXES
    }

    fn process_done() {
        for index in &INDEX {
            let index = index.swap(sys::TLS_OUT_OF_INDEXES, Ordering::AcqRel);
            if index != sys::TLS_OUT_OF_INDEXES {
                // SAFETY: `index` came from `TlsAlloc` and is freed once.
                let _ = unsafe { sys::TlsFree(index) };
            }
        }
    }

    #[inline(always)]
    fn get<const SLOT: usize>() -> *mut c_void {
        const {
            assert!(SLOT < ThreadSlot::COUNT, "ThreadSlot index out of range");
        }
        // Acquire pairs with `allocate_index`'s AcqRel CAS so any prior
        // `TlsFree` zeroing of a recycled slot happens before our TEB read.
        let index = INDEX[SLOT].load(Ordering::Acquire);
        // SAFETY: the calling thread has a live TEB; a non-null slot pointer
        // refers to this thread's own TLS word.
        unsafe {
            let slot = teb_slot_ptr(index);
            if slot.is_null() {
                ptr::null_mut()
            } else {
                slot.read()
            }
        }
    }

    #[inline]
    fn set<const SLOT: usize>(value: *mut c_void) {
        const {
            assert!(SLOT < ThreadSlot::COUNT, "ThreadSlot index out of range");
        }
        let mut index = INDEX[SLOT].load(Ordering::Acquire);
        if index == sys::TLS_OUT_OF_INDEXES {
            if value.is_null() {
                return;
            }
            index = allocate_index(SLOT);
            if index == sys::TLS_OUT_OF_INDEXES {
                return;
            }
        }
        // SAFETY: the calling thread has a live TEB. Writing direct TEB slots
        // (and already-allocated expansion slots) avoids `TlsSetValue` locking
        // and heap allocation on hot paths and during thread teardown.
        unsafe {
            let slot = teb_slot_ptr(index);
            if !slot.is_null() {
                slot.write(value);
                return;
            }
            if value.is_null() {
                // An unallocated expansion array already reads as null;
                // never allocate it just to store null during teardown.
                return;
            }
            // Only reached on a thread's first non-null write to an expansion
            // slot (`index >= 64`) when `TlsExpansionSlots` is not yet allocated.
            let _ = sys::TlsSetValue(index, value);
        }
    }

    #[inline(always)]
    fn thread_id() -> ThreadId {
        // SAFETY: the Windows TEB is non-null and page-aligned, so its address
        // exceeds 1 with its low two bits clear.
        unsafe { ThreadId::new_unchecked(sys::teb() as usize) }
    }
}
