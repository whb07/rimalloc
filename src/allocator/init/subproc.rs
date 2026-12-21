//! Subprocess lifecycle and main-heap association.

use core::ptr;
use core::sync::atomic::{AtomicBool, Ordering};

#[cfg(rimalloc_os_process)]
use crate::allocator::heap::{self, MainHeap};
use crate::allocator::heap::{HeapPtr, HeapRef, Subproc};
use crate::allocator::options;
#[cfg(rimalloc_os_process)]
use crate::allocator::page_map;
use crate::allocator::stats::AtomicStats;
use crate::allocator::thread_heap::ThreadHeapPtr;
use crate::internal::atomic::ReentrantOnce;
use crate::pal::Pal;

use super::init_main_heap;

static SUBPROC_MAIN_DESTROYED: AtomicBool = AtomicBool::new(false);

#[inline(always)]
pub(super) fn main_addr() -> *mut Subproc {
    crate::pal::static_addr!(super::SUBPROC_MAIN).cast::<Subproc>()
}

pub(super) fn main_init<P: Pal>() {
    static SUBPROC_MAIN_INIT: ReentrantOnce = ReentrantOnce::new();
    SUBPROC_MAIN_INIT.call_once::<P>(|| {
        // SAFETY: serialized one-time process initialization for main subproc metadata.
        unsafe {
            let main = current();
            options::init::<P>();
            let _ = main
                .heaps_list()
                .lock::<P>()
                .push_front(HeapPtr::new_unchecked(super::HEAP_MAIN.as_ptr()).as_non_null());
            main.heap_total_count_cell().store(1, Ordering::Relaxed);
            main.heap_count_cell().store(1, Ordering::Relaxed);
            main.stats().heaps.increase(1);
        }
    });
}

/// Whether [`unsafe_destroy_all`] has run.
#[cfg(all(
    rimalloc_os_process,
    any(test, all(rimalloc_export_libc_aliases, not(rimalloc_no_bootstrap)))
))]
pub(super) fn main_destroyed() -> bool {
    SUBPROC_MAIN_DESTROYED.load(Ordering::Acquire)
}

#[cfg(rimalloc_os_process)]
pub(super) unsafe fn unsafe_destroy_all<P: Pal>() {
    main_init::<P>();
    if SUBPROC_MAIN_DESTROYED.swap(true, Ordering::AcqRel) {
        return;
    }
    let subproc = current();
    loop {
        let head = subproc.heaps_list().lock::<P>().head();
        let Some(heap_ptr) = head.map(HeapPtr::from_non_null) else {
            break;
        };
        if let Some(main) = unsafe { MainHeap::new(heap_ptr) } {
            unsafe { main.ptr().drain_theaps::<P>() };
            break;
        }
        unsafe { heap::destroy::<P>(heap_ptr.as_ptr()) };
    }

    unsafe {
        subproc.destroy_all_arenas::<P>();
        page_map::destroy::<P>(subproc);
    }
}

/// Returns the process-global main subprocess without forcing thread-local
/// initialization.
#[inline(never)]
pub(crate) fn current() -> &'static Subproc {
    // SAFETY: `SUBPROC_MAIN` is a `'static` `SyncCell` that is never accessed
    // through `&mut`: every field is an atomic or a lock.
    unsafe { &*main_addr() }
}

/// Returns shared atomic statistics for the process-global main subprocess
/// without forcing thread-local initialization.
#[inline(always)]
pub(crate) fn subproc_stats() -> &'static AtomicStats {
    current().stats()
}

/// Returns the address of the static main heap without forcing lazy
/// initialization.
#[inline(always)]
pub(crate) fn heap_main_ptr() -> HeapPtr {
    // SAFETY: `HEAP_MAIN` is a non-null static `SyncCell<HeapMeta>`.
    unsafe { HeapPtr::new_unchecked(super::HEAP_MAIN.as_ptr()) }
}

/// Returns the process-main subprocess's main heap, performing lazy one-time
/// main-heap initialization when needed.
pub(crate) fn heap_main<P: Pal>() -> HeapRef<'static> {
    init_main_heap::<P>();
    // SAFETY: `HEAP_MAIN` is an initialized static.
    unsafe { HeapRef::new_unchecked(heap_main_ptr()) }
}

/// Returns shared atomic statistics for the process-main heap, performing lazy
/// one-time main-heap initialization when needed.
#[inline]
pub(crate) fn heap_main_stats<P: Pal>() -> &'static AtomicStats {
    init_main_heap::<P>();
    // SAFETY: `HEAP_MAIN` is an initialized static never accessed via `&mut`.
    unsafe { (*super::HEAP_MAIN.as_ptr()).stats() }
}

impl HeapPtr {
    #[inline(always)]
    pub(crate) fn is_main(self) -> bool {
        ptr::eq(self.as_ptr(), super::HEAP_MAIN.as_ptr())
    }
}

impl ThreadHeapPtr {
    #[inline(never)]
    pub(crate) unsafe fn is_main(self) -> bool {
        unsafe { self.as_ref().heap() }.is_some_and(HeapPtr::is_main)
    }
}

/// Calls `visit` for each heap of the process, under the heap-list lock. Does
/// nothing once the heaps were destroyed.
///
/// # Safety
/// `visit` must not take the heap-list lock or unwind.
pub(crate) unsafe fn visit_heaps<P: Pal>(visit: impl FnMut(HeapRef<'_>)) {
    main_init::<P>();
    if SUBPROC_MAIN_DESTROYED.load(Ordering::Acquire) {
        return;
    }
    // SAFETY: the main subprocess and its heap list are live; `visit_heaps` takes
    // the heap-list lock and holds it while calling `visit`.
    unsafe { current().visit_heaps::<P>(visit) }
}
