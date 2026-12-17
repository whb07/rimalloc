//! Reallocation and in-place expansion paths.

use core::ffi::c_void;
use core::mem::size_of;

use crate::allocator::block::Block;
use crate::allocator::config::PADDING_CHECK;
use crate::allocator::config::PADDING_ENABLED;
use crate::allocator::free::free;
use crate::allocator::free::{PointerLookup, validate_pointer};
use crate::allocator::heap::HeapPtr;
use crate::allocator::init::default_theap;
use crate::allocator::layout::{
    AllocatedBlock, LayoutRequest, OldAllocation, ReallocOutcome, ShrinkPolicy, Zeroed,
};
use crate::allocator::page::resolve_theap_or_default;
use crate::allocator::page_map;
use crate::allocator::ptr::UserPtr;
use crate::allocator::thread_heap::{HeapToken, ThreadHeapLocal, ThreadHeapPtr, ThreadScope};
use crate::allocator::tracking;
use crate::internal::{GUARDED_MODE, alloc_debug_assert};
use crate::pal::{memcpy_fast, memset_fast};

#[cfg(rimalloc_export_msvc_aliases)]
use super::calloc_layout_or_report;
use super::malloc_layout_or_report;

impl AllocatedBlock {
    /// Zeroes the part of a block that a zeroed reallocation moves into but does
    /// not copy over: everything from `preserved` on.
    ///
    /// The block is requested without zeroing for this. Memory that is still zero
    /// from the OS is then left untouched, and a reused block has only its tail
    /// zeroed instead of all of it before the copy overwrites the rest.
    ///
    /// # Safety
    /// `self` must be the block this thread has just allocated for the
    /// reallocation, without zeroing, and nothing may have been freed to its page
    /// since.
    unsafe fn zero_grown_tail(self, preserved: usize) {
        let (usable, page_ptr) = if !PADDING_ENABLED && !GUARDED_MODE && self.usable != 0 {
            if preserved >= self.usable {
                return;
            }
            // SAFETY: `self` is a live allocation of this allocator.
            let page_ptr = unsafe { page_map::lookup(self.as_ptr()).unwrap_unchecked() };
            (self.usable, page_ptr)
        } else {
            // SAFETY: `self` is a live allocation of this allocator.
            let Some(page_ptr) = (unsafe { page_map::lookup(self.as_ptr()) }) else {
                alloc_debug_assert!(false);
                return;
            };
            let user = unsafe { UserPtr::new_unchecked(self.as_ptr()) };
            let usable = unsafe { page_ptr.usable_size_typed(user) }.get();
            if preserved >= usable {
                return;
            }
            (usable, page_ptr)
        };
        // A page whose free blocks are all zero hands out zero memory, except
        // for the word that linked the block in the free list — and guarded
        // blocks when padding fills write `0xDE` into slack overlapping the user
        // buffer before `GuardedBlock::guard_ptr` places `p`.
        let rest = if unsafe {
            page_ptr.free_is_zero()
                && !page_ptr.needs_debug_fill()
                && !(PADDING_CHECK && GUARDED_MODE && page_ptr.has_interior_pointers())
        } {
            size_of::<Block>().min(usable).saturating_sub(preserved)
        } else {
            usable - preserved
        };
        // SAFETY: `preserved..usable` lies inside the new block.
        unsafe {
            let tail = self.as_ptr().add(preserved);
            memset_fast(tail, 0, rest);
            tracking::mem_defined(tail, usable - preserved);
        }
    }
}

/// # Safety
/// `p` must be null or identify an allocation previously returned by this
/// allocator, not yet freed, and valid for this operation. Its page and
/// allocation metadata must remain stable for this call, with no concurrent
/// free or reallocation of `p`.
#[cfg(rimalloc_export_msvc_aliases)]
pub(crate) unsafe fn try_expand_in_place(p: *mut c_void, newsize: usize) -> *mut c_void {
    if PADDING_ENABLED || p.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: the caller supplies a live compatible allocator allocation;
    // its stable metadata permits deriving the owning page from `p`.
    let Some(page) = (unsafe { page_map::lookup(p) }) else {
        return core::ptr::null_mut();
    };
    let user = unsafe { UserPtr::new_unchecked(p.cast::<u8>()) };
    // SAFETY: `page` was derived from this live allocation, and the caller
    // keeps their matching allocation metadata stable for the operation.
    let size = unsafe { page.usable_size_typed(user) };
    if newsize > size.get() {
        return core::ptr::null_mut();
    }
    p
}

