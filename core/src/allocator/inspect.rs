//! The layout table that lets `benchmarks/heapview.py` read a process's allocator state from
//! outside, on an ordinary release build.
//!
//! The reader scans the process for [`MAGIC`], which also works in a stripped or statically
//! linked program, and learns from the table where every structure and field is. Nothing in the
//! allocator reads it. `Subproc` points to it so that the linker keeps it.
#![deny(unsafe_code)]

use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

use crate::allocator::block::atomic::ThreadFreeWord;
use crate::allocator::config::{
    ARENA_SLICE_SIZE, BIN_COUNT, ENCODE_FREELIST, PAGE_FLAG_MASK, THREADID_ABANDONED_MAPPED,
};
use crate::allocator::heap::{HeapMeta, Subproc};
use crate::allocator::thread_heap::{ThreadHeap, Tld};
use crate::allocator::{arena, init, options, page, stats};
use crate::internal::atomic::SyncCell;
use crate::internal::bitmap;

/// Marks the table in memory. Change the digits when the reader must change with the table.
const MAGIC: [u8; 16] = *b"rimalloc-view-03";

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

/// [`Fields`] from names and values: `record!(Name, size, { field = value })`.
macro_rules! record {
    ($name:ident, $size:expr, { $($field:ident = $value:expr),* $(,)? }) => {
        $crate::allocator::inspect::Fields::new(
            concat!(stringify!($name) $(, " ", stringify!($field))*),
            &[$($value),*],
            $size,
        )
    };
}
pub(crate) use record;

/// Gives a structure its `FIELDS`: `fields!(Page { used, capacity })`. `field = offset` gives an
/// offset other than the field's own.
macro_rules! fields {
    ($ty:ident { $($field:ident $(= $offset:expr)?),* $(,)? }) => {
        impl $ty {
            pub(crate) const FIELDS: $crate::allocator::inspect::Fields =
                $crate::allocator::inspect::record!($ty, core::mem::size_of::<$ty>(), {
                    $($field = $crate::allocator::inspect::fields!(@offset $ty $field $($offset)?)),*
                });
        }
    };
    (@offset $ty:ident $field:ident) => { core::mem::offset_of!($ty, $field) };
    (@offset $ty:ident $field:ident $offset:expr) => { $offset };
}
pub(crate) use fields;

/// One option's name and default value.
#[repr(C)]
pub(crate) struct OptionEntry {
    name: &'static u8,
    name_len: usize,
    /// Written when the options are loaded: some defaults depend on the platform.
    default: AtomicI64,
}

impl OptionEntry {
    pub(crate) const fn new(name: &'static str, default: i64) -> Self {
        Self {
            name: &name.as_bytes()[0],
            name_len: name.len(),
            default: AtomicI64::new(default),
        }
    }

    pub(crate) fn set_default(&self, default: i64) {
        self.default.store(default, Ordering::Relaxed);
    }
}

#[repr(C)]
pub(crate) struct Table {
    magic: [u8; 16],
    structs: &'static Fields,
    struct_count: usize,
    subproc: &'static SyncCell<Subproc>,
    thp_armed: &'static AtomicBool,
    options: &'static OptionEntry,
    option_values: &'static AtomicI64,
    option_count: usize,
    /// The counters of a `bench-diagnostics` build, with their names; null in other builds.
    diagnostics: Option<&'static AtomicU64>,
    diagnostic_names: Option<&'static Fields>,
}

static STRUCTS: [Fields; 15] = [
    record!(constants, 0, {
        slice_size = ARENA_SLICE_SIZE,
        small_max = page::SMALL_MAX_OBJ_SIZE,
        medium_max = page::MEDIUM_MAX_OBJ_SIZE,
        large_max = page::LARGE_MAX_OBJ_SIZE,
        bin_count = BIN_COUNT,
        encoded_free_lists = ENCODE_FREELIST as usize,
        // An `xthread_id` above this names a thread.
        abandoned_max = THREADID_ABANDONED_MAPPED | PAGE_FLAG_MASK,
        xthread_free_flags = ThreadFreeWord::OWNED_BIT,
        bitmap_chunk_size = bitmap::BCHUNK_SIZE,
        bitmap_max_chunks = bitmap::BITMAP_MAX_CHUNK_COUNT,
    }),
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
    thp_armed: &arena::THP_ARMED,
    options: &options::OPTION_ENTRIES[0],
    option_values: &options::OPTION_VALUES[0],
    option_count: options::OPTION_ENTRIES.len(),
    #[cfg(feature = "bench-diagnostics")]
    diagnostics: Some(&crate::allocator::bench_diagnostics::COUNTERS[0]),
    #[cfg(feature = "bench-diagnostics")]
    diagnostic_names: Some(&crate::allocator::bench_diagnostics::FIELDS),
    #[cfg(not(feature = "bench-diagnostics"))]
    diagnostics: None,
    #[cfg(not(feature = "bench-diagnostics"))]
    diagnostic_names: None,
};
