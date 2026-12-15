//! Arena metadata page allocator.

use core::ffi::c_void;
use core::mem::offset_of;
use core::num::NonZeroU32;
use core::ptr;
use core::sync::atomic::{AtomicPtr, Ordering};

use crate::allocator::arena::{MI_ARENA_SLICE_ALIGN, MI_ARENA_SLICE_SIZE, MI_META_PAGE_SIZE};
use crate::internal::bitmap::{BCHUNK_BITS, BCHUNK_SIZE, BFIELD_BITS_SHIFT, BinnedBitmap};
use crate::types::{BlockIndex, MemId};
use crate::allocator::arena::{_mi_arenas_alloc_aligned, _mi_arenas_free};
use crate::internal::{_mi_align_down_ptr, _mi_align_up, _mi_is_aligned, MI_SECURE};
use crate::allocator::init::mi_heap_main;
use crate::allocator::os::{
    OsAllocation, _mi_os_secure_guard_page_set_at, _mi_os_secure_guard_page_set_before,
    _mi_os_secure_guard_page_size, _mi_os_zalloc,
};

pub const MI_META_BLOCK_SIZE: usize = 1 << (16 - BFIELD_BITS_SHIFT);
pub const MI_META_BLOCKS_PER_PAGE: usize = MI_META_PAGE_SIZE / MI_META_BLOCK_SIZE;
pub const MI_META_MAX_SIZE: usize = BCHUNK_SIZE * MI_META_BLOCK_SIZE;

#[repr(C)]
struct MetaPage {
    next: *mut MetaPage,
    memid: MemId,
    blocks_free: BinnedBitmap,
}

static MI_META_PAGES: AtomicPtr<MetaPage> = AtomicPtr::new(ptr::null_mut());

#[inline]
fn mi_meta_page_list_head() -> *mut MetaPage {
    MI_META_PAGES.load(Ordering::Acquire)
}

#[inline]
fn mi_meta_page_list_changed_since(head: *mut MetaPage) -> bool {
    mi_meta_page_list_head() != head
}

/// # Safety
///
/// `mpage` must point to a live meta page from the published stack.
#[inline]
unsafe fn mi_meta_page_next(mpage: *mut MetaPage) -> *mut MetaPage {
    unsafe { (*mpage).next }
}

/// # Safety
///
/// `mpage` must be a fully initialized meta page that has not yet been
/// published on the global meta-page stack.
#[inline]
unsafe fn mi_meta_page_publish(mpage: *mut MetaPage) -> *mut MetaPage {
    unsafe {
        let mut old = mi_meta_page_list_head();
        loop {
            (*mpage).next = old;
            match MI_META_PAGES.compare_exchange_weak(
                old,
                mpage,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return mpage,
                Err(actual) => old = actual,
            }
        }
    }
}

#[inline]
fn meta_block_index(raw: usize) -> BlockIndex {
    crate::internal::mi_assert_internal!(raw <= u32::MAX as usize);
    BlockIndex(raw as u32)
}

#[inline]
fn meta_block_count(block_count: usize) -> NonZeroU32 {
    crate::internal::mi_assert_internal!(block_count > 0 && block_count <= u32::MAX as usize);
    unsafe { NonZeroU32::new_unchecked(block_count as u32) }
}

#[inline]
unsafe fn mi_meta_memid(
    mpage: *mut MetaPage,
    block_index: BlockIndex,
    block_count: NonZeroU32,
) -> MemId {
    unsafe {
        crate::internal::mi_assert_internal!(!mpage.is_null());
        MemId::meta(
            core::ptr::NonNull::new_unchecked(mpage.cast()),
            block_index,
            block_count,
        )
    }
}

/// # Safety
///
/// `p` must point inside a meta allocation managed by the arena-meta allocator.
#[inline]
unsafe fn mi_meta_page_of_ptr(p: *mut c_void) -> *mut MetaPage {
    unsafe {
        (_mi_align_down_ptr(p, MI_ARENA_SLICE_ALIGN).cast::<u8>())
            .add(_mi_os_secure_guard_page_size())
            .cast::<MetaPage>()
    }
}

/// # Safety
///
/// `mpage` must point to a live meta page, and `block_idx` must be within the
/// page's meta block range.
#[inline]
unsafe fn mi_meta_block_start(
    mpage: *mut MetaPage,
    block_index: BlockIndex,
) -> *mut c_void {
    let block_idx = block_index.0 as usize;
    let guard_size = _mi_os_secure_guard_page_size();
    crate::internal::mi_assert_internal!(_mi_is_aligned(
        unsafe { mpage.cast::<u8>().sub(guard_size).cast() },
        MI_ARENA_SLICE_ALIGN
    ));
    crate::internal::mi_assert_internal!(block_idx < MI_META_BLOCKS_PER_PAGE);
    let p = unsafe {
        mpage
            .cast::<u8>()
            .sub(guard_size)
            .add(block_idx * MI_META_BLOCK_SIZE)
            .cast::<c_void>()
    };
    crate::internal::mi_assert_internal!(mpage == unsafe { mi_meta_page_of_ptr(p) });
    p
}

