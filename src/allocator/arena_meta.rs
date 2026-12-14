//! Mechanical translation of `src/arena-meta.c`.

#![allow(non_camel_case_types, non_upper_case_globals)]

use core::ffi::c_void;
use core::mem::offset_of;
use core::num::NonZeroU32;
use core::ptr;

use crate::allocator::arena::{MI_ARENA_SLICE_ALIGN, MI_ARENA_SLICE_SIZE, MI_META_PAGE_SIZE};
use crate::internal::bitmap::{BCHUNK_BITS, BCHUNK_SIZE, BFIELD_BITS_SHIFT, BinnedBitmap};
use crate::core_types::{BlockIndex, MemId};
use crate::allocator::arena::{_mi_arenas_alloc_aligned, _mi_arenas_free};
use crate::internal::{_mi_align_down_ptr, _mi_align_up, _mi_is_aligned, MI_SECURE};
use crate::allocator::init::mi_heap_main;
use crate::allocator::os::{
    _mi_os_secure_guard_page_set_at, _mi_os_secure_guard_page_set_before,
    _mi_os_secure_guard_page_size, _mi_os_zalloc,
};

mod pages;
use pages::{
    mi_meta_page_list_changed_since, mi_meta_page_list_head, mi_meta_page_next,
    mi_meta_page_publish,
};

pub const MI_META_BLOCK_SIZE: usize = 1 << (16 - BFIELD_BITS_SHIFT);
pub const MI_META_BLOCKS_PER_PAGE: usize = MI_META_PAGE_SIZE / MI_META_BLOCK_SIZE;
pub const MI_META_MAX_SIZE: usize = BCHUNK_SIZE * MI_META_BLOCK_SIZE;

#[repr(C)]
pub struct mi_meta_page_s {
    pub next: *mut mi_meta_page_t,
    pub memid: MemId,
    pub blocks_free: BinnedBitmap,
}

pub type mi_meta_page_t = mi_meta_page_s;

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
    mpage: *mut mi_meta_page_t,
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
pub unsafe fn mi_meta_page_of_ptr(p: *mut c_void) -> *mut mi_meta_page_t {
    unsafe {
        (_mi_align_down_ptr(p, MI_ARENA_SLICE_ALIGN).cast::<u8>())
            .add(_mi_os_secure_guard_page_size())
            .cast::<mi_meta_page_t>()
    }
}

/// # Safety
///
/// `mpage` must point to a live meta page, and `block_idx` must be within the
/// page's meta block range.
#[inline]
pub unsafe fn mi_meta_block_start(
    mpage: *mut mi_meta_page_t,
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

unsafe fn mi_meta_page_zalloc() -> *mut mi_meta_page_t {
    unsafe {
        let mut memid = MemId::none();
        let base = _mi_arenas_alloc_aligned(
            mi_heap_main(),
            MI_META_PAGE_SIZE,
            MI_ARENA_SLICE_ALIGN,
            0,
            true,
            MI_SECURE == 0,
            0,
            -1,
            ptr::addr_of_mut!(memid),
        )
        .cast::<u8>();
        if base.is_null() {
            return ptr::null_mut();
        }
        crate::internal::mi_assert_internal!(_mi_is_aligned(base.cast(), MI_ARENA_SLICE_ALIGN));
        if !memid.initially_zero() {
            crate::pal::memset_fast(base, 0, MI_ARENA_SLICE_SIZE);
        }

        if MI_SECURE != 0 {
            _mi_os_secure_guard_page_set_at(base.cast(), memid);
            _mi_os_secure_guard_page_set_before(base.add(MI_META_PAGE_SIZE).cast(), memid);
        }

        let mpage = base
            .add(_mi_os_secure_guard_page_size())
            .cast::<mi_meta_page_t>();
        (*mpage).memid = memid;
        BinnedBitmap::init_in_place(
            ptr::addr_of_mut!((*mpage).blocks_free),
            MI_META_BLOCKS_PER_PAGE,
            true,
        );
        let mpage_size = offset_of!(mi_meta_page_t, blocks_free)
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
/// `pmemid` must be valid for writing one `mi_memid_t`. The returned pointer,
/// when non-null, must be released with `_mi_meta_free` using the returned memid.
pub(crate) unsafe extern "C" fn _mi_meta_zalloc(
    size: usize,
    pmemid: *mut MemId,
) -> *mut c_void {
    unsafe {
        crate::internal::mi_assert_internal!(!pmemid.is_null());
        let size = _mi_align_up(size, MI_META_BLOCK_SIZE);
        if size == 0 || size > MI_META_MAX_SIZE {
            return ptr::null_mut();
        }
        let block_count = size.div_ceil(MI_META_BLOCK_SIZE);
        crate::internal::mi_assert_internal!(block_count > 0 && block_count < BCHUNK_BITS);
        let meta_block_count = meta_block_count(block_count);

        let mpage0 = mi_meta_page_list_head();
        let mut mpage = mpage0;
        while !mpage.is_null() {
            if let Some(block_idx) = BinnedBitmap::from_raw(ptr::addr_of!((*mpage).blocks_free))
                .try_find_and_clear(0, block_count)
            {
                let block_index = meta_block_index(block_idx);
                *pmemid = mi_meta_memid(mpage, block_index, meta_block_count);
                return mi_meta_block_start(mpage, block_index);
            }
            mpage = mi_meta_page_next(mpage);
        }

        if mi_meta_page_list_changed_since(mpage0) {
            return _mi_meta_zalloc(size, pmemid);
        }

        mpage = mi_meta_page_zalloc();
        if !mpage.is_null()
            && let Some(block_idx) = BinnedBitmap::from_raw(ptr::addr_of!((*mpage).blocks_free))
                .try_find_and_clear(0, block_count)
        {
            let block_index = meta_block_index(block_idx);
            *pmemid = mi_meta_memid(mpage, block_index, meta_block_count);
            return mi_meta_block_start(mpage, block_index);
        }

        _mi_os_zalloc(size, pmemid)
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
            let mpage = meta_page.as_ptr().cast::<mi_meta_page_t>();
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
