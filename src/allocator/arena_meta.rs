//! Arena metadata page allocator.

use core::mem::offset_of;
use core::num::NonZeroU32;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicPtr, Ordering};

use crate::allocator::arena::{ARENA_SLICE_ALIGN, ARENA_SLICE_SIZE, META_PAGE_SIZE};
use crate::allocator::arena::{arenas_alloc_aligned, arenas_free_slices};
use crate::allocator::init::heap_main;
use crate::allocator::options::{OptionId, option_is_enabled};
use crate::allocator::os::{
    OsAllocation, os_secure_guard_page_size, os_set_secure_guard_at, os_set_secure_guard_before,
    os_zalloc,
};
use crate::internal::SECURE_MODE;
use crate::internal::bitmap::{BCHUNK_BITS, BCHUNK_SIZE, BFIELD_BITS_SHIFT, BinnedBitmap};
use crate::types::{BlockIndex, MemId, ptr_align_down, ptr_is_aligned};

pub const META_BLOCK_SIZE: usize = 1 << (16 - BFIELD_BITS_SHIFT);
pub const META_BLOCKS_PER_PAGE: usize = META_PAGE_SIZE / META_BLOCK_SIZE;
pub const META_MAX_SIZE: usize = BCHUNK_SIZE * META_BLOCK_SIZE;

#[repr(C)]
pub(crate) struct MetaPage {
    next: Option<NonNull<MetaPage>>,
    blocks_free: BinnedBitmap,
}

static META_PAGES: AtomicPtr<MetaPage> = AtomicPtr::new(ptr::null_mut());

#[inline]
fn meta_page_list_head() -> Option<NonNull<MetaPage>> {
    NonNull::new(META_PAGES.load(Ordering::Acquire))
}

#[inline]
fn meta_page_list_changed_since(head: Option<NonNull<MetaPage>>) -> bool {
    meta_page_list_head() != head
}

/// # Safety
///
/// `mpage` must point to a live meta page from the published stack.
#[inline]
unsafe fn meta_page_next(mpage: NonNull<MetaPage>) -> Option<NonNull<MetaPage>> {
    unsafe { (*mpage.as_ptr()).next }
}