/// Allocates the destination block for a moving reallocation, zeroes any
/// newly exposed tail if `layout.zeroed() == Zeroed::Yes` (or clears the
/// sentinel byte on a zero-sized request), copies the preserved prefix from
/// `old`, and frees `old`.
///
/// # Safety
/// If `old` is present, it must identify a live allocator allocation whose
/// metadata and backing remain readable and stable with no concurrent free,
/// realloc, or teardown until this call frees it. `alloc_dest` must return a
/// freshly allocated, unzeroed block from this allocator with no frees to its
/// page before returning.
#[inline(always)]
pub(crate) unsafe fn finish_realloc_move(
    old: Option<OldAllocation>,
    layout: LayoutRequest,
    alloc_dest: impl FnOnce(LayoutRequest) -> Option<AllocatedBlock>,
) -> Option<ReallocOutcome> {
    let newsize = layout.requested().get();
    // A zeroed request is allocated without zeroing: the prefix is about to be
    // copied over, and `zero_grown_tail` zeroes the rest only if needed.
    let block = alloc_dest(layout.unzeroed())?;
    let copysize = old.map_or(0, |old| old.usable().get().min(newsize));
    if layout.zeroed() == Zeroed::Yes {
        // SAFETY: `block` was just allocated unzeroed and its page is untouched since.
        unsafe { block.zero_grown_tail(copysize) };
    } else if newsize == 0 {
        // SAFETY: `block` is the newly allocated writable block.
        unsafe { *block.as_ptr() = 0 };
    }
    let old_usable = if let Some(old) = old {
        let p = old.ptr().as_ptr();
        // SAFETY: the caller keeps the old allocation readable and stable;
        // tracking is restored before the copy, which precedes this sole
        // terminal free with no later old-page access.
        unsafe {
            tracking::mem_defined(p, copysize);
            memcpy_fast(block.as_ptr(), p, copysize);
            free(p.cast());
        }
        old.usable().get()
    } else {
        0
    };
    Some(ReallocOutcome::Moved { block, old_usable })
}

impl HeapToken<'_> {
    /// # Safety
    /// `self` must identify a live current-thread heap whose local allocation state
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
    unsafe fn realloc_validated(
        self,
        old: Option<OldAllocation>,
        layout: LayoutRequest,
        shrink: ShrinkPolicy,
    ) -> Option<ReallocOutcome> {
        let newsize = layout.requested().get();

        if let Some(old) = old {
            let size = old.usable().get();
            if newsize <= size
                && (shrink == ShrinkPolicy::KeepInPlace || newsize >= (size / 2))
                && newsize > 0
                // SAFETY: numeric checks above short-circuit before the old-page
                // and current-heap metadata reads; the caller keeps both stable.
                && unsafe { Some(old.page().heap()) == self.ptr().heap() }
            {
                let block = AllocatedBlock::new(old.ptr().as_non_null(), size);
                return Some(ReallocOutcome::InPlace { block });
            }
        }

        // SAFETY: the caller keeps the current-thread heap's local allocation state
        // exclusive and `layout` is validated.
        unsafe {
            finish_realloc_move(old, layout, |dest_layout| {
                self.alloc_request(dest_layout, None)
            })
        }
    }
}

/// The allocation a reallocation of `p` replaces.
pub(crate) enum ReallocTarget {
    /// `p` is null: allocate afresh.
    Fresh,
    Existing(OldAllocation),
    /// `p` failed validation.
    Invalid,
}

/// Classifies `p` as the allocation a reallocation replaces.
///
/// # Safety
/// A nonnull `p` must identify a live allocation returned by this allocator
/// whose page-map registration, page and block metadata, and backing remain
/// readable and stable without concurrent free, realloc, or teardown for as
/// long as the returned `OldAllocation` is used. Diagnostic callbacks and their
/// opaque arguments must remain valid, must not incompatibly reenter allocator
/// state, and must not unwind.
pub(crate) unsafe fn resolve_realloc_target(p: *mut c_void) -> ReallocTarget {
    if p.is_null() {
        return ReallocTarget::Fresh;
    }
    // SAFETY: the caller keeps this nonnull allocator allocation and its
    // metadata stable through use of the returned witness.
    let lookup = unsafe { validate_pointer(p, "realloc") };
    let PointerLookup::Valid {
        user,
        page,
        location,
    } = lookup
    else {
        return ReallocTarget::Invalid;
    };
    // SAFETY: `PointerLookup::Valid` proves `user` belongs to `page` and
    // supplies the block location derived by the validation boundary. The
    // caller keeps that geometry live and stable through the returned witness.
    unsafe {
        let usable = page.usable_size_at(location);
        ReallocTarget::Existing(OldAllocation::from_validated_parts(user, usable, page))
    }
}

