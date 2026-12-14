//! Subprocess lifecycle and main-heap association.

use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::{AtomicBool, Ordering};

#[cfg(all(not(mi_pal = "hooks"), not(miri)))]
use crate::allocator::arena::_mi_arenas_unsafe_destroy_all;
#[cfg(all(not(mi_pal = "hooks"), not(miri)))]
use crate::allocator::heap::{_mi_heap_force_destroy, mi_heap_destroy};
use crate::allocator::options::_mi_options_init;
use crate::allocator::stats::{__mi_stat_increase_mt, mi_stats_header_init};
use crate::internal::atomic::mi_lock_init;
use crate::types::{
    BorrowedSubproc, HeapPtr, HeapVisitCallback, HeapVisitCallbackArg, MainSubproc, MiLockGuard,
    SubprocPtr, TldPtr,
};
use crate::types::{mi_heap_t, mi_heap_visit_fun, mi_subproc_id_t, mi_subproc_t, mi_theap_t};

use super::{
    MiHeapMainPrefix, mi_heap_main_init, mi_subproc_heap_main_raw, mi_subproc_prefix,
    mi_subproc_prefix_typed, tld_empty,
};

static SUBPROC_MAIN_DESTROYED: AtomicBool = AtomicBool::new(false);

pub(super) unsafe fn heap_main_typed(subproc: BorrowedSubproc) -> Option<HeapPtr> {
    let subproc = mi_subproc_prefix_typed(subproc.ptr());
    // SAFETY: subproc main-heap loads preserve typed subproc and heap witnesses.
    HeapPtr::new(unsafe { ptr::addr_of!((*subproc).heap_main).read_unaligned() })
}

pub(super) fn to_id(subproc: Option<SubprocPtr>) -> mi_subproc_id_t {
    mi_subproc_id_t::from_ptr(subproc.map(SubprocPtr::as_ptr).unwrap_or(ptr::null_mut()))
}

unsafe fn heap_subproc_raw(heap: *const mi_heap_t) -> *mut mi_subproc_t {
    // SAFETY: subproc main-heap loads preserve typed subproc and heap witnesses.
    unsafe { ptr::addr_of!((*(heap.cast::<MiHeapMainPrefix>())).subproc).read_unaligned() }
}

#[inline(always)]
fn main_addr() -> *mut mi_subproc_t {
    crate::pal::static_addr!(super::subproc_main).cast::<mi_subproc_t>()
}

fn main_typed() -> MainSubproc {
    let main = main_addr();
    // SAFETY: `main_addr` returns the non-null address of exactly the
    // process-global `subproc_main` static, whose storage has process lifetime.
    unsafe { MainSubproc::new_unchecked(SubprocPtr::new_unchecked(main)) }
}

pub(super) fn main_init() {
    static SUBPROC_MAIN_INIT: crate::atomic::mi_atomic_once_t =
        crate::atomic::mi_atomic_once_s::new();
    if let Some(_once) = unsafe {
        crate::atomic::mi_atomic_do_once_enter(ptr::addr_of!(SUBPROC_MAIN_INIT).cast_mut())
    } {
        // SAFETY: serialized one-time process initialization for main subproc metadata.
        unsafe {
            let main = main_addr();
            let main_prefix = mi_subproc_prefix(main);
            _mi_options_init();
            mi_lock_init(ptr::addr_of_mut!((*main_prefix).arena_reserve_lock));
            mi_lock_init(ptr::addr_of_mut!((*main_prefix).heaps_lock));
            mi_lock_init(ptr::addr_of_mut!(tld_empty.theaps_lock));
            (*main_prefix).heaps = ptr::addr_of_mut!(super::heap_main).cast::<mi_heap_t>();
            (*main_prefix).heap_total_count.store(1, Ordering::Relaxed);
            (*main_prefix).heap_count.store(1, Ordering::Relaxed);
            (*main_prefix).heap_main = ptr::addr_of_mut!(super::heap_main).cast::<mi_heap_t>();
            __mi_stat_increase_mt(ptr::addr_of_mut!((*main_prefix).stats.heaps), 1);
            mi_stats_header_init(ptr::addr_of_mut!((*main_prefix).stats));
            (*main_prefix).memid =
                crate::types::MemId::<crate::types::StaticMem>::static_mem().into_raw();
        }
    }
}

#[cfg(all(not(mi_pal = "hooks"), not(miri)))]
pub(super) unsafe fn unsafe_destroy_all() {
    main_init();
    if SUBPROC_MAIN_DESTROYED.swap(true, Ordering::AcqRel) {
        return;
    }
    let subproc = main_typed().ptr();
    let subproc_raw = subproc.as_ptr();
    let subproc_prefix = mi_subproc_prefix_typed(subproc);
    let borrowed_subproc = unsafe { BorrowedSubproc::new(subproc) };
    loop {
        let heaps_lock = unsafe { MiLockGuard::acquire(subproc.heaps_lock()) };
        let heap = unsafe { (*subproc_prefix).heaps };
        drop(heaps_lock);
        if heap.is_null() {
            break;
        }
        let main_heap = unsafe { heap_main_typed(borrowed_subproc) }
            .map(HeapPtr::as_ptr)
            .unwrap_or(ptr::null_mut());
        if !ptr::eq(heap, main_heap) {
            unsafe { mi_heap_destroy(heap) };
        } else {
            unsafe { _mi_heap_force_destroy(heap) };
            break;
        }
    }

    unsafe {
        _mi_arenas_unsafe_destroy_all(subproc_raw);
        crate::allocator::page_map::_mi_page_map_unsafe_destroy(subproc_raw);
    }
}