unsafe fn mi_meta_page_zalloc() -> *mut MetaPage {
    unsafe {
        let Some(alloc) = _mi_arenas_alloc_aligned(
            mi_heap_main(),
            MI_META_PAGE_SIZE,
            MI_ARENA_SLICE_ALIGN,
            true,
            !MI_SECURE,
        ) else {
            return ptr::null_mut();
        };
        let base = alloc.as_ptr().cast::<u8>();
        let memid = alloc.memid;
        crate::internal::mi_assert_internal!(_mi_is_aligned(base.cast(), MI_ARENA_SLICE_ALIGN));
        if !memid.initially_zero() {
            crate::pal::memset_fast(base, 0, MI_ARENA_SLICE_SIZE);
        }

        if MI_SECURE {
            _mi_os_secure_guard_page_set_at(base.cast(), memid);
            _mi_os_secure_guard_page_set_before(base.add(MI_META_PAGE_SIZE).cast(), memid);
        }

        let mpage = base
            .add(_mi_os_secure_guard_page_size())
            .cast::<MetaPage>();
        (*mpage).memid = memid;
        BinnedBitmap::init_in_place(
            ptr::addr_of_mut!((*mpage).blocks_free),
            MI_META_BLOCKS_PER_PAGE,
            true,
        );
        let mpage_size = offset_of!(MetaPage, blocks_free)
            + BinnedBitmap::layout(MI_META_BLOCKS_PER_PAGE).bytes;
        let info_blocks = mpage_size.div_ceil(MI_META_BLOCK_SIZE);
        let guard_blocks = _mi_os_secure_guard_page_size().div_ceil(MI_META_BLOCK_SIZE);
        crate::internal::mi_assert_internal!(
            info_blocks + 2 * guard_blocks < MI_META_BLOCKS_PER_PAGE
        );
        BinnedBitmap::from_raw(ptr::addr_of!((*mpage).blocks_free)).init_set_range(
            info_blocks + guard_blocks,
            MI_META_BLOCKS_PER_PAGE - info_blocks - 2 * guard_blocks,
        );

        mi_meta_page_publish(mpage)
    }
}

/// # Safety
///
/// The returned allocation, when `Some`, must be released with `_mi_meta_free`
/// using its paired `memid`.
pub(crate) unsafe fn _mi_meta_zalloc(size: usize) -> Option<OsAllocation> {
    unsafe {
        let size = _mi_align_up(size, MI_META_BLOCK_SIZE);
        if size == 0 || size > MI_META_MAX_SIZE {
            return None;
        }
        let block_count = size.div_ceil(MI_META_BLOCK_SIZE);
        crate::internal::mi_assert_internal!(block_count > 0 && block_count < BCHUNK_BITS);
        let meta_block_count = meta_block_count(block_count);

        loop {
            let mpage0 = mi_meta_page_list_head();
            let mut mpage = mpage0;
            while !mpage.is_null() {
                if let Some(block_idx) =
                    BinnedBitmap::from_raw(ptr::addr_of!((*mpage).blocks_free))
                        .try_find_and_clear(0, block_count)
                {
                    let block_index = meta_block_index(block_idx);
                    let ptr = core::ptr::NonNull::new(mi_meta_block_start(mpage, block_index))?;
                    return Some(OsAllocation {
                        ptr,
                        memid: mi_meta_memid(mpage, block_index, meta_block_count),
                    });
                }
                mpage = mi_meta_page_next(mpage);
            }

            if mi_meta_page_list_changed_since(mpage0) {
                continue;
            }

            mpage = mi_meta_page_zalloc();
            if !mpage.is_null()
                && let Some(block_idx) =
                    BinnedBitmap::from_raw(ptr::addr_of!((*mpage).blocks_free))
                        .try_find_and_clear(0, block_count)
            {
                let block_index = meta_block_index(block_idx);
                let ptr = core::ptr::NonNull::new(mi_meta_block_start(mpage, block_index))?;
                return Some(OsAllocation {
                    ptr,
                    memid: mi_meta_memid(mpage, block_index, meta_block_count),
                });
            }

            return _mi_os_zalloc(size);
        }
    }
}

/// # Safety
///
/// `p` may be null. Otherwise `p`, `size`, and `memid` must describe a live
/// allocation returned by `_mi_meta_zalloc` or its arena fallback.
pub(crate) unsafe fn _mi_meta_free(p: *mut c_void, size: usize, memid: MemId) {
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
            let mpage = meta_page.as_ptr().cast::<MetaPage>();
            crate::internal::mi_assert_internal!(
                size.div_ceil(MI_META_BLOCK_SIZE) == block_count
            );
            crate::internal::mi_assert_internal!(mi_meta_page_of_ptr(p) == mpage);
            crate::internal::mi_assert_internal!(
                block_idx + block_count <= MI_META_BLOCKS_PER_PAGE
            );
            let blocks_free = BinnedBitmap::from_raw(ptr::addr_of!((*mpage).blocks_free));
            crate::internal::mi_assert_internal!(blocks_free.all_clear(block_idx, block_count));
            crate::pal::memset_fast(
                mi_meta_block_start(mpage, block_index).cast::<u8>(),
                0,
                block_count * MI_META_BLOCK_SIZE,
            );
            blocks_free.set_range(block_idx, block_count);
        } else {
            _mi_arenas_free(p, size, memid);
        }
    }
}
