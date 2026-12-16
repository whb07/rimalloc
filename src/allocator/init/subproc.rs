//! Subprocess lifecycle and main-heap association.

use core::ptr;
use core::sync::atomic::{AtomicBool, Ordering};

#[cfg(rimalloc_os_process)]
use crate::allocator::heap::{self, MainHeap};
use crate::allocator::heap::{HeapPtr, Subproc, SubprocPtr};
use crate::allocator::options;
#[cfg(rimalloc_os_process)]
use crate::allocator::page_map;
use crate::allocator::stats::AtomicStats;
use crate::allocator::thread_heap::ThreadHeapPtr;
use crate::internal::atomic::ReentrantOnce;

use super::init_main_heap;

static SUBPROC_MAIN_DESTROYED: AtomicBool = AtomicBool::new(false);

#[inline(always)]
pub(super) fn main_addr() -> *mut Subproc {
    crate::pal::static_addr!(super::SUBPROC_MAIN).cast::<Subproc>()
}

pub(super) fn main_init() {
    static SUBPROC_MAIN_INIT: ReentrantOnce = ReentrantOnce::new();
    SUBPROC_MAIN_INIT.call_once(|| {
        // SAFETY: serialized one-time process initialization for main subproc metadata.
        unsafe {
            let main = SubprocPtr::new_unchecked(main_addr());
            options::init();
            let _ = main
                .heaps_list()
                .lock()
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
    any(test, all(rimalloc_export_libc_aliases, not(rimalloc_c_malloc_fast)))
))]
pub(super) fn main_destroyed() -> bool {
    SUBPROC_MAIN_DESTROYED.load(Ordering::Acquire)
}

#[cfg(rimalloc_os_process)]
pub(super) unsafe fn unsafe_destroy_all() {
    main_init();
    if SUBPROC_MAIN_DESTROYED.swap(true, Ordering::AcqRel) {
        return;
    }
    let subproc = current_ptr();
    loop {
        let head = unsafe { subproc.heaps_list() }.lock().head();
        let Some(heap_ptr) = head.map(HeapPtr::from_non_null) else {
            break;
        };
        if let Some(main) = unsafe { MainHeap::new(heap_ptr) } {
            unsafe { main.ptr().drain_theaps() };
            break;
        }
        unsafe { heap::destroy(heap_ptr.as_ptr()) };
    }

    unsafe {
        subproc.destroy_all_arenas();
        page_map::destroy(subproc);
    }
}

/// Returns the process-global main subprocess without forcing thread-local
/// initialization.
#[inline(never)]
pub(crate) fn current_ptr() -> SubprocPtr {
    // SAFETY: `main_addr` returns the non-null address of the process-global
    // `SUBPROC_MAIN` static.
    unsafe { SubprocPtr::new_unchecked(main_addr()) }
}

/// Returns shared atomic statistics for the process-global main subprocess
/// without forcing thread-local initialization.
#[inline(always)]
pub(crate) fn subproc_stats() -> &'static AtomicStats {
    // SAFETY: `SUBPROC_MAIN` is a live `'static` `SyncCell` never accessed via
    // `&mut`, and `AtomicStats` is interior-mutable `Sync`.
    unsafe { SubprocPtr::new_unchecked(main_addr()).stats() }
}

/// Returns the process-main subprocess's main heap, performing lazy one-time
/// main-heap initialization when needed.
pub(crate) fn heap_main() -> HeapPtr {
    init_main_heap();
    // SAFETY: `HEAP_MAIN` is a live `'static` `SyncCell`.
    unsafe { HeapPtr::new_unchecked(super::HEAP_MAIN.as_ptr()) }
}

/// Returns shared atomic statistics for the process-main heap, performing lazy
/// one-time main-heap initialization when needed.
#[inline]
pub(crate) fn heap_main_stats() -> &'static AtomicStats {
    let heap = heap_main();
    // SAFETY: `HEAP_MAIN` is a live `'static` `SyncCell` never accessed via
    // `&mut`, and `AtomicStats` is interior-mutable `Sync`.
    unsafe { heap.stats() }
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
        unsafe { self.heap() }.is_some_and(HeapPtr::is_main)
    }
}

/// Calls `visit` for each heap of the process, under the heap-list lock. Does
/// nothing once the heaps were destroyed.
///
/// # Safety
/// `visit` must not take the heap-list lock or unwind.
pub(crate) unsafe fn visit_heaps(visit: impl FnMut(HeapPtr)) {
    main_init();
    if SUBPROC_MAIN_DESTROYED.load(Ordering::Acquire) {
        return;
    }
    // SAFETY: the main subprocess and its heap list are live; `visit_heaps` takes
    // the heap-list lock and holds it while calling `visit`.
    unsafe { current_ptr().visit_heaps(visit) }
}