#[cfg(all(not(mi_pal = "hooks"), not(miri)))]
pub(super) fn main_ptr() -> *mut mi_subproc_t {
    main_typed().ptr().as_ptr()
}

fn current_typed() -> BorrowedSubproc {
    // SAFETY: every TLS backend only reads the allocator-controlled current-
    // thread default slot. A nonnull value was published through the validated
    // default-theap path; thread teardown replaces that slot with the static
    // empty sentinel before releasing any live thread-heap or TLD backing.
    let theap = unsafe { crate::allocator::init::_mi_theap_default_raw() };
    let subproc = if theap.is_null() {
        main_typed().ptr()
    } else {
        // SAFETY: a nonnull TLS value is either live current-thread metadata,
        // whose initialized TLD remains live while published, or
        // `_mi_theap_empty`. The sentinel's `tld` field statically points to
        // `tld_empty`, whose initialized `subproc` field statically points to
        // `subproc_main`; both TLD pointers are nonnull and properly aligned.
        let tld = unsafe { TldPtr::new_unchecked((*theap).tld) };
        // SAFETY: the preceding live-or-static TLD proof keeps its initialized
        // subproc header readable. A missing association falls back to the
        // process-lifetime main subproc without another TLS access.
        unsafe { tld.subproc() }.unwrap_or_else(|| main_typed().ptr())
    };
    // SAFETY: `subproc` is either the process-lifetime main static or the live
    // registry-owned subprocess associated with the published current TLD.
    // This non-owning witness is used only for the immediate accessor result.
    unsafe { BorrowedSubproc::new(subproc) }
}

pub(super) fn current_ptr() -> *mut mi_subproc_t {
    current_typed().ptr().as_ptr()
}

#[cfg(all(not(mi_pal = "hooks"), not(miri)))]
pub(super) fn main_id() -> mi_subproc_id_t {
    to_id(Some(main_typed().ptr()))
}

pub(super) fn current_id() -> mi_subproc_id_t {
    to_id(Some(current_typed().ptr()))
}

/// Returns the current subprocess main heap, attempting the existing lazy
/// process-main initialization when needed. The raw result is non-owning and
/// grants no dereference rights; it may remain null when a custom subprocess
/// has no registered main heap.
pub(super) fn heap_main() -> *mut mi_heap_t {
    // SAFETY: every TLS backend only reads the allocator-controlled current-
    // thread default slot. A nonnull value is live current-thread metadata or
    // the static empty sentinel, with an initialized TLD header while published.
    let theap = unsafe { crate::allocator::init::_mi_theap_default_raw() };
    let subproc = if theap.is_null() {
        main_addr()
    } else {
        // SAFETY: the preceding live-or-static-sentinel proof keeps the TLD
        // pointer and its initialized subproc association readable here.
        let tld = unsafe { (*theap).tld };
        // SAFETY: live current-thread metadata keeps its associated subprocess
        // live, while the sentinel TLD statically names the process main subproc.
        unsafe { (*tld).subproc }
    };
    // SAFETY: `subproc` is the process main static or the live subprocess
    // associated with the published current TLD, and remains readable through
    // this immediate main-heap load.
    let mut heap = unsafe { mi_subproc_heap_main_raw(subproc) };
    if heap.is_null() {
        mi_heap_main_init();
        // SAFETY: the initialization attempt preserves the same live subprocess
        // association for this immediate second pointer-value read; the result
        // may remain null for a custom subprocess without a registered heap.
        heap = unsafe { mi_subproc_heap_main_raw(subproc) };
        crate::internal::mi_assert_internal!(!heap.is_null());
    }
    heap
}

pub(super) unsafe fn is_heap_main(heap: *const mi_heap_t) -> bool {
    let mut subproc = unsafe { heap_subproc_raw(heap) };
    let mut main_heap = unsafe { mi_subproc_heap_main_raw(subproc) };
    if main_heap.is_null() {
        mi_heap_main_init();
        subproc = unsafe { heap_subproc_raw(heap) };
        main_heap = unsafe { mi_subproc_heap_main_raw(subproc) };
    }
    ptr::eq(main_heap, heap.cast_mut())
}

pub(super) unsafe fn is_theap_main(theap: *const mi_theap_t) -> bool {
    if !unsafe { crate::internal::mi_theap_is_initialized(theap) } {
        return false;
    }
    let heap = unsafe { crate::internal::_mi_theap_heap(theap) };
    unsafe { is_heap_main(heap) }
}

pub(super) unsafe fn visit_heaps(
    subproc_id: mi_subproc_id_t,
    visitor: Option<mi_heap_visit_fun>,
    arg: *mut c_void,
) -> bool {
    let visitor = HeapVisitCallback::new(visitor);
    if !visitor.is_some() {
        return false;
    }
    let arg = HeapVisitCallbackArg::from_raw(arg);
    let candidate = subproc_id.as_ptr::<mi_subproc_t>();
    if candidate.is_null() {
        return false;
    }
    main_init();
    if !ptr::eq(candidate, main_addr()) || SUBPROC_MAIN_DESTROYED.load(Ordering::Acquire) {
        return false;
    }
    let subproc = main_typed().ptr();
    let _heaps_lock = unsafe { MiLockGuard::acquire(subproc.heaps_lock()) };
    let mut heap = unsafe { subproc.heaps() };
    let mut ok = true;
    while let Some(current) = heap
        && ok
    {
        let next = unsafe { (*(current.as_ptr().cast::<MiHeapMainPrefix>())).next };
        ok = unsafe { visitor.invoke(current, arg) };
        heap = HeapPtr::new(next);
    }
    ok
}
