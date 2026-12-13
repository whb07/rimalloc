//! Windows thread-local slots, read straight from the thread environment
//! block.
//!
//! Each of the five words is a `TlsAlloc` index, allocated on the first write
//! to it. A read loads the slot from the TEB's `TlsSlots` array, or from its
//! expansion array for an index past the first 64, without calling into the
//! system; a write goes through `TlsSetValue`. The thread id is the TEB's
//! address, as in upstream mimalloc.

use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::{AtomicU32, Ordering};

use super::sys;
use crate::pal::contract::{self, ThreadSlot};
use crate::types::mi_threadid_t;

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

pub(crate) struct Tls;

impl contract::Tls for Tls {
    const INIT_AS_NULL: bool = true;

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
        let index = INDEX[SLOT].load(Ordering::Relaxed);
        let teb = sys::teb();
        // SAFETY: the TEB is live for the calling thread, and `index` selects
        // one of its 64 direct slots or, when the thread has an expansion
        // array, one of that array's 1024.
        unsafe {
            if index < sys::TLS_DIRECT_SLOTS {
                teb.add(sys::TEB_TLS_SLOTS)
                    .cast::<*mut c_void>()
                    .add(index as usize)
                    .read()
            } else if index < sys::TLS_DIRECT_SLOTS + sys::TLS_EXPANSION_SLOTS {
                let expansion = teb
                    .add(sys::TEB_TLS_EXPANSION_SLOTS)
                    .cast::<*mut *mut c_void>()
                    .read();
                if expansion.is_null() {
                    ptr::null_mut()
                } else {
                    expansion.add((index - sys::TLS_DIRECT_SLOTS) as usize).read()
                }
            } else {
                ptr::null_mut()
            }
        }
    }

    #[inline]
    fn set<const SLOT: usize>(value: *mut c_void) {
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
        // SAFETY: `index` is a live TLS index of this process.
        let _ = unsafe { sys::TlsSetValue(index, value) };
    }

    #[inline(always)]
    fn thread_id() -> mi_threadid_t {
        sys::teb() as mi_threadid_t
    }
}
