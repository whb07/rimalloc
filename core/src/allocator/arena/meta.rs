//! Arena metadata page allocator.

use core::mem::offset_of;
use core::num::NonZeroU32;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicPtr, Ordering};

use crate::allocator::arena::{ARENA_SLICE_ALIGN, ARENA_SLICE_SIZE, META_PAGE_SIZE, free_slices};
use crate::allocator::init::heap_main;
use crate::allocator::memid::{BlockIndex, MemId};
use crate::allocator::model_trace::model_event;
use crate::allocator::options;
use crate::allocator::os::{self, OsAllocation};
use crate::allocator::ptr::{ptr_align_down, ptr_is_aligned};
use crate::allocator::scalar::NumaNode;
use crate::internal::bitmap::{
    BCHUNK_BITS, BCHUNK_SIZE, BFIELD_BITS_SHIFT, BinnedBitmap, BinnedBitmapRef,
};
use crate::internal::{SECURE_MODE, alloc_debug_assert};
use crate::pal::{Memory as _, Pal};

pub const META_BLOCK_SIZE: usize = 1 << (16 - BFIELD_BITS_SHIFT);
pub const META_BLOCKS_PER_PAGE: usize = META_PAGE_SIZE / META_BLOCK_SIZE;
pub const META_MAX_SIZE: usize = BCHUNK_SIZE * META_BLOCK_SIZE;

#[repr(C)]
pub struct MetaPage {
    next: Option<NonNull<MetaPage>>,
    numa_node: NumaNode,
    blocks_free: BinnedBitmap,
}

static META_PAGES: AtomicPtr<MetaPage> = AtomicPtr::new(ptr::null_mut());

impl MetaPage {
    #[inline]
    fn list_head() -> Option<NonNull<Self>> {
        NonNull::new(META_PAGES.load(Ordering::Acquire))
    }

    #[inline]
    fn list_changed_since(head: Option<NonNull<Self>>) -> bool {
        Self::list_head() != head
    }

    /// # Safety
    /// `mpage` must point to a live meta page whose `blocks_free` bitmap stays valid for `'a`.
    #[inline(always)]
    unsafe fn blocks_free<'a>(mpage: NonNull<Self>) -> BinnedBitmapRef<'a> {
        unsafe { BinnedBitmap::from_raw(ptr::addr_of!((*mpage.as_ptr()).blocks_free)) }
    }

    /// # Safety
    ///
    /// `mpage` must point to a live meta page from the published stack.
    #[inline]
    unsafe fn next(mpage: NonNull<Self>) -> Option<NonNull<Self>> {
        unsafe { (*mpage.as_ptr()).next }
    }

    /// # Safety
    ///
    /// `mpage` must point to a live meta page from the published stack.
    #[inline]
    unsafe fn numa_node(mpage: NonNull<Self>) -> NumaNode {
        unsafe { (*mpage.as_ptr()).numa_node }
    }

    /// # Safety
    ///
    /// `mpage` must be a fully initialized meta page that has not yet been
    /// published on the global meta-page stack.
    #[inline]
    unsafe fn publish(mpage: NonNull<Self>) -> NonNull<Self> {
        unsafe {
            let mut old = Self::list_head();
            loop {
                (*mpage.as_ptr()).next = old;
                let old_raw = old.map_or(ptr::null_mut(), NonNull::as_ptr);
                match META_PAGES.compare_exchange_weak(
                    old_raw,
                    mpage.as_ptr(),
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => return mpage,
                    Err(actual) => old = NonNull::new(actual),
                }
            }
        }
    }

    /// # Safety
    ///
    /// `p` must point inside a meta allocation managed by the arena-meta allocator.
    #[inline]
    unsafe fn of_ptr<P: Pal>(p: *mut u8) -> *mut Self {
        unsafe {
            ptr_align_down(p, ARENA_SLICE_ALIGN)
                .add(os::secure_guard_page_size::<P>())
                .cast::<Self>()
        }
    }

