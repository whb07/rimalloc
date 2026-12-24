//! Minimalist Rust public API for `rimalloc`.
//!
//! Exposes five core types: [`Rimalloc`], [`Heap`], [`Stats`], [`Config`], and
//! [`AllocError`], wrapping `rimalloc-core` bound statically to the hosted
//! platform backend.

use core::alloc::{GlobalAlloc, Layout};
use core::ptr::NonNull;

use crate::pal::ActivePal as P;

pub use rimalloc_core::AllocError;

macro_rules! delegate_self {
    (
        |$this:ident| $target:expr;
        safe {
            $(
                $(#[$meta:meta])*
                pub fn $name:ident(&self $(, $arg:ident : $ty:ty)* $(,)?) $(-> $ret:ty)?;
            )*
        }
        unsafe {
            $(
                $(#[$umeta:meta])*
                pub unsafe fn $uname:ident(&self $(, $uarg:ident : $uty:ty)* $(,)?) $(-> $uret:ty)?;
            )*
        }
    ) => {
        $(
            $(#[$meta])*
            #[inline]
            pub fn $name(&self $(, $arg : $ty)*) $(-> $ret)? {
                let $this = self;
                ($target).$name($($arg),*)
            }
        )*
        $(
            $(#[$umeta])*
            #[inline]
            pub unsafe fn $uname(&self $(, $uarg : $uty)*) $(-> $uret)? {
                let $this = self;
                // SAFETY: forwarded from caller contract.
                unsafe { ($target).$uname($($uarg),*) }
            }
        )*
    };
}

/// Process-wide `rimalloc` allocator handle.
///
/// Implements [`GlobalAlloc`] for use with `#[global_allocator]`, and provides
/// inherent allocation, reallocation, ownership, collection, and lock-free
/// atomic fast-path methods.
///
/// ```rust,no_run
/// use rimalloc::Rimalloc;
///
/// #[global_allocator]
/// static GLOBAL: Rimalloc = Rimalloc;
///
/// fn main() {
///     let boxed = Box::new([1usize, 2, 3, 4]);
///     assert_eq!(boxed.iter().sum::<usize>(), 10);
/// }
/// ```
#[derive(Clone, Copy, Debug, Default)]
pub struct Rimalloc;

impl Rimalloc {
    #[inline(always)]
    const fn core() -> rimalloc_core::Allocator<P> {
        rimalloc_core::Allocator::new()
    }

    delegate_self! {
        |_s| Self::core();
        safe {
            /// Allocates a block satisfying `layout`.
            ///
            /// For zero-size layouts, returns a dangling properly aligned empty slice
            /// without touching the allocator. For non-zero layouts, the returned slice
            /// length is the actual usable capacity (`>= layout.size()`).
            pub fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError>;

            /// Allocates a zero-initialized block satisfying `layout`.
            pub fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError>;

            /// Returns `true` if `ptr` maps to a registered allocator page slice
            /// currently managed by `rimalloc`.
            ///
            /// This performs a lock-free page-map membership check: it is exact for
            /// allocation base pointers (and interior offsets `< 4 MiB - 64 KiB`), does
            /// not test whether an individual block inside a live page has already been
            /// freed, and returns `false` for zero-sized dangling pointers and interior
            /// offsets past the first page-map registration window of multi-megabyte
            /// huge allocations.
            #[must_use]
            pub fn owns(&self, ptr: *const u8) -> bool;

            /// Triggers garbage collection and memory reclamation for the current
            /// thread (`force = true` performs eager purging of idle arena slices).
            pub fn collect(&self, force: bool);
        }
        unsafe {
            /// Deallocates a block previously returned by [`Rimalloc`].
            ///
            /// # Safety
            ///
            /// If `layout.size() > 0`, `ptr` must denote a live allocation returned by
            /// this allocator with a layout compatible with `layout`, and must not be
            /// used after this call.
            ///
            /// A block that came from a [`Heap`] may be freed here from any thread
            /// while that heap is alive. Dropping the heap frees the block, so no free
            /// of it may overlap or follow the drop.
            pub unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout);

            /// Grows an existing allocation to `new_layout` (`new_layout.size() >=
            /// old_layout.size()`), preserving the first `old_layout.size()` bytes.
            ///
            /// # Safety
            ///
            /// `ptr` and `old_layout` must describe a live allocation from this
            /// allocator (or a zero-size layout), and `new_layout.size() >=
            /// old_layout.size()`.
            pub unsafe fn grow(
                &self,
                ptr: NonNull<u8>,
                old_layout: Layout,
                new_layout: Layout,
            ) -> Result<NonNull<[u8]>, AllocError>;

            /// Like [`grow`](Self::grow), zero-initializing bytes in
            /// `old_layout.size()..returned.len()`.
            ///
            /// # Safety
            ///
            /// Same safety contract as [`grow`](Self::grow).
            pub unsafe fn grow_zeroed(
                &self,
                ptr: NonNull<u8>,
                old_layout: Layout,
                new_layout: Layout,
            ) -> Result<NonNull<[u8]>, AllocError>;

            /// Shrinks an existing allocation to `new_layout` (`new_layout.size() <=
            /// old_layout.size()`), preserving the first `new_layout.size()` bytes.
            ///
            /// # Safety
            ///
            /// `ptr` and `old_layout` must describe a live allocation from this
            /// allocator, and `new_layout.size() <= old_layout.size()`.
            pub unsafe fn shrink(
                &self,
                ptr: NonNull<u8>,
                old_layout: Layout,
                new_layout: Layout,
            ) -> Result<NonNull<[u8]>, AllocError>;

            /// Lock-free, non-allocating fast-path allocation from the current thread's
            /// already-populated small-page free list.
            ///
            /// Never takes an allocator lock or calls the OS/platform allocator.
            /// Returns `None` if the thread heap is uninitialized, the layout exceeds
            /// the small fast-path bounds, or the local free list is empty.
            ///
            /// # Safety
            ///
            /// The caller must hold exclusive access to the calling thread/CPU's
            /// allocator context — this call must not interrupt any in-progress
            /// allocator operation (`allocate`, `deallocate`, `grow`, `shrink`,
            /// `collect`, or `try_alloc_atomic`) on that same thread/context — and any
            /// returned pointer must be freed via this allocator.
            #[must_use]
            pub unsafe fn try_alloc_atomic(&self, layout: Layout) -> Option<NonNull<u8>>;

            /// Zero-initialized variant of [`try_alloc_atomic`](Self::try_alloc_atomic).
            ///
            /// # Safety
            ///
            /// Same safety contract as [`try_alloc_atomic`](Self::try_alloc_atomic).
            #[must_use]
            pub unsafe fn try_alloc_zeroed_atomic(&self, layout: Layout) -> Option<NonNull<u8>>;

            /// Lock-free, non-blocking free attempt that never takes an allocator lock
            /// or calls the OS/platform memory layer.
            ///
            /// Returns `true` when `ptr` was freed immediately (either onto a non-empty
            /// local page that will not retire, or via a single non-claiming CAS onto
            /// an already-owned foreign page). Returns `false` otherwise; on `false`,
            /// the block is **not** freed and the caller must still pass `ptr` to
            /// [`deallocate`](Self::deallocate) later, though its first word may have
            /// been modified by an uncommitted foreign push attempt.
            ///
            /// # Safety
            ///
            /// `ptr` must point to a live non-zero-sized allocation returned by
            /// [`Rimalloc`] or a live [`Heap`] that is not concurrently freed or
            /// reallocated. The caller must hold exclusive access to the calling
            /// thread/CPU's allocator context — this call must not interrupt any
            /// in-progress allocator operation on that same thread/context.
            #[must_use]
            pub unsafe fn try_free_atomic(&self, ptr: NonNull<u8>) -> bool;

            /// Returns the usable byte capacity of a live non-zero-sized allocation
            /// returned by this allocator or a live [`Heap`].
            ///
            /// Note that [`allocate`](Self::allocate),
            /// [`allocate_zeroed`](Self::allocate_zeroed), [`grow`](Self::grow),
            /// [`grow_zeroed`](Self::grow_zeroed), and [`shrink`](Self::shrink) already
            /// return the usable capacity in `NonNull<[u8]>::len()` (including `0` for
            /// zero-sized layouts).
            ///
            /// # Safety
            ///
            /// `ptr` must point to a live non-zero-sized (`layout.size() > 0`)
            /// allocation returned by [`Rimalloc`] or a [`Heap`].
            #[must_use]
            pub unsafe fn usable_size(&self, ptr: NonNull<u8>) -> usize;
        }
    }
}

unsafe impl GlobalAlloc for Rimalloc {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded from `GlobalAlloc::alloc`.
        unsafe { Self::core().alloc(layout) }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded from `GlobalAlloc::alloc_zeroed`.
        unsafe { Self::core().alloc_zeroed(layout) }
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: forwarded from `GlobalAlloc::dealloc`.
        unsafe { Self::core().dealloc(ptr, layout) }
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: forwarded from `GlobalAlloc::realloc`.
        unsafe { Self::core().realloc(ptr, layout, new_size) }
    }
}

/// An isolated allocator heap bound to its creating thread (`!Send`, `!Sync`).
///
/// Dropping a `Heap` destroys it and bulk-frees all allocations still belonging
/// to it in O(pages). Allocate what must outlive the heap from [`Rimalloc`]
/// instead.
///
/// ```rust
/// use core::alloc::Layout;
/// use rimalloc::Heap;
///
/// let heap = Heap::new().unwrap();
/// let layout = Layout::from_size_align(128, 16).unwrap();
/// let block = heap.allocate_zeroed(layout).unwrap();
/// assert!(block.len() >= 128);
/// assert!(heap.owns(block.as_ptr().cast()));
/// unsafe { heap.deallocate(block.cast(), layout) };
/// ```
#[derive(Debug)]
#[must_use = "dropping a Heap immediately bulk-frees all allocations belonging to it"]
pub struct Heap(rimalloc_core::Heap<P>);

impl Heap {
    /// Creates a new isolated heap owned by the calling thread.
    #[inline]
    pub fn new() -> Result<Self, AllocError> {
        rimalloc_core::Heap::new().map(Self)
    }

    delegate_self! {
        |s| &s.0;
        safe {
            /// Allocates a block satisfying `layout` from this heap.
            pub fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError>;

            /// Allocates a zero-initialized block satisfying `layout` from this heap.
            pub fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError>;

            /// Returns `true` if `ptr` maps to a registered allocator page slice
            /// currently owned by this heap.
            ///
            /// Like [`Rimalloc::owns`], this checks page-level registration (exact for
            /// non-ZST allocation base pointers and interior offsets `< 4 MiB - 64 KiB`)
            /// without testing individual block free state.
            #[must_use]
            pub fn owns(&self, ptr: *const u8) -> bool;

            /// Collects unused memory belonging to this heap.
            pub fn collect(&self, force: bool);
        }
        unsafe {
            /// Deallocates a block previously allocated from this heap.
            ///
            /// # Safety
            ///
            /// If `layout.size() > 0`, `ptr` must denote a live allocation returned by
            /// this heap with a layout compatible with `layout`.
            pub unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout);

            /// Grows an existing allocation from this heap to `new_layout`.
            ///
            /// # Safety
            ///
            /// `ptr` and `old_layout` must describe a live allocation from this heap
            /// (or a zero-size layout), and `new_layout.size() >= old_layout.size()`.
            pub unsafe fn grow(
                &self,
                ptr: NonNull<u8>,
                old_layout: Layout,
                new_layout: Layout,
            ) -> Result<NonNull<[u8]>, AllocError>;

            /// Like [`grow`](Self::grow), zero-initializing newly added bytes.
            ///
            /// # Safety
            ///
            /// Same safety contract as [`grow`](Self::grow).
            pub unsafe fn grow_zeroed(
                &self,
                ptr: NonNull<u8>,
                old_layout: Layout,
                new_layout: Layout,
            ) -> Result<NonNull<[u8]>, AllocError>;

            /// Shrinks an existing allocation from this heap to `new_layout`.
            ///
            /// # Safety
            ///
            /// `ptr` and `old_layout` must describe a live allocation from this heap,
            /// and `new_layout.size() <= old_layout.size()`.
            pub unsafe fn shrink(
                &self,
                ptr: NonNull<u8>,
                old_layout: Layout,
                new_layout: Layout,
            ) -> Result<NonNull<[u8]>, AllocError>;
        }
    }
}

/// Immutable snapshot of process-wide allocator statistics.
///
/// `reserved_bytes`, `committed_bytes`, `arena_count`, and `active_threads` are
/// maintained atomically at subprocess scope; `pages_active` and
/// `pages_abandoned` aggregate flushed heap totals plus the calling thread's
/// local thread-heap delta without locking foreign thread-local heaps.
///
/// ```rust
/// use rimalloc::Stats;
///
/// let stats = Stats::capture();
/// assert!(stats.peak_reserved_bytes >= stats.reserved_bytes);
/// assert!(stats.peak_committed_bytes >= stats.committed_bytes);
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[must_use]
#[non_exhaustive]
pub struct Stats {
    /// Currently reserved virtual address bytes.
    pub reserved_bytes: u64,
    /// Peak reserved virtual address bytes.
    pub peak_reserved_bytes: u64,
    /// Currently committed backing bytes.
    pub committed_bytes: u64,
    /// Peak committed backing bytes.
    pub peak_committed_bytes: u64,
    /// Currently active allocator pages.
    pub pages_active: u64,
    /// Currently abandoned allocator pages awaiting reclaim.
    pub pages_abandoned: u64,
    /// Total arenas registered in the current process.
    pub arena_count: u64,
    /// Currently active thread heaps.
    pub active_threads: u64,
}

impl Stats {
    /// Captures a point-in-time snapshot of process-wide allocator statistics.
    ///
    /// Does not initialize a thread heap if the calling thread has not
    /// allocated from `rimalloc`.
    #[inline]
    pub fn capture() -> Self {
        let s = rimalloc_core::Stats::capture::<P>();
        Self {
            reserved_bytes: s.reserved_bytes,
            peak_reserved_bytes: s.peak_reserved_bytes,
            committed_bytes: s.committed_bytes,
            peak_committed_bytes: s.peak_committed_bytes,
            pages_active: s.pages_active,
            pages_abandoned: s.pages_abandoned,
            arena_count: s.arena_count,
            active_threads: s.active_threads,
        }
    }
}

/// Process-wide runtime allocator configuration.
///
/// ```rust
/// use rimalloc::Config;
///
/// let prev = Config::show_errors();
/// Config::set_show_errors(false);
/// assert!(!Config::show_errors());
/// Config::set_show_errors(prev);
/// ```
#[derive(Clone, Copy, Debug, Default)]
pub struct Config;

macro_rules! delegate_config {
    (
        $(
            $(#[$meta:meta])*
            pub fn $name:ident($($arg:ident : $ty:ty),* $(,)?) $(-> $ret:ty)?;
        )*
    ) => {
        $(
            $(#[$meta])*
            #[inline]
            pub fn $name($($arg : $ty),*) $(-> $ret)? {
                rimalloc_core::Config::<P>::$name($($arg),*)
            }
        )*
    };
}

impl Config {
    delegate_config! {
        /// Delay in milliseconds before idle arena slices are purged/decommitted
        /// (`0` purges immediately; negative disables purging).
        #[must_use]
        pub fn purge_delay_ms() -> i64;

        /// Sets the purge delay in milliseconds (`0` = immediate, `< 0` = disabled).
        pub fn set_purge_delay_ms(delay_ms: i64);

        /// Whether newly reserved memory is eagerly committed.
        ///
        /// Unless [`set_eager_commit`](Self::set_eager_commit) or the environment
        /// chose, this follows the platform: memory is committed eagerly only
        /// where that costs nothing, because the OS overcommits or large OS pages
        /// are allowed. Reading it initializes the allocator, which is what
        /// learns the platform's answer.
        #[must_use]
        pub fn eager_commit() -> bool;

        /// Forces eager commit on or off, replacing the platform default.
        pub fn set_eager_commit(enable: bool);

        /// Whether explicit huge / large OS pages are permitted.
        #[must_use]
        pub fn allow_large_os_pages() -> bool;

        /// Enables or disables explicit large OS pages.
        pub fn set_allow_large_os_pages(enable: bool);

        /// Whether transparent huge pages (THP) may be requested on supporting OSes.
        #[must_use]
        pub fn allow_thp() -> bool;

        /// Enables or disables transparent huge pages.
        pub fn set_allow_thp(enable: bool);

        /// Whether allocator errors are printed to diagnostic output.
        #[must_use]
        pub fn show_errors() -> bool;

        /// Enables or disables diagnostic error output.
        pub fn set_show_errors(enable: bool);

        /// Whether allocator statistics are printed on process exit.
        #[must_use]
        pub fn show_stats_on_exit() -> bool;

        /// Enables or disables process-exit statistics output.
        pub fn set_show_stats_on_exit(enable: bool);

        /// Pre-reserves `bytes` of OS arena memory up front.
        pub fn reserve_os_memory(
            bytes: usize,
            commit: bool,
            allow_large: bool,
        ) -> Result<(), AllocError>;

        /// Effective maximum allocation size, in bytes, served from arenas.
        ///
        /// Allocations whose slice footprint exceeds this threshold bypass arenas
        /// and use direct OS mappings that are immediately released when freed.
        #[must_use]
        pub fn arena_max_object_size() -> usize;

        /// Sets the maximum allocation size, in bytes, served from arenas.
        ///
        /// Values are clamped to `[64 KiB, ARENA_MAX_SIZE - BCHUNK_SIZE]` and
        /// rounded up to the 64 KiB arena slice granularity.
        pub fn set_arena_max_object_size(bytes: usize);
    }
}

#[cfg(test)]
mod tests;
