//! Zero-dependency `#![no_std]` allocator core for `rimalloc`.
//!
//! Every platform interaction is statically dispatched through a concrete
//! [`Pal`] implementation composed from five capability traits ([`Tls`],
//! [`Memory`], [`RawLock`], [`Threads`], [`Services`]) and optional ready-made
//! building blocks in [`parts`].

#![cfg_attr(not(test), no_std)]
#![cfg_attr(
    not(test),
    deny(
        clippy::expect_used,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::unwrap_used
    )
)]
#![warn(missing_docs, missing_debug_implementations)]

#[cfg(test)]
extern crate std;

macro_rules! supported_core_target {
    ($($item:item)*) => {
        #[cfg(not(target_pointer_width = "64"))]
        compile_error!(
            "rimalloc does not support this target: rimalloc-core requires a 64-bit target"
        );
        #[cfg(all(target_pointer_width = "64", not(all(target_endian = "little", target_has_atomic = "64"))))]
        compile_error!(
            "rimalloc does not support this target: rimalloc-core requires a 64-bit little-endian target with 64-bit atomics"
        );
        $(
            #[cfg(all(target_pointer_width = "64", target_endian = "little", target_has_atomic = "64"))]
            $item
        )*
    };
}

// Keep `cargo fmt` traversing the module tree outside the macro.
#[cfg(any())]
mod allocator;
#[cfg(any())]
mod api;
#[cfg(any())]
mod internal;
#[cfg(any())]
mod pal;
#[cfg(any())]
mod test_pal;

supported_core_target! {

#[allow(
    missing_docs,
    missing_debug_implementations,
    clippy::too_long_first_doc_paragraph,
    rustdoc::private_intra_doc_links
)]
mod allocator;
mod api;
#[allow(missing_docs, missing_debug_implementations)]
mod internal;
mod pal;
#[cfg(test)]
mod test_pal;

pub use api::{AllocError, Allocator, CAllocError, Config, Heap, Stats};
pub use pal::{conformance, parts};
pub use pal::{
    CommitMode, CommitOutcome, DecommitOutcome, HugePageOps, LargePageRequest, LockWord, MemConfig,
    Memory, MemorySource, NumaNodeMask, NumaOps, OptionDefaults, OsAlloc, OsAllocRequest, OsError,
    PageAccess, Pal, RawLock, Services, ThreadSlot, Threads, Tls,
};
#[doc(hidden)]
pub use pal::{HostHooks, ProcessInfo};

/// Internal bridge consumed by the hosted `rimalloc` crate (`src/raw/`,
/// `src/pal/`, `rimalloc-capi`, benchmarks, and hosted VM tests).
///
/// Not part of the public API; subject to breaking changes between versions.
#[doc(hidden)]
#[allow(missing_docs, missing_debug_implementations)]
pub mod __raw {
    pub mod alloc {
        pub use crate::allocator::alloc::{
            AllocResult, alloc_with_usable, malloc, realloc, realloc_with_usable, recalloc,
            report_calloc_mul_overflow, try_expand_in_place, zalloc,
        };
        pub use crate::api::{alloc_routed, realloc_in};

        pub mod aligned {
            pub use crate::allocator::alloc::aligned::{
                alloc_aligned, alloc_aligned_at, malloc_satisfies_alignment, realloc_aligned,
                realloc_aligned_at, recalloc_aligned_at, zalloc_aligned,
            };
        }
    }

    pub mod arena {
        pub use crate::allocator::arena::ARENA_SLICE_SHIFT;
    }

    pub mod atomic {
        pub use crate::internal::atomic::{SyncCell, fork_prepare, fork_reopen};
    }

    #[cfg(feature = "bench-diagnostics")]
    pub mod bench_diagnostics {
        pub use crate::allocator::bench_diagnostics::{
            PageBatchBenchFixture, page_occupancy, reset_counters, write_diagnostics_json,
        };
    }

    pub mod block {
        pub use crate::allocator::block::{Block, ThreadFreeWord};
    }

    pub mod config {
        pub use crate::allocator::config::{
            ENCODE_FREELIST, INTPTR_SIZE, MAX_VA_BITS, MIB, PADDING_ENABLED, PAGE_FLAG_MASK,
            SMALL_SIZE_MAX, STATS_ENABLED,
        };
    }

