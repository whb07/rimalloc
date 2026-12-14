//! Core internal layouts, structs, typedefs, metadata

#![allow(non_camel_case_types, non_upper_case_globals)]

use core::ffi::c_long;
use core::ffi::{c_char, c_void};
use core::sync::atomic::{AtomicI64, AtomicPtr, AtomicUsize};

use crate::allocator::stats::mi_stats_t;
use crate::internal::atomic::mi_lock_t;
use crate::internal::MI_DEBUG;
use crate::internal::random::RandomCtx;

pub const MI_INTPTR_SHIFT: usize = 3;
pub const MI_SIZE_SHIFT: usize = 3;
pub const MI_INTPTR_SIZE: usize = 1 << MI_INTPTR_SHIFT;
pub const MI_SIZE_SIZE: usize = 1 << MI_SIZE_SHIFT;
pub const MI_INTPTR_BITS: usize = usize::BITS as usize;
pub const MI_SIZE_BITS: usize = usize::BITS as usize;

pub const MI_KiB: usize = 1024;
pub const MI_MiB: usize = MI_KiB * MI_KiB;
pub const MI_GiB: usize = MI_MiB * MI_KiB;

/// Maximum virtual address bits in a user-space pointer, as in `mimalloc/bits.h`.
pub const MI_MAX_VABITS: usize = crate::pal::MAX_VABITS;

pub const MI_MAX_ALIGN_SIZE: usize = 16;

pub const MI_STAT: usize = if MI_DEBUG > 0 || cfg!(feature = "bench-diagnostics") {
    2
} else {
    0
};
pub const MI_PADDING: usize = if cfg!(feature = "secure")
    || MI_DEBUG >= 1
    || crate::allocator::tracking::MI_TRACK_VALGRIND != 0
    || crate::allocator::tracking::MI_TRACK_ASAN != 0
{
    1
} else {
    0
};
pub const MI_PADDING_CHECK: usize =
    if MI_PADDING != 0 && (cfg!(feature = "secure") || MI_DEBUG >= 1) {
        1
    } else {
        0
    };
pub const MI_ENCODE_FREELIST: usize = if cfg!(feature = "secure") || MI_DEBUG >= 1 {
    1
} else {
    0
};
pub const MI_PAGE_META_ALIGNED_FREE_SMALL: usize = 0;
const MI_ARENA_SLICE_ALIGN: usize = crate::allocator::arena::MI_ARENA_SLICE_SIZE;
pub const MI_ARENA_MIN_OBJ_SLICES: usize = 1;
pub const MI_ARENA_MIN_OBJ_SIZE: usize =
    MI_ARENA_MIN_OBJ_SLICES * crate::allocator::arena::MI_ARENA_SLICE_SIZE;
pub const MI_PAGE_MIN_COMMIT_SIZE: usize = crate::allocator::arena::MI_ARENA_SLICE_SIZE;
pub const MI_PAGE_MAX_OVERALLOC_ALIGN: usize = crate::allocator::arena::MI_ARENA_SLICE_SIZE;
pub const MI_PAGE_ALIGN: usize = MI_ARENA_SLICE_ALIGN;
pub const MI_PAGE_MAX_START_BLOCK_ALIGN2: usize = 4 * MI_KiB;
pub const MI_MAX_ARENAS: usize = 160;
pub const MI_ARENA_MAX_SIZE: usize =
    crate::internal::bitmap::BITMAP_MAX_BIT_COUNT * crate::allocator::arena::MI_ARENA_SLICE_SIZE;
pub const MI_ARENA_BIN_COUNT: usize = MI_BIN_COUNT;
pub(crate) use crate::pal::{EAGAIN, EFAULT, EINVAL, ENOMEM, EOVERFLOW};
pub const MI_DEBUG_UNINIT: u8 = 0xD0;
pub const MI_DEBUG_FREED: u8 = 0xDF;
pub const MI_DEBUG_PADDING: u8 = 0xDE;

