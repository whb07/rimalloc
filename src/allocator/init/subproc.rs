//! Subprocess lifecycle and main-heap association.

use core::ptr;
use core::sync::atomic::{AtomicBool, Ordering};

#[cfg(mi_os_process)]
use crate::allocator::arena::mi_arenas_unsafe_destroy;
#[cfg(mi_os_process)]
use crate::allocator::heap::{_mi_heap_force_destroy, mi_heap_destroy};
use crate::allocator::options::options_init;
use crate::internal::atomic::ReentrantOnce;
use crate::types::{HeapMeta, Subproc, ThreadHeap};
use crate::types::{HeapPtr, SubprocPtr};

use super::mi_heap_main_init;

static SUBPROC_MAIN_DESTROYED: AtomicBool = AtomicBool::new(false);

#[inline(always)]
pub(super) fn main_addr() -> *mut Subproc {
    crate::pal::static_addr!(super::SUBPROC_MAIN).cast::<Subproc>()
}

fn main_typed() -> SubprocPtr {
    let main = main_addr();
    // SAFETY: `main_addr` returns the non-null address of the process-global
    // `SUBPROC_MAIN` static.
    unsafe { SubprocPtr::new_unchecked(main) }
}

pub(super) fn main_init() {
    static SUBPROC_MAIN_INIT: ReentrantOnce = ReentrantOnce::new();
    SUBPROC_MAIN_INIT.call_once(|| {
        // SAFETY: serialized one-time process initialization for main subproc metadata.
        unsafe {
            let main = main_addr();
            options_init();
            (*main).heaps = super::HEAP_MAIN.as_ptr();
            (*main).heap_total_count.store(1, Ordering::Relaxed);
            (*main).heap_count.store(1, Ordering::Relaxed);
            (*main).stats.heaps.increase(1);
        }
    });
}

/// Whether [`unsafe_destroy_all`] has run.
#[cfg(all(
    mi_os_process,
    any(test, all(mi_export_libc_aliases, not(mi_c_malloc_fast)))
))]
pub(super) fn main_destroyed() -> bool {
    SUBPROC_MAIN_DESTROYED.load(Ordering::Acquire)
}

#[cfg(mi_os_process)]
pub(super) unsafe fn unsafe_destroy_all() {
    main_init();
    if SUBPROC_MAIN_DESTROYED.swap(true, Ordering::AcqRel) {
        return;
    }
    let subproc = main_typed();
    loop {
        let heaps_lock = unsafe { subproc.heaps_lock() }.lock();
        let heap = unsafe { (*subproc.as_ptr()).heaps };
        drop(heaps_lock);
        if heap.is_null() {
            break;
        }
        if !is_heap_main(heap) {
            unsafe { mi_heap_destroy(heap) };
        } else {
            unsafe { _mi_heap_force_destroy(heap) };
            break;
        }
    }

    unsafe {
        mi_arenas_unsafe_destroy(subproc);
        crate::allocator::page_map::_mi_page_map_unsafe_destroy(subproc.as_ptr());
    }
}

/// Returns the process-global main subprocess without forcing thread-local
/// initialization. The raw pointer is non-owning and grants no dereference rights.
#[inline(never)]
pub(crate) fn current_ptr() -> *mut Subproc {
    main_addr()
}

/// Returns the process-main subprocess's main heap, performing lazy one-time
/// main-heap initialization when needed. The raw result is non-owning and
/// grants no dereference rights.
pub(crate) fn heap_main() -> *mut HeapMeta {
    mi_heap_main_init();
    super::HEAP_MAIN.as_ptr()
}

#[inline(always)]
pub(crate) fn is_heap_main(heap: *const HeapMeta) -> bool {
    ptr::eq(heap, super::HEAP_MAIN.as_ptr())
}

#[inline(never)]
pub(crate) unsafe fn is_theap_main(theap: *const ThreadHeap) -> bool {
    if !unsafe { crate::allocator::thread_heap::mi_theap_is_initialized(theap) } {
        return false;
    }
    let heap = unsafe { crate::allocator::thread_heap::_mi_theap_heap(theap) };
    is_heap_main(heap)
}

/// Calls `visit` for each heap of the process, under the heap-list lock, until
/// it returns false. Returns false if it did, or if the heaps were destroyed.
///
/// # Safety
/// `visit` must not take the heap-list lock or unwind.
pub(crate) unsafe fn visit_heaps(mut visit: impl FnMut(HeapPtr) -> bool) -> bool {
    main_init();
    if SUBPROC_MAIN_DESTROYED.load(Ordering::Acquire) {
        return false;
    }
    let subproc = main_typed();
    // SAFETY: the main subprocess and its heap list are live; the lock keeps
    // every listed heap from being unlinked or freed during the walk.
    let _heaps_lock = unsafe { subproc.heaps_lock() }.lock();
    let mut heap = unsafe { subproc.heaps() };
    let mut ok = true;
    while let Some(current) = heap
        && ok
    {
        let next = unsafe { (*current.as_ptr()).next };
        ok = visit(current);
        heap = HeapPtr::new(next);
    }
    ok
}
