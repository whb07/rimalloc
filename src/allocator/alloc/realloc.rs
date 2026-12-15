//! Reallocation and in-place expansion paths.

use core::ffi::c_void;
use core::mem::size_of;
use core::ptr;

use crate::allocator::free::{_mi_usable_size_typed, mi_free};
use crate::allocator::init::_mi_theap_default;
use crate::allocator::page::{_mi_theap_or_default_typed, mi_page_heap};
use crate::allocator::page_map::_mi_ptr_page;
use crate::allocator::thread_heap::_mi_theap_heap;
use crate::allocator::tracking::mi_track_mem_defined;
use crate::internal::MI_GUARDED;
use crate::pal::memcpy_fast;
use crate::types::MI_PADDING;
use crate::types::{
    AllocatedBlock, Block, HeapMeta, HeapPtr, ReallocOutcome, ThreadHeap, ThreadHeapLocal,
};

#[cfg(mi_export_msvc_aliases)]
use super::calloc_request_or_report;
use super::{
    _mi_theap_malloc_zero_ex_typed, malloc_layout_or_report, mi_block_debug_fills,
    mi_heap_borrowed_theap_local,
};

/// Zeroes the part of a block that a zeroed reallocation moves into but does
/// not copy over: everything from `preserved` on.
///
/// The block is requested without zeroing for this. Memory that is still zero
/// from the OS is then left untouched, and a reused block has only its tail
/// zeroed instead of all of it before the copy overwrites the rest.
///
/// # Safety
/// `block` must be the block this thread has just allocated for the
/// reallocation, without zeroing, and nothing may have been freed to its page
/// since.
pub(crate) unsafe fn mi_realloc_zero_rest(block: AllocatedBlock, preserved: usize) {
    let newp = block.as_c_void();
    let (usable, page) = if !MI_PADDING && !MI_GUARDED && block.usable != 0 {
        if preserved >= block.usable {
            return;
        }
        // SAFETY: `newp` is a live allocation of this allocator.
        (block.usable, unsafe { _mi_ptr_page(newp) })
    } else {
        // SAFETY: `newp` is a live allocation of this allocator.
        let page = unsafe { _mi_ptr_page(newp) };
        let usable = unsafe { _mi_usable_size_typed(newp, page) }.get();
        if preserved >= usable {
            return;
        }
        (usable, page)
    };
    // A page whose free blocks are all zero hands out zero memory, except
    // for the word that linked the block in the free list.
    let rest = if unsafe { (*page).free_is_zero && !mi_block_debug_fills(page) } {
        size_of::<Block>().min(usable).saturating_sub(preserved)
    } else {
        usable - preserved
    };
    // SAFETY: `preserved..usable` lies inside the new block.
    unsafe {
        let tail = block.as_ptr().add(preserved);
        crate::pal::memset_fast(tail, 0, rest);
        mi_track_mem_defined(tail.cast(), usable - preserved);
    }
}

/// # Safety
/// `p` must be null or identify an allocation previously returned by this
/// allocator, not yet freed, and valid for this operation. Its page and
/// allocation metadata must remain stable for this call, with no concurrent
/// free or reallocation of `p`.
#[cfg(mi_export_msvc_aliases)]
pub(crate) unsafe fn mi_expand(p: *mut c_void, newsize: usize) -> *mut c_void {
    if MI_PADDING {
        let _ = p;
        let _ = newsize;
        return ptr::null_mut();
    }
    if p.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: the caller supplies a live compatible allocator allocation;
    // its stable metadata permits deriving the owning page from `p`.
    let page = unsafe { _mi_ptr_page(p) };
    if page.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: `page` was derived from this live allocation, and the caller
    // keeps their matching allocation metadata stable for the operation.
    let size = unsafe { _mi_usable_size_typed(p, page) };
    if newsize > size.get() {
        return ptr::null_mut();
    }
    p
}