pub const MI_MALLOC_VERSION: i32 = 30302;
pub const MI_ENABLE_LARGE_PAGES: usize = 1;
pub const MI_SMALL_WSIZE_MAX: usize = 128;
pub const MI_SMALL_SIZE_MAX: usize = MI_SMALL_WSIZE_MAX * core::mem::size_of::<*const c_void>();
pub const MI_BIN_HUGE: usize = crate::allocator::stats::MI_BIN_HUGE;
pub const MI_BIN_FULL: usize = crate::allocator::stats::MI_BIN_HUGE + 1;
pub const MI_BIN_COUNT: usize = MI_BIN_FULL + 1;
pub const MI_PAGE_IN_FULL_QUEUE: usize = 0x01;
pub const MI_PAGE_HAS_INTERIOR_POINTERS: usize = 0x02;
pub const MI_PAGE_FLAG_MASK: usize = 0x03;
pub const MI_THREADID_ABANDONED_MAPPED: usize = MI_PAGE_FLAG_MASK + 1;
pub const MI_PAGES_DIRECT: usize = MI_SMALL_WSIZE_MAX + MI_PADDING_WSIZE + 1;
pub const MI_SMALL_PAGE_SIZE: usize = crate::allocator::arena::MI_ARENA_SLICE_SIZE;
pub const MI_MEDIUM_PAGE_SIZE: usize = 8 * MI_SMALL_PAGE_SIZE;
pub const MI_LARGE_PAGE_SIZE: usize = core::mem::size_of::<usize>() * MI_MEDIUM_PAGE_SIZE;
pub const MI_LARGE_MAX_OBJ_SIZE: usize = if MI_ENABLE_LARGE_PAGES != 0 {
    MI_LARGE_PAGE_SIZE / 8
} else {
    MI_MEDIUM_PAGE_SIZE / 8
};
pub const MI_LARGE_MAX_OBJ_WSIZE: usize = MI_LARGE_MAX_OBJ_SIZE / core::mem::size_of::<usize>();

pub type mi_threadid_t = usize;
pub type mi_msecs_t = i64;
pub type mi_thread_local_t = usize;

pub type mi_theap_t = mi_theap_s;
pub type mi_page_t = mi_page_s;
pub type mi_page_flags_t = usize;
pub type mi_thread_free_t = *mut mi_block_t;

pub(crate) type mi_bitmap_t = crate::internal::bitmap::Bitmap;
pub(crate) type mi_bbitmap_t = crate::internal::bitmap::BinnedBitmap;
pub type mi_encoded_t = usize;

pub const MI_PADDING_SIZE: usize = if MI_PADDING != 0 {
    core::mem::size_of::<mi_padding_t>()
} else {
    0
};
pub const MI_PADDING_WSIZE: usize = if MI_PADDING_SIZE == 0 {
    0
} else {
    MI_PADDING_SIZE.div_ceil(core::mem::size_of::<*const c_void>())
};

