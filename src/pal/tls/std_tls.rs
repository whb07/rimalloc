//! `thread_local!` storage for Miri, which cannot run the inline assembly or
//! foreign calls the native backends use.

use core::cell::Cell;
use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::pal::contract::{self, ThreadSlot};
use crate::types::ThreadId;

std::thread_local! {
    static SLOTS: [Cell<*mut c_void>; ThreadSlot::COUNT] =
        const { [const { Cell::new(ptr::null_mut()) }; ThreadSlot::COUNT] };
    static THREAD_ID: Cell<usize> = const { Cell::new(0) };
}

pub(crate) struct Tls;

impl contract::Tls for Tls {
    const INIT_AS_NULL: bool = true;

    #[inline]
    fn get<const SLOT: usize>() -> *mut c_void {
        const {
            assert!(SLOT < ThreadSlot::COUNT, "ThreadSlot index out of range");
        }
        SLOTS.with(|slots| slots[SLOT].get())
    }

    #[inline]
    fn set<const SLOT: usize>(value: *mut c_void) {
        const {
            assert!(SLOT < ThreadSlot::COUNT, "ThreadSlot index out of range");
        }
        SLOTS.with(|slots| slots[SLOT].set(value));
    }

    #[inline]
    fn thread_id() -> ThreadId {
        static NEXT_THREAD_ID: AtomicUsize = AtomicUsize::new(8);
        let tid = THREAD_ID.with(|slot| {
            let mut tid = slot.get();
            if tid == 0 {
                tid = NEXT_THREAD_ID.fetch_add(4, Ordering::Relaxed);
                slot.set(tid);
            }
            tid
        });
        // SAFETY: `NEXT_THREAD_ID` starts at 8 and steps by 4, so every
        // generated id exceeds 1 and has its low two bits clear.
        unsafe { ThreadId::new_unchecked(tid) }
    }
}