    /// # Safety
    ///
    /// `mpage` must point to a live meta page, and `block_index` must be within the
    /// page's meta block range.
    #[inline]
    unsafe fn block_start<P: Pal>(mpage: NonNull<Self>, block_index: BlockIndex) -> NonNull<u8> {
        let block_idx = block_index.0 as usize;
        let guard_size = os::secure_guard_page_size::<P>();
        alloc_debug_assert!(ptr_is_aligned(
            unsafe { mpage.as_ptr().cast::<u8>().sub(guard_size) },
            ARENA_SLICE_ALIGN
        ));
        alloc_debug_assert!(block_idx < META_BLOCKS_PER_PAGE);
        let p = unsafe {
            mpage
                .as_ptr()
                .cast::<u8>()
                .sub(guard_size)
                .add(block_idx * META_BLOCK_SIZE)
        };
        alloc_debug_assert!(mpage.as_ptr() == unsafe { Self::of_ptr::<P>(p) });
        // SAFETY: `p` lies inside the live slice allocation containing `mpage`.
        unsafe { NonNull::new_unchecked(p) }
    }

    unsafe fn alloc<P: Pal>(numa_node: NumaNode) -> Option<NonNull<Self>> {
        unsafe {
            let alloc = heap_main::<P>().alloc_aligned_from_arenas::<P>(
                META_PAGE_SIZE,
                ARENA_SLICE_ALIGN,
                true,
                !SECURE_MODE || !P::Memory::SOURCE.has_os_alloc(),
                numa_node,
            )?;
            let base = alloc.as_ptr();
            let memid = alloc.memid;
            alloc_debug_assert!(ptr_is_aligned(base, ARENA_SLICE_ALIGN));
            if !memid.initially_zero() {
                crate::pal::memset_fast::<P>(base, 0, ARENA_SLICE_SIZE);
            }

            let guard_size = os::secure_guard_page_size::<P>();
            if guard_size > 0 {
                // A failed decommit is reported as a warning; the page then stays
                // usable metadata padding, only without overrun detection.
                let _ = os::set_secure_guard_at::<P>(base, memid);
                let _ = os::set_secure_guard_at::<P>(base.add(META_PAGE_SIZE - guard_size), memid);
            }

            let mpage = NonNull::new_unchecked(base.add(guard_size).cast::<Self>());
            // Record the backing arena's locality when it matches the request;
            // if allocation already fell back to a foreign arena (e.g. under
            // `MAX_ARENAS` or `disallow_os_alloc`), mark `Any` so later callers
            // on `numa_node` reuse this page instead of carving another one.
            (*mpage.as_ptr()).numa_node = memid.as_arena().map_or_else(
                || numa_node,
                |a| {
                    let arena_numa = a.arena().numa_node();
                    if arena_numa.is_suitable_for(numa_node) {
                        arena_numa
                    } else {
                        NumaNode::Any
                    }
                },
            );
            BinnedBitmap::init_in_place(
                ptr::addr_of_mut!((*mpage.as_ptr()).blocks_free),
                META_BLOCKS_PER_PAGE,
            );
            let mpage_size =
                offset_of!(Self, blocks_free) + BinnedBitmap::layout(META_BLOCKS_PER_PAGE).bytes;
            let info_blocks = mpage_size.div_ceil(META_BLOCK_SIZE);
            let guard_blocks = guard_size.div_ceil(META_BLOCK_SIZE);
            alloc_debug_assert!(info_blocks + 2 * guard_blocks < META_BLOCKS_PER_PAGE);
            Self::blocks_free(mpage).init_set_range(
                info_blocks + guard_blocks,
                META_BLOCKS_PER_PAGE - info_blocks - 2 * guard_blocks,
            );

            Some(Self::publish(mpage))
        }
    }
}

#[inline]
fn meta_block_index(raw: usize) -> BlockIndex {
    alloc_debug_assert!(raw <= u32::MAX as usize);
    BlockIndex(raw as u32)
}

#[inline]
fn meta_block_count(block_count: usize) -> NonZeroU32 {
    alloc_debug_assert!(block_count > 0 && block_count <= u32::MAX as usize);
    unsafe { NonZeroU32::new_unchecked(block_count as u32) }
}