#[cfg(mi_os_process)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct mi_process_info_t {
    pub elapsed: mi_msecs_t,
    pub utime: mi_msecs_t,
    pub stime: mi_msecs_t,
    pub current_rss: usize,
    pub peak_rss: usize,
    pub current_commit: usize,
    pub peak_commit: usize,
    pub page_faults: usize,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct mi_page_queue_t {
    pub first: *mut mi_page_t,
    pub last: *mut mi_page_t,
    pub count: usize,
    pub block_size: usize,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct mi_block_s {
    pub next: mi_encoded_t,
}

pub type mi_block_t = mi_block_s;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct mi_padding_s {
    pub canary: u32,
    pub delta: u32,
}

pub type mi_padding_t = mi_padding_s;

#[repr(C)]
pub struct mi_arena_pages_s {
    pub pages: *mut mi_bitmap_t,
    pub pages_abandoned: [*mut mi_bitmap_t; MI_ARENA_BIN_COUNT],
}

pub type mi_arena_pages_t = mi_arena_pages_s;

#[repr(C)]
pub struct mi_subproc_s {
    pub arena_count: AtomicUsize,
    pub arenas: [*mut mi_arena_t; MI_MAX_ARENAS],
    pub arena_reserve_lock: mi_lock_t,
    pub purge_expire: AtomicI64,
    pub heap_main: *mut mi_heap_t,
    pub heaps: *mut mi_heap_t,
    pub heaps_lock: mi_lock_t,
    pub thread_total_count: AtomicUsize,
    pub heap_count: AtomicUsize,
    pub heap_total_count: AtomicUsize,
    pub memid: crate::types::MemId,
    pub stats: mi_stats_t,
}

pub type mi_subproc_t = mi_subproc_s;

#[repr(C)]
pub struct mi_tld_s {
    pub thread_id: mi_threadid_t,
    pub thread_seq: usize,
    pub numa_node: i32,
    pub subproc: *mut mi_subproc_t,
    pub theaps: *mut mi_theap_t,
    pub theaps_lock: mi_lock_t,
    pub is_in_threadpool: bool,
    pub memid: crate::types::MemId,
}

pub type mi_tld_t = mi_tld_s;

#[repr(C)]
pub struct mi_arena_s {
    pub memid: crate::types::MemId,
    pub subproc: *mut mi_subproc_t,
    pub arena_idx: usize,
    pub slice_count: usize,
    pub info_slices: usize,
    pub numa_node: i32,
    pub purge_expire: AtomicI64,
    pub slices_free: *mut mi_bbitmap_t,
    pub slices_committed: *mut mi_bitmap_t,
    pub slices_dirty: *mut mi_bitmap_t,
    pub slices_purge: *mut mi_bitmap_t,
    pub pages_meta: *mut mi_page_t,
    pub pages_main: mi_arena_pages_t,
}

pub type mi_arena_t = mi_arena_s;

#[repr(C)]
pub struct mi_heap_s {
    pub subproc: *mut mi_subproc_t,
    pub heap_seq: usize,
    pub next: *mut mi_heap_t,
    pub prev: *mut mi_heap_t,
    pub theap: mi_thread_local_t,
    pub theaps: *mut mi_theap_t,
    pub theaps_lock: mi_lock_t,
    pub abandoned_count: [AtomicUsize; MI_BIN_COUNT],
    pub os_abandoned_pages: *mut mi_page_t,
    pub os_abandoned_pages_lock: mi_lock_t,
    pub arena_pages: [AtomicPtr<c_void>; MI_MAX_ARENAS],
    pub arena_pages_lock: mi_lock_t,
    pub stats: mi_stats_t,
}

pub type mi_heap_t = mi_heap_s;

#[repr(C)]
pub struct mi_page_s {
    pub xthread_id: mi_threadid_t,
    pub free: *mut mi_block_t,
    pub used: u16,
    pub capacity: u16,
    pub reserved: u16,
    pub retire_expire: u8,
    pub free_is_zero: bool,
    pub local_free: *mut mi_block_t,
    pub xthread_free: mi_thread_free_t,
    pub block_size: usize,
    pub page_start: *mut u8,
    #[cfg(any(
        feature = "secure",
        debug_assertions,
        feature = "track-valgrind",
        feature = "track-asan"
    ))]
    pub keys: [usize; 2],
    pub theap: *mut mi_theap_t,
    pub heap: *mut mi_heap_t,
    pub next: *mut mi_page_t,
    pub prev: *mut mi_page_t,
    pub slice_committed: usize,
    pub memid: crate::types::MemId,
}

unsafe impl Sync for mi_page_s {}

#[repr(C)]
pub struct mi_theap_s {
    pub tld: *mut mi_tld_t,
    pub heap: *mut mi_heap_t,
    pub refcount: usize,
    pub heartbeat: u64,
    pub cookie: usize,
    pub random: RandomCtx,
    pub page_count: usize,
    pub page_retired_min: usize,
    pub page_retired_max: usize,
    pub pages_full_size: usize,
    pub generic_count: c_long,
    pub generic_collect_count: c_long,
    pub tnext: *mut mi_theap_t,
    pub tprev: *mut mi_theap_t,
    pub hnext: *mut mi_theap_t,
    pub hprev: *mut mi_theap_t,
    pub page_full_retain: c_long,
    pub allow_page_reclaim: bool,
    pub allow_page_abandon: bool,
    #[cfg(feature = "guarded")]
    pub guarded_size_min: usize,
    #[cfg(feature = "guarded")]
    pub guarded_size_max: usize,
    #[cfg(feature = "guarded")]
    pub guarded_sample_rate: usize,
    #[cfg(feature = "guarded")]
    pub guarded_sample_count: usize,
    pub pages_free_direct: [*mut mi_page_t; MI_PAGES_DIRECT],
    pub pages: [mi_page_queue_t; MI_BIN_COUNT],
    pub memid: crate::types::MemId,
    pub stats: mi_stats_t,
}