impl ThreadHeapPtr {
    /// # Safety
    /// `self` must resolve to a live initialized heap owned by the current thread
    /// (or the empty sentinel accepted by the lazy/default heap protocol), with
    /// exclusive local allocation mutation and no concurrent teardown or non-protocol
    /// mutation. Protocol atomic remote-free publication is permitted. `p` must be null
    /// or identify a live allocator allocation whose page and block metadata remain
    /// stable, without concurrent free or realloc, until this operation returns or
    /// consumes it. The temporary `OldAllocation` witness does not extend those
    /// lifetimes. `layout.zeroed()` specifies whether newly added bytes must be zeroed.
    ///
    /// Invalid pointer validation returns null without freeing `p`. Heap-localization or core
    /// allocation failure after valid pointer classification leaves the old allocation live. A null
    /// `p` requests a new allocation. An in-place success returns the still-live old allocation; a
    /// moved success copies the preserved prefix, frees the old allocation, and returns the new one.
    #[inline(always)]
    pub(crate) unsafe fn realloc_layout(
        self,
        p: *mut c_void,
        layout: LayoutRequest,
        shrink: ShrinkPolicy,
    ) -> Option<ReallocOutcome> {
        let scope = ThreadScope::new();
        let old = match unsafe { resolve_realloc_target(p) } {
            ReallocTarget::Fresh => None,
            ReallocTarget::Existing(old) => Some(old),
            ReallocTarget::Invalid => return None,
        };
        let theap = unsafe { resolve_theap_or_default(Some(self)) }?;
        // SAFETY: resolution returns the current thread's heap, of which the caller holds
        // no token or page proof; `old` is the validated target.
        unsafe {
            let token = HeapToken::new(ThreadHeapLocal::new_unchecked(&scope, theap));
            token.realloc_validated(old, layout, shrink)
        }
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
    rimalloc_export_msvc_aliases,
    rimalloc_osx_interpose
))]
#[inline]
pub unsafe fn realloc(p: *mut c_void, newsize: usize) -> *mut c_void {
    unsafe { realloc_with_usable(p, newsize, Zeroed::No, ShrinkPolicy::MayShrink) }
        .map_or(core::ptr::null_mut(), ReallocOutcome::as_c_void)
}

/// # Safety
/// `p` must be null or identify a live allocation returned by this allocator.
#[cfg(rimalloc_export_msvc_aliases)]
pub(crate) unsafe fn recalloc(p: *mut c_void, count: usize, size: usize) -> *mut c_void {
    let Some(layout) = calloc_layout_or_report(count, size) else {
        return core::ptr::null_mut();
    };
    unsafe { default_theap().realloc_layout(p, layout, ShrinkPolicy::MayShrink) }
        .map_or(core::ptr::null_mut(), ReallocOutcome::as_c_void)
}

/// Internal default-heap reallocation returning pre/post usable block sizes.
///
/// # Safety
/// `p` must be null or a live allocation returned by this allocator.
#[inline]
pub(crate) unsafe fn realloc_with_usable(
    p: *mut c_void,
    newsize: usize,
    zeroed: Zeroed,
    shrink: ShrinkPolicy,
) -> Option<ReallocOutcome> {
    let layout = malloc_layout_or_report(newsize, zeroed)?;
    unsafe { default_theap().realloc_layout(p, layout, shrink) }
}

impl HeapPtr {
    /// Internal isolated-heap reallocation returning pre/post usable block sizes.
    ///
    /// # Safety
    /// `self` must be a live heap owned by the calling thread, and `p` must be null
    /// or a live allocation belonging to `self`.
    #[inline]
    pub(crate) unsafe fn realloc_with_usable(
        self,
        p: *mut c_void,
        newsize: usize,
        zeroed: Zeroed,
        shrink: ShrinkPolicy,
    ) -> Option<ReallocOutcome> {
        let layout = malloc_layout_or_report(newsize, zeroed)?;
        let theap = unsafe { self.theap() }?;
        unsafe { theap.realloc_layout(p, layout, shrink) }
    }
}

// Runs on every platform, unlike the Unix child-process tests in `alloc/tests.rs`:
// `realloc` is otherwise reached only from the interposed C entry points.
// Miri cannot map memory.
#[cfg(all(test, not(miri)))]
mod tests {
    use super::realloc;
    use crate::allocator::alloc::malloc;
    use crate::allocator::free::free;

    #[test]
    fn realloc_grows_shrinks_and_preserves_contents() {
        unsafe {
            let p = malloc(24).cast::<u8>();
            assert!(!p.is_null());
            p.write_bytes(0x5a, 24);
            let grown = realloc(p.cast(), 64 << 10).cast::<u8>();
            assert!(!grown.is_null());
            assert!(
                core::slice::from_raw_parts(grown, 24)
                    .iter()
                    .all(|&b| b == 0x5a)
            );
            let shrunk = realloc(grown.cast(), 8).cast::<u8>();
            assert!(!shrunk.is_null());
            assert!(
                core::slice::from_raw_parts(shrunk, 8)
                    .iter()
                    .all(|&b| b == 0x5a)
            );
            let fresh = realloc(core::ptr::null_mut(), 16);
            assert!(!fresh.is_null());
            free(fresh);
            free(shrunk.cast());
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
