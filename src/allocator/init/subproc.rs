//! Subprocess lifecycle and main-heap association.

use core::ptr;
use core::sync::atomic::{AtomicBool, Ordering};

#[cfg(rimalloc_os_process)]
use crate::allocator::arena::destroy_all_arenas;
#[cfg(rimalloc_os_process)]
use crate::allocator::heap::MainHeap;
#[cfg(rimalloc_os_process)]
use crate::allocator::heap::heap_destroy;
use crate::allocator::heap::{HeapPtr, Subproc, SubprocPtr};
use crate::allocator::options::options_init;
use crate::allocator::stats::AtomicStats;
#[cfg(rimalloc_os_process)]
use crate::allocator::thread_heap::drain_heap_theaps;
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
            options_init();
            main.set_heaps_head(super::HEAP_MAIN.as_ptr());
            main.heap_total_count_cell().store(1, Ordering::Relaxed);
            main.heap_count_cell().store(1, Ordering::Relaxed);
            (*main.stats()).heaps.increase(1);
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
        let heaps_lock = unsafe { subproc.heaps_lock() }.lock();
        let heap = unsafe { (*subproc.as_ptr()).heaps };
        drop(heaps_lock);
        let Some(heap_ptr) = HeapPtr::new(heap) else {
            break;
        };
        if let Some(main) = unsafe { MainHeap::new(heap_ptr) } {
            unsafe { drain_heap_theaps(main.ptr()) };
            break;
        }
        unsafe { heap_destroy(heap) };
    }

    unsafe {
        destroy_all_arenas(subproc);
        crate::allocator::page_map::page_map_destroy(subproc);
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
    unsafe { &*ptr::addr_of!((*main_addr()).stats) }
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
    unsafe { &*ptr::addr_of!((*heap.as_ptr()).stats) }
}

#[inline(always)]
pub(crate) fn is_heap_main(heap: HeapPtr) -> bool {
    ptr::eq(heap.as_ptr(), super::HEAP_MAIN.as_ptr())
}

#[inline(never)]
pub(crate) unsafe fn is_theap_main(theap: crate::allocator::thread_heap::ThreadHeapPtr) -> bool {
    unsafe { theap.heap() }.is_some_and(is_heap_main)
}

/// Calls `visit` for each heap of the process, under the heap-list lock, until
/// it returns false. Returns false if it did, or if the heaps were destroyed.
///
/// # Safety
/// `visit` must not take the heap-list lock or unwind.
pub(crate) unsafe fn visit_heaps(visit: impl FnMut(HeapPtr) -> bool) -> bool {
    main_init();
    if SUBPROC_MAIN_DESTROYED.load(Ordering::Acquire) {
        return false;
    }
    // SAFETY: the main subprocess and its heap list are live; `visit` takes
    // `heaps_lock` and snapshots each `next` pointer before calling `visit`.
    unsafe { crate::allocator::heap::subproc_heaps::visit(current_ptr(), visit) }
}