unsafe impl Sync for mi_theap_s {}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct mi_tls_slot_t {
    pub version: usize,
    pub value: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct mi_thread_locals_t {
    pub count: usize,
    pub slots: [mi_tls_slot_t; 1],
}

#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum mi_option_init_e {
    #[default]
    MI_OPTION_UNINIT = 0,
    MI_OPTION_DEFAULTED = 1,
    MI_OPTION_INITIALIZED = 2,
}

pub type mi_option_init_t = mi_option_init_e;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct mi_option_desc_t {
    pub value: c_long,
    pub init: mi_option_init_t,
    pub option: crate::allocator::options::mi_option_t,
    pub name: *const c_char,
    pub legacy_name: *const c_char,
}

#[cfg(test)]
mod tests {
    use core::mem::{offset_of, size_of};

    use super::{MI_ENCODE_FREELIST, MI_PADDING, MI_PADDING_CHECK, mi_page_s, mi_page_t, mi_theap_s};

    fn assert_sync<T: Sync>() -> usize {
        core::mem::size_of::<T>()
    }

    #[test]
    fn intentional_raw_sync_impls_are_limited_to_sentinel_static_types() {
        assert!(assert_sync::<mi_page_s>() > 0);
        assert!(assert_sync::<mi_theap_s>() > 0);
    }

    #[test]
    fn secure_feature_constants_follow_c_mode_rules() {
        if cfg!(feature = "secure") {
            assert_eq!(crate::internal::MI_SECURE, 4);
            assert_eq!(MI_PADDING, 1);
            assert_eq!(MI_PADDING_CHECK, 1);
            assert_eq!(MI_ENCODE_FREELIST, 1);
        } else {
            assert_eq!(crate::internal::MI_SECURE, 0);
        }
    }

    #[test]
    fn raw_page_layout_matches_release_audit_offsets() {
        assert_eq!(offset_of!(mi_page_t, free), 0x08);
        assert_eq!(offset_of!(mi_page_t, used), 0x10);
        assert_eq!(offset_of!(mi_page_t, local_free), 0x18);
        assert_eq!(offset_of!(mi_page_t, xthread_free), 0x20);
        assert_eq!(offset_of!(mi_page_t, block_size), 0x28);
        assert_eq!(offset_of!(mi_page_t, page_start), 0x30);
        #[cfg(any(
            feature = "secure",
            debug_assertions,
            feature = "track-valgrind",
            feature = "track-asan"
        ))]
        {
            assert_eq!(size_of::<mi_page_t>(), 0x88);
            assert_eq!(offset_of!(mi_page_t, keys), 0x38);
            assert_eq!(offset_of!(mi_page_t, theap), 0x48);
            assert_eq!(offset_of!(mi_page_t, memid), 0x70);
        }
        #[cfg(not(any(
            feature = "secure",
            debug_assertions,
            feature = "track-valgrind",
            feature = "track-asan"
        )))]
        {
            assert_eq!(size_of::<mi_page_t>(), 0x78);
            assert_eq!(offset_of!(mi_page_t, theap), 0x38);
            assert_eq!(offset_of!(mi_page_t, memid), 0x60);
        }
    }

    #[cfg(not(feature = "guarded"))]
    #[test]
    fn raw_thread_heap_layout_matches_release_audit_offsets() {
        assert_eq!(offset_of!(super::mi_theap_t, pages_free_direct), 0x110);
    }
}