/// # Safety
/// `p` must identify a live nonnull allocation returned by this allocator. Its
/// page-map registration, page and block metadata, and backing must remain
/// readable and stable, with no concurrent free, realloc, or teardown, for as
/// long as the returned witness is used. `msg` must point to a live
/// NUL-terminated UTF-8 diagnostic string for this call. Diagnostic callbacks and
/// their opaque arguments must remain valid, not unwind, and not incompatibly
/// reenter allocation state. The returned copyable witness does not extend any
/// of these lifetimes.
unsafe fn mi_realloc_old_allocation(
    p: *mut c_void,
    msg: &'static str,
) -> Option<crate::types::OldAllocation> {
    // SAFETY: the caller keeps the nonnull allocation and its metadata stable;
    // `msg` remains a readable NUL-terminated diagnostic string while pointer
    // validation derives the matching page and block location.
    let lookup = unsafe { crate::allocator::free::mi_validate_pointer(p, msg) };
    let crate::types::PointerLookup::Valid(valid) = lookup else {
        return None;
    };
    let (user, page, location) = valid.into_parts();
    // SAFETY: `PointerLookup::Valid` proves `user` belongs to `page` and
    // supplies the block location derived by the validation boundary. The
    // caller keeps that geometry live and stable through the returned witness.
    unsafe {
        let usable = crate::allocator::free::mi_usable_size_from_validated_location(page, location);
        Some(crate::types::OldAllocation::from_validated_parts(
            user, usable, page,
        ))
    }
}

/// # Safety
/// `theap` must identify a live current-thread heap whose local allocation state
/// is exclusively mutable for this call; protocol atomic remote-free publication
/// is permitted. If `old` is present, it must identify a live allocator
/// allocation whose page-map registration, page and block metadata, and backing
/// remain initialized and stable with no concurrent free, realloc, or teardown
/// until this call returns or frees it. The Copy witness does not extend those
/// lifetimes. Any synchronous allocation, deferred-free, collection, arena,
/// guarded-allocation, tracking, or diagnostic callbacks and their opaque
/// arguments must remain valid, must not incompatibly reenter local heap state,
/// and must not unwind.
///
/// On allocation failure, an existing old allocation remains live. On in-place
/// success it remains the returned allocation. On moved success this call copies
/// the preserved prefix and frees the old allocation before returning the new one.
#[inline(always)]
unsafe fn mi_theap_realloc_validated_core(
    theap: ThreadHeapLocal,
    old: Option<crate::types::OldAllocation>,
    layout: crate::types::LayoutRequest,
    in_place_grow: bool,
) -> Option<ReallocOutcome> {
    let new_requested = layout.requested();
    let newsize = new_requested.get();

    if let Some(old) = old {
        let size = old.usable().get();
        if newsize <= size
            && (in_place_grow || newsize >= (size / 2))
            && newsize > 0
            // SAFETY: numeric checks above short-circuit before the old-page
            // and current-heap metadata reads; the caller keeps both stable.
            && unsafe { mi_page_heap(old.page().as_ptr()) == _mi_theap_heap(theap.ptr().as_ptr()) }
        {
            // SAFETY: `old.ptr()` is the live non-null old allocation kept in place.
            let block = AllocatedBlock::new(
                unsafe { ptr::NonNull::new_unchecked(old.ptr().as_ptr().cast::<u8>()) },
                size,
            );
            return Some(ReallocOutcome::InPlace { block });
        }
    }

    // SAFETY: the caller keeps the current-thread heap's local allocation state
    // exclusive and `layout` is validated. A zeroed request is allocated without
    // zeroing: the prefix is about to be copied over, and `mi_realloc_zero_rest`
    // zeroes the rest only if needed.
    let block = unsafe { _mi_theap_malloc_zero_ex_typed(theap, layout.unzeroed(), None) }?;
    let preserve = old.map(|old| crate::types::PreserveBytes::new(old.usable(), new_requested));
    if layout.zeroed() == crate::types::Zeroed::Yes {
        // SAFETY: `block` was just allocated unzeroed and its page is untouched since.
        unsafe { mi_realloc_zero_rest(block, preserve.map_or(0, |preserve| preserve.get())) };
    } else if newsize == 0 {
        // SAFETY: `block` is the newly allocated writable block.
        unsafe { *block.as_ptr() = 0 };
    }
    let old_usable = if let Some(old) = old {
        let p = old.ptr().as_ptr();
        let copysize = crate::types::PreserveBytes::new(old.usable(), new_requested).get();
        // SAFETY: the caller keeps the old allocation readable and stable;
        // tracking is restored before the copy, which precedes this sole
        // terminal free with no later old-page access.
        unsafe {
            mi_track_mem_defined(p, copysize);
            memcpy_fast(block.as_ptr(), p.cast::<u8>(), copysize);
            mi_free(p);
        }
        old.usable().get()
    } else {
        0
    };
    Some(ReallocOutcome::Moved { block, old_usable })
}