/// # Safety
///
/// `mpage` must be a fully initialized meta page that has not yet been
/// published on the global meta-page stack.
#[inline]
unsafe fn meta_page_publish(mpage: NonNull<MetaPage>) -> NonNull<MetaPage> {
    unsafe {
        let mut old = meta_page_list_head();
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

#[inline]
fn meta_block_index(raw: usize) -> BlockIndex {
    crate::internal::alloc_debug_assert!(raw <= u32::MAX as usize);
    BlockIndex(raw as u32)
}

#[inline]
fn meta_block_count(block_count: usize) -> NonZeroU32 {
    crate::internal::alloc_debug_assert!(block_count > 0 && block_count <= u32::MAX as usize);
    unsafe { NonZeroU32::new_unchecked(block_count as u32) }
}

/// # Safety
///
/// `p` must point inside a meta allocation managed by the arena-meta allocator.
#[inline]
unsafe fn meta_page_of_ptr(p: *mut u8) -> *mut MetaPage {
    unsafe {
        ptr_align_down(p, ARENA_SLICE_ALIGN)
            .add(os_secure_guard_page_size())
            .cast::<MetaPage>()
    }
}

/// # Safety
///
/// `mpage` must point to a live meta page, and `block_index` must be within the
/// page's meta block range.
#[inline]
unsafe fn meta_block_start(mpage: NonNull<MetaPage>, block_index: BlockIndex) -> NonNull<u8> {
    let block_idx = block_index.0 as usize;
    let guard_size = os_secure_guard_page_size();
    crate::internal::alloc_debug_assert!(ptr_is_aligned(
        unsafe { mpage.as_ptr().cast::<u8>().sub(guard_size) },
        ARENA_SLICE_ALIGN
    ));
    crate::internal::alloc_debug_assert!(block_idx < META_BLOCKS_PER_PAGE);
    let p = unsafe {
        mpage
            .as_ptr()
            .cast::<u8>()
            .sub(guard_size)
            .add(block_idx * META_BLOCK_SIZE)
    };
    crate::internal::alloc_debug_assert!(mpage.as_ptr() == unsafe { meta_page_of_ptr(p) });
    // SAFETY: `p` lies inside the live slice allocation containing `mpage`.
    unsafe { NonNull::new_unchecked(p) }
}

unsafe fn alloc_meta_page() -> Option<NonNull<MetaPage>> {
    unsafe {
        let alloc = arenas_alloc_aligned(
            heap_main(),
            META_PAGE_SIZE,
            ARENA_SLICE_ALIGN,
            true,
            !SECURE_MODE,
        )?;
        let base = alloc.as_ptr();
        let memid = alloc.memid;
        crate::internal::alloc_debug_assert!(ptr_is_aligned(base, ARENA_SLICE_ALIGN));
        if !memid.initially_zero() {
            crate::pal::memset_fast(base, 0, ARENA_SLICE_SIZE);
        }

        if SECURE_MODE {
            os_set_secure_guard_at(base, memid);
            os_set_secure_guard_before(base.add(META_PAGE_SIZE), memid);
        }

        let mpage =
            NonNull::new_unchecked(base.add(os_secure_guard_page_size()).cast::<MetaPage>());
        BinnedBitmap::init_in_place(
            ptr::addr_of_mut!((*mpage.as_ptr()).blocks_free),
            META_BLOCKS_PER_PAGE,
        );
        let mpage_size =
            offset_of!(MetaPage, blocks_free) + BinnedBitmap::layout(META_BLOCKS_PER_PAGE).bytes;
        let info_blocks = mpage_size.div_ceil(META_BLOCK_SIZE);
        let guard_blocks = os_secure_guard_page_size().div_ceil(META_BLOCK_SIZE);
        crate::internal::alloc_debug_assert!(info_blocks + 2 * guard_blocks < META_BLOCKS_PER_PAGE);
        BinnedBitmap::from_raw(ptr::addr_of!((*mpage.as_ptr()).blocks_free)).init_set_range(
            info_blocks + guard_blocks,
            META_BLOCKS_PER_PAGE - info_blocks - 2 * guard_blocks,
        );

        Some(meta_page_publish(mpage))
    }
}

/// # Safety
///
/// The returned allocation, when `Some`, must be released with `meta_free`
/// using its paired `memid`.
pub(crate) unsafe fn meta_zalloc(size: usize) -> Option<OsAllocation> {
    unsafe {
        let size = size.checked_next_multiple_of(META_BLOCK_SIZE)?;
        if size == 0 || size > META_MAX_SIZE {
            return None;
        }
        let block_count = size / META_BLOCK_SIZE;
        crate::internal::alloc_debug_assert!(block_count > 0 && block_count < BCHUNK_BITS);
        let meta_block_count = meta_block_count(block_count);

        let try_alloc_from_meta_page = |mpage: NonNull<MetaPage>| -> Option<OsAllocation> {
            let block_idx = BinnedBitmap::from_raw(ptr::addr_of!((*mpage.as_ptr()).blocks_free))
                .try_find_and_clear(0, block_count)?;
            let block_index = meta_block_index(block_idx);
            Some(OsAllocation {
                ptr: meta_block_start(mpage, block_index),
                memid: MemId::meta(mpage, block_index, meta_block_count),
            })
        };

        loop {
            let mpage0 = meta_page_list_head();
            let mut mpage = mpage0;
            while let Some(cur) = mpage {
                if let Some(alloc) = try_alloc_from_meta_page(cur) {
                    return Some(alloc);
                }
                mpage = meta_page_next(cur);
            }

            if meta_page_list_changed_since(mpage0) {
                continue;
            }

            if let Some(fresh) = alloc_meta_page()
                && let Some(alloc) = try_alloc_from_meta_page(fresh)
            {
                return Some(alloc);
            }

            if option_is_enabled(OptionId::DisallowOsAlloc) {
                return None;
            }
            return os_zalloc(size);
        }
    }
}

/// # Safety
///
/// `p` may be null. Otherwise `p`, `size`, and `memid` must describe a live
/// allocation returned by `meta_zalloc` or its arena fallback.
pub(crate) unsafe fn meta_free(p: *mut u8, size: usize, memid: MemId) {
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
            crate::internal::alloc_debug_assert!(size.div_ceil(META_BLOCK_SIZE) == block_count);
            crate::internal::alloc_debug_assert!(meta_page_of_ptr(p) == meta_page.as_ptr());
            crate::internal::alloc_debug_assert!(block_idx + block_count <= META_BLOCKS_PER_PAGE);
            let blocks_free =
                BinnedBitmap::from_raw(ptr::addr_of!((*meta_page.as_ptr()).blocks_free));
            crate::internal::alloc_debug_assert!(blocks_free.all_clear(block_idx, block_count));
            crate::pal::memset_fast(
                meta_block_start(meta_page, block_index).as_ptr(),
                0,
                block_count * META_BLOCK_SIZE,
            );
            blocks_free.set_range(block_idx, block_count);
        } else {
            arenas_free_slices(p, size, memid);
        }
    }
}