/// Allocates zeroed metadata, from a meta page on the calling thread's NUMA
/// node when there is one.
///
/// # Safety
///
/// The returned allocation, when `Some`, must be released with `meta::free`
/// using its paired `memid`.
pub unsafe fn zalloc<P: Pal>(size: usize) -> Option<OsAllocation> {
    unsafe {
        let size = size.checked_next_multiple_of(META_BLOCK_SIZE)?;
        if size == 0 || size > META_MAX_SIZE {
            return None;
        }
        let block_count = size / META_BLOCK_SIZE;
        alloc_debug_assert!(block_count > 0 && block_count < BCHUNK_BITS);
        let meta_block_count = meta_block_count(block_count);

        let try_alloc_from_meta_page = |mpage: NonNull<MetaPage>| -> Option<OsAllocation> {
            let block_idx = MetaPage::blocks_free(mpage).try_find_and_clear(0, block_count)?;
            let block_index = meta_block_index(block_idx);
            Some(OsAllocation {
                ptr: MetaPage::block_start::<P>(mpage, block_index),
                memid: MemId::meta(mpage, block_index, meta_block_count),
            })
        };

        // The first block free in a meta page suitable for `wanted`, from `mpage` on.
        let alloc_from_list = |mut mpage: Option<NonNull<MetaPage>>, wanted: NumaNode| {
            while let Some(cur) = mpage {
                if MetaPage::numa_node(cur).is_suitable_for(wanted)
                    && let Some(alloc) = try_alloc_from_meta_page(cur)
                {
                    return Some(alloc);
                }
                mpage = MetaPage::next(cur);
            }
            None
        };

        let numa_node = os::effective_numa_node::<P>();
        loop {
            let mpage0 = MetaPage::list_head();
            if let Some(alloc) = alloc_from_list(mpage0, numa_node) {
                return Some(alloc);
            }

            if MetaPage::list_changed_since(mpage0) {
                continue;
            }

            if let Some(fresh) = MetaPage::alloc::<P>(numa_node)
                && let Some(alloc) = try_alloc_from_meta_page(fresh)
            {
                return Some(alloc);
            }

            // Graceful fallback before raw OS allocation or OOM: reuse a meta
            // page from another NUMA node if allocating a local one failed.
            if !numa_node.is_any()
                && let Some(alloc) = alloc_from_list(MetaPage::list_head(), NumaNode::Any)
            {
                return Some(alloc);
            }

            if options::disallow_os_alloc::<P>() {
                return None;
            }
            return os::zalloc::<P>(size, numa_node);
        }
    }
}

/// # Safety
///
/// `p` may be null. Otherwise `p`, `size`, and `memid` must describe a live
/// allocation returned by `meta::zalloc` or its arena fallback.
pub unsafe fn free<P: Pal>(p: *mut u8, size: usize, memid: MemId) {
    unsafe {
        if p.is_null() {
            return;
        }
        if let MemId::Meta {
            meta_page,
            block_index,
            block_count,
            ..
        } = memid
        {
            let block_count = block_count.get() as usize;
            let block_idx = block_index.0 as usize;
            alloc_debug_assert!(size.div_ceil(META_BLOCK_SIZE) == block_count);
            alloc_debug_assert!(MetaPage::of_ptr::<P>(p) == meta_page.as_ptr());
            alloc_debug_assert!(block_idx + block_count <= META_BLOCKS_PER_PAGE);
            let blocks_free = MetaPage::blocks_free(meta_page);
            alloc_debug_assert!(blocks_free.all_clear(block_idx, block_count));
            crate::pal::memset_fast::<P>(
                MetaPage::block_start::<P>(meta_page, block_index).as_ptr(),
                0,
                block_count * META_BLOCK_SIZE,
            );
            blocks_free.set_range(block_idx, block_count);
        } else {
            model_event!(@record_release memid, 0);
            free_slices::<P>(p, size, memid);
        }
    }
}