pub(crate) enum ReallocTarget {
    Fresh,
    Existing(crate::types::OldAllocation),
    Invalid,
}

/// # Safety
/// A null `p` returns `ReallocTarget::Fresh`. Otherwise, `p` must identify a
/// live allocation returned by this allocator whose page-map registration, page
/// and block metadata, and backing remain readable and stable without concurrent
/// free, realloc, or teardown for as long as the returned `OldAllocation` is
/// used. Diagnostic callbacks and their opaque arguments must remain valid, must
/// not incompatibly reenter allocator state, and must not unwind.
pub(crate) unsafe fn mi_realloc_old_from_ptr(p: *mut c_void) -> ReallocTarget {
    let Some(_user) = crate::types::UserPtr::new(p) else {
        return ReallocTarget::Fresh;
    };
    // SAFETY: the caller keeps this nonnull allocator allocation and its
    // metadata stable through use of the returned witness.
    match unsafe { mi_realloc_old_allocation(p, "mi_realloc") } {
        Some(old) => ReallocTarget::Existing(old),
        None => ReallocTarget::Invalid,
    }
}

/// # Safety
/// `theap` may be null only where the supported lazy/default heap protocol accepts it; otherwise
/// it must resolve to a live initialized heap owned by the current thread, with exclusive local
/// allocation mutation and no concurrent teardown or non-protocol mutation. Protocol atomic
/// remote-free publication is permitted. `p` must be null or identify a live allocator allocation
/// whose page and block metadata remain stable, without concurrent free or realloc, until this
/// operation returns or consumes it. The temporary `OldAllocation` witness does not extend those
/// lifetimes. `layout.zeroed()` specifies whether newly added bytes must be zeroed.
///
/// Invalid pointer validation returns null without freeing `p`. Heap-localization or core
/// allocation failure after valid pointer classification leaves the old allocation live. A null
/// `p` requests a new allocation. An in-place success returns the still-live old allocation; a
/// moved success copies the preserved prefix, frees the old allocation, and returns the new one.
#[inline(always)]
pub(crate) unsafe fn theap_realloc_layout(
    theap: *mut ThreadHeap,
    p: *mut c_void,
    layout: crate::types::LayoutRequest,
    in_place_grow: bool,
) -> Option<ReallocOutcome> {
    let old = match unsafe { mi_realloc_old_from_ptr(p) } {
        ReallocTarget::Fresh => None,
        ReallocTarget::Existing(old) => Some(old),
        ReallocTarget::Invalid => return None,
    };
    let theap = unsafe { _mi_theap_or_default_typed(theap) }?;
    unsafe {
        mi_theap_realloc_validated_core(
            ThreadHeapLocal::new_unchecked(theap),
            old,
            layout,
            in_place_grow,
        )
    }
}

/// The interposed `realloc` and the raw benchmark facade's. The Rust API and the C library
/// reallocate through `realloc_with_usable`.
///
/// # Safety
/// `p` must be null or identify a live allocation returned by this allocator.
#[cfg(any(
    all(test, not(miri)),
    feature = "bench",
    mi_export_msvc_aliases,
    mi_osx_interpose
))]
#[inline]
pub unsafe fn mi_realloc(p: *mut c_void, newsize: usize) -> *mut c_void {
    unsafe { realloc_with_usable(p, newsize, false, false) }
        .map_or(ptr::null_mut(), ReallocOutcome::as_c_void)
}

/// # Safety
/// `p` must be null or identify a live allocation returned by this allocator.
#[inline]
pub(crate) unsafe fn mi_rezalloc(p: *mut c_void, newsize: usize) -> *mut c_void {
    unsafe { realloc_with_usable(p, newsize, true, false) }
        .map_or(ptr::null_mut(), ReallocOutcome::as_c_void)
}

/// # Safety
/// `p` must be null or identify a live allocation returned by this allocator.
#[cfg(mi_export_msvc_aliases)]
pub(crate) unsafe fn mi_recalloc(p: *mut c_void, count: usize, size: usize) -> *mut c_void {
    let Some(req) = calloc_request_or_report(count, size) else {
        return ptr::null_mut();
    };
    unsafe { theap_realloc_layout(_mi_theap_default(), p, req.layout(), false) }
        .map_or(ptr::null_mut(), ReallocOutcome::as_c_void)
}

