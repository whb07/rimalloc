//! The layout table that lets `benchmarks/heapview.py` read a process's allocator state from
//! outside, on an ordinary release build.
//!
//! The reader scans the process for [`MAGIC`], which also works in a stripped or statically
//! linked program, and learns from the table where every structure and field is. Nothing in the
//! allocator reads it. `Subproc` points to it so that the linker keeps it.
#![deny(unsafe_code)]

use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize};

use crate::allocator::config::{ARENA_SLICE_SIZE, BIN_COUNT, ENCODE_FREELIST, STATS_ENABLED};
use crate::allocator::heap::{HeapMeta, Subproc};
use crate::allocator::page_map::{PAGE_MAP, PAGE_MAP_COUNT, PAGE_MAP_SUB_COUNT, TopSlot};
use crate::allocator::thread_heap::{ThreadHeap, Tld};
use crate::allocator::{arena, init, page, stats};
use crate::internal::atomic::SyncCell;
use crate::internal::bitmap;

/// Marks the table in memory. Change the digits when the reader must change with the table.
const MAGIC: [u8; 16] = *b"rimalloc-view-01";

/// One structure's name, field names and field offsets.
#[repr(C)]
pub(crate) struct Fields {
    /// The structure's name, then one name for each offset, separated by spaces.
    names: &'static u8,
    names_len: usize,
    offsets: &'static usize,
    size: usize,
}

impl Fields {
    pub(crate) const fn new(names: &'static str, offsets: &'static [usize], size: usize) -> Self {
        Self {
            names: &names.as_bytes()[0],
            names_len: names.len(),
            offsets: &offsets[0],
            size,
        }
    }
}

/// The [`Fields`] of a structure: `fields!(Page { used, capacity })`. `field = offset` gives an
/// offset other than the field's own.
macro_rules! fields {
    ($ty:ident { $($field:ident $(= $offset:expr)?),* $(,)? }) => {
        $crate::allocator::inspect::Fields::new(
            concat!(stringify!($ty) $(, " ", stringify!($field))*),
            &[$($crate::allocator::inspect::fields!(@offset $ty $field $($offset)?)),*],
            core::mem::size_of::<$ty>(),
        )
    };
    (@offset $ty:ident $field:ident) => { core::mem::offset_of!($ty, $field) };
    (@offset $ty:ident $field:ident $offset:expr) => { $offset };
}
pub(crate) use fields;

#[repr(C)]
pub(crate) struct Table {
    magic: [u8; 16],
    structs: &'static Fields,
    struct_count: usize,
    subproc: &'static SyncCell<Subproc>,
    page_map: &'static AtomicPtr<TopSlot>,
    page_map_count: &'static AtomicUsize,
    thp_armed: &'static AtomicBool,
}

static STRUCTS: [Fields; 15] = [
    Fields::new(
        "constants slice_size small_max medium_max large_max bin_count page_map_sub_count \
         encoded_free_lists counts_blocks",
        &[
            ARENA_SLICE_SIZE,
            page::SMALL_MAX_OBJ_SIZE,
            page::MEDIUM_MAX_OBJ_SIZE,
            page::LARGE_MAX_OBJ_SIZE,
            BIN_COUNT,
            PAGE_MAP_SUB_COUNT,
            ENCODE_FREELIST as usize,
            STATS_ENABLED as usize,
        ],
        0,
    ),
    Subproc::FIELDS,
    HeapMeta::FIELDS,
    arena::Arena::FIELDS,
    arena::ArenaPages::FIELDS,
    page::Page::FIELDS,
    page::PageQueue::FIELDS,
    ThreadHeap::FIELDS,
    Tld::FIELDS,
    bitmap::Bitmap::FIELDS,
    bitmap::BinnedBitmap::FIELDS,
    stats::ThreadStats::FIELDS,
    stats::AtomicStats::FIELDS,
    stats::StatCount::FIELDS,
    stats::STAT_KINDS,
];

pub(crate) static TABLE: Table = Table {
    magic: MAGIC,
    structs: &STRUCTS[0],
    struct_count: STRUCTS.len(),
    subproc: &init::SUBPROC_MAIN,
    page_map: &PAGE_MAP,
    page_map_count: &PAGE_MAP_COUNT,
    thp_armed: &arena::THP_ARMED,
};