    pub mod free {
        pub use crate::allocator::free::{
            allocation_is_owned, allocation_size, free, free_aligned, free_generic_local,
            free_generic_remote, free_if_owned, free_size, free_size_aligned, route_free_inline,
            try_collect_remote_free_list, usable_size,
        };
    }

    pub mod heap {
        pub use crate::allocator::heap::{
            HeapMeta, HeapPtr, HeapRef, check_owned, create, destroy,
        };
    }

    pub mod init {
        pub use crate::allocator::init::{
            InterposedAlloc, THEAP_EMPTY, interposed_alloc, is_preloading, process_done,
            process_init, thread_done,
        };
    }

    pub mod internal {
        pub use crate::internal::{DEBUG_MODE, GUARDED_MODE, SECURE_MODE, TRACK_ENABLED};
    }

    pub mod layout {
        pub use crate::allocator::layout::{AllocatedBlock, ReallocOutcome, ShrinkPolicy, Zeroed};
    }

    #[cfg(rimalloc_model_trace)]
    pub mod model_trace {
        pub use crate::allocator::model_trace::recorder::{TraceError, write};
    }

    pub mod options {
        pub use crate::allocator::options::{assert_fail, error_message};
    }

    pub mod os {
        pub use crate::allocator::os::load_mem_config;
    }

    pub mod page {
        pub mod bins {
            pub use crate::allocator::page::bins::rounded_alloc_size;
        }
        pub use crate::allocator::page::{Page, malloc_generic_entry, offsets, retire_page};
    }

    pub mod page_map {
        pub use crate::allocator::page_map::{
            PAGE_MAP, PAGE_MAP_SUB_SHIFT, SubmapSlot, TopSlot, is_in_heap_region, lookup_registered,
        };
    }

    pub mod ptr {
        pub use crate::allocator::ptr::ptr_is_aligned;
    }

    pub mod stack_str {
        pub use crate::internal::stack_str::StackStr;
    }

    pub mod scalar {
        pub use crate::allocator::scalar::{Alignment, DiagnosticError};
    }

    pub mod stats {
        pub use crate::allocator::stats::print_subproc;
    }

    pub mod thread_heap {
        pub use crate::allocator::thread_heap::{ThreadHeap, ThreadHeapPtr, collect};
    }

    pub mod thread_local {
        pub use crate::allocator::thread_local::THREAD_LOCALS_EMPTY;
    }

    /// What only the hosted crate's own tests use.
    /// `scripts/check-layer-boundaries.py` keeps its production code off it.
    pub mod testing {
        #[cfg(feature = "guarded")]
        pub use crate::allocator::alloc::GuardedSampler;
        pub use crate::allocator::alloc::aligned::realloc_aligned_with_usable;
        pub use crate::allocator::alloc::calloc;
        pub use crate::allocator::arena::{THP_ARENA_THRESHOLD, thp_armed};
        #[cfg(feature = "bench-diagnostics")]
        pub use crate::allocator::bench_diagnostics::{COUNTER_COUNT, PageBatchKind};
        pub use crate::allocator::config::THREADID_ABANDONED_MAPPED;
        pub use crate::allocator::init::{
            current_thread_id, default_theap, empty_theap, main_theap_tls_peek, main_theap_tls_set,
            thread_init, thread_is_initialized,
        };
        pub use crate::allocator::memid::{InitiallyCommitted, InitiallyZero, MemId, Pinned};
        pub use crate::allocator::options::{OptionId, OptionOverrides, arena_eager_commit};
        pub use crate::allocator::page_map::{committed_bytes, lookup};
        pub use crate::allocator::ptr::OsMemPtr;
        pub use crate::allocator::scalar::{DirectBin, NumaNode};
        pub use crate::allocator::stats::{subproc_snapshot, summary};

        pub mod os {
            pub use crate::allocator::os::{
                alloc_aligned, alloc_aligned_at_offset, can_decommit, can_use_large_page, commit,
                free, has_overcommit, page_size, secure_guard_page_size, set_secure_guard_at,
                zalloc,
            };
        }
    }
}

}