/// Internal default-heap reallocation returning pre/post usable block sizes.
///
/// # Safety
/// `p` must be null or a live allocation returned by this allocator.
#[inline]
pub(crate) unsafe fn realloc_with_usable(
    p: *mut c_void,
    newsize: usize,
    zero: bool,
    in_place_grow: bool,
) -> Option<ReallocOutcome> {
    let layout = malloc_layout_or_report(newsize, zero)?;
    unsafe { theap_realloc_layout(_mi_theap_default(), p, layout, in_place_grow) }
}

/// Internal isolated-heap reallocation returning pre/post usable block sizes.
///
/// # Safety
/// `heap` must be a live heap owned by the calling thread, and `p` must be null
/// or a live allocation belonging to `heap`.
#[inline]
pub(crate) unsafe fn heap_realloc_with_usable(
    heap: *mut HeapMeta,
    p: *mut c_void,
    newsize: usize,
    zero: bool,
    in_place_grow: bool,
) -> Option<ReallocOutcome> {
    let heap = HeapPtr::new(heap)?;
    let layout = malloc_layout_or_report(newsize, zero)?;
    let old = match unsafe { mi_realloc_old_from_ptr(p) } {
        ReallocTarget::Fresh => None,
        ReallocTarget::Existing(old) => Some(old),
        ReallocTarget::Invalid => return None,
    };
    let theap = unsafe { mi_heap_borrowed_theap_local(heap) }?;
    unsafe { mi_theap_realloc_validated_core(theap, old, layout, in_place_grow) }
}

// Runs on every platform, unlike the Unix child-process tests in `alloc/tests.rs`:
// `mi_realloc` is otherwise reached only from the interposed C entry points.
// Miri cannot map memory.
#[cfg(all(test, not(miri)))]
mod tests {
    use super::mi_realloc;
    use crate::allocator::alloc::mi_malloc;

    #[test]
    fn realloc_grows_shrinks_and_preserves_contents() {
        unsafe {
            let p = mi_malloc(24).cast::<u8>();
            assert!(!p.is_null());
            p.write_bytes(0x5a, 24);
            let grown = mi_realloc(p.cast(), 64 << 10).cast::<u8>();
            assert!(!grown.is_null());
            assert!(
                core::slice::from_raw_parts(grown, 24)
                    .iter()
                    .all(|&b| b == 0x5a)
            );
            let shrunk = mi_realloc(grown.cast(), 8).cast::<u8>();
            assert!(!shrunk.is_null());
            assert!(
                core::slice::from_raw_parts(shrunk, 8)
                    .iter()
                    .all(|&b| b == 0x5a)
            );
            let fresh = mi_realloc(core::ptr::null_mut(), 16);
            assert!(!fresh.is_null());
            crate::allocator::free::mi_free(fresh);
            crate::allocator::free::mi_free(shrunk.cast());
        }
    }

    /// `include/rimalloc.h` promises a unique, freeable block for size zero.
    #[test]
    fn c_bridge_size_zero_requests_return_distinct_freeable_blocks() {
        use crate::__capi as c;
        unsafe {
            let heap = c::heap_new();
            assert!(!heap.is_null());
            let a = c::alloc(0, 0);
            let b = c::zalloc(0, 16);
            let d = c::realloc(c::alloc(24, 0), 0, 0);
            let e = c::heap_alloc(heap, 0, 0);
            let f = c::heap_realloc(heap, c::heap_zalloc(heap, 24, 0), 0, 64);
            let all = [a, b, d, e, f];
            for (i, p) in all.iter().enumerate() {
                assert!(!p.is_null());
                assert!(all[..i].iter().all(|q| q != p));
            }
            assert_eq!(b as usize % 16, 0);
            assert_eq!(f as usize % 64, 0);
            assert!(c::alloc(8, 3).is_null());
            assert!(c::heap_realloc(core::ptr::null_mut(), core::ptr::null_mut(), 8, 0).is_null());
            for p in [a, b, d] {
                c::free(p);
            }
            c::heap_destroy(heap);
        }
    }
}
