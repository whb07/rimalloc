//! `thread_local!` storage for Miri, which cannot run the inline assembly or
//! foreign calls the native backends use.

use core::cell::Cell;
use core::num::NonZeroUsize;
use core::ptr;
use core::sync::atomic::{AtomicUsize, Ordering};

use rimalloc_core::{HostHooks, ThreadSlot};

std::thread_local! {
    static SLOTS: [Cell<*mut u8>; ThreadSlot::COUNT] =
        const { [const { Cell::new(ptr::null_mut()) }; ThreadSlot::COUNT] };
    static THREAD_ID: Cell<usize> = const { Cell::new(0) };
}

pub(crate) struct Tls;

pub(crate) const HOOKS: HostHooks = HostHooks::NONE;

// SAFETY: Miri `thread_local!` storage moves raw words without re-entering the
// allocator; generated IDs start at 8 and step by 4 (unique, > 1, low 2 bits 0).
unsafe impl rimalloc_core::Tls for Tls {
    #[inline]
    fn get<const SLOT: usize>() -> *mut u8 {
        SLOTS.with(|slots| slots[SLOT].get())
    }

    #[inline]
    fn set<const SLOT: usize>(value: *mut u8) {
        SLOTS.with(|slots| slots[SLOT].set(value));
    }

    #[inline]
    fn thread_id() -> NonZeroUsize {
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
        unsafe { NonZeroUsize::new_unchecked(tid) }
    }
}
