//! Minimalist Rust public API for `rimalloc`.
//!
//! Exposes five core types: [`Rimalloc`], [`Heap`], [`Stats`], [`Config`], and
//! [`AllocError`].

use core::alloc::{GlobalAlloc, Layout};
use core::fmt;
use core::marker::PhantomData;
use core::mem::ManuallyDrop;
use core::ptr::{self, NonNull};

use crate::allocator::aligned;
use crate::allocator::alloc;
use crate::allocator::arena;
use crate::allocator::free;
use crate::allocator::heap;
use crate::allocator::init;
use crate::allocator::options;
use crate::allocator::stats;
use crate::allocator::thread_heap;
use crate::types::mi_heap_t;

/// Error returned when an allocation or reservation fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AllocError;

impl fmt::Display for AllocError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("memory allocation failed")
    }
}

impl core::error::Error for AllocError {}

#[inline]
fn dangling_for(layout: Layout) -> NonNull<u8> {
    // SAFETY: `Layout::align` is always a non-zero power of two.
    unsafe { NonNull::new_unchecked(ptr::without_provenance_mut(layout.align())) }
}

#[inline]
unsafe fn alloc_raw(layout: Layout, zero: bool) -> *mut u8 {
    unsafe {
        if aligned::mi_malloc_satisfies_alignment(layout.size(), layout.align()) {
            if zero {
                alloc::mi_zalloc(layout.size()).cast()
            } else {
                alloc::mi_malloc(layout.size()).cast()
            }
        } else if zero {
            aligned::mi_zalloc_aligned(layout.size(), layout.align()).cast()
        } else {
            aligned::mi_malloc_aligned(layout.size(), layout.align()).cast()
        }
    }
}

#[inline]
unsafe fn dealloc_raw(ptr: *mut u8, layout: Layout) {
    if ptr.is_null() {
        return;
    }
    unsafe {
        if aligned::mi_malloc_satisfies_alignment(layout.size(), layout.align()) {
            free::mi_free_size(ptr.cast(), layout.size());
        } else {
            free::mi_free_size_aligned(ptr.cast(), layout.size(), layout.align());
        }
    }
}

#[inline]
unsafe fn realloc_same_align(ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
    unsafe {
        if aligned::mi_malloc_satisfies_alignment(new_size, layout.align()) {
            alloc::mi_realloc(ptr.cast(), new_size).cast()
        } else {
            aligned::mi_realloc_aligned(ptr.cast(), new_size, layout.align()).cast()
        }
    }
}

#[inline]
unsafe fn finish_slice(raw: *mut u8, min_size: usize) -> Result<NonNull<[u8]>, AllocError> {
    let ptr = NonNull::new(raw).ok_or(AllocError)?;
    // SAFETY: `ptr` is a live allocation just returned by this allocator.
    let usable = unsafe { free::mi_usable_size(ptr.as_ptr().cast()) }.max(min_size);
    Ok(NonNull::slice_from_raw_parts(ptr, usable))
}

/// Process-wide `rimalloc` allocator handle.
///
/// Implements [`GlobalAlloc`] for use with `#[global_allocator]`, and provides
/// inherent allocation, reallocation, ownership, collection, and lock-free
/// atomic fast-path methods with zero crate dependencies.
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
    /// Allocates a block satisfying `layout`.
    ///
    /// For zero-size layouts, returns a dangling properly aligned empty slice
    /// without touching the allocator. For non-zero layouts, the returned slice
    /// length is the actual usable capacity (`>= layout.size()`).
    #[inline]
    pub fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        if layout.size() == 0 {
            return Ok(NonNull::slice_from_raw_parts(dangling_for(layout), 0));
        }
        // SAFETY: `layout.size() > 0` and `layout.align()` is a power of two.
        unsafe { finish_slice(alloc_raw(layout, false), layout.size()) }
    }

    /// Allocates a zero-initialized block satisfying `layout`.
    #[inline]
    pub fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        if layout.size() == 0 {
            return Ok(NonNull::slice_from_raw_parts(dangling_for(layout), 0));
        }
        // SAFETY: `layout.size() > 0` and `layout.align()` is a power of two.
        unsafe { finish_slice(alloc_raw(layout, true), layout.size()) }
    }

    /// Deallocates a block previously returned by [`Rimalloc`].
    ///
    /// # Safety
    ///
    /// If `layout.size() > 0`, `ptr` must denote a live allocation returned by
    /// this allocator with a layout compatible with `layout`, and must not be
    /// used after this call.
    #[inline]
    pub unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        if layout.size() == 0 {
            return;
        }
        // SAFETY: forwarded from caller contract.
        unsafe { dealloc_raw(ptr.as_ptr(), layout) };
    }

    /// Grows an existing allocation to `new_layout` (`new_layout.size() >=
    /// old_layout.size()`), preserving the first `old_layout.size()` bytes.
    ///
    /// # Safety
    ///
    /// `ptr` and `old_layout` must describe a live allocation from this
    /// allocator (or a zero-size layout), and `new_layout.size() >=
    /// old_layout.size()`.
    #[inline]
    pub unsafe fn grow(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        debug_assert!(new_layout.size() >= old_layout.size());
        if old_layout.size() == 0 {
            return self.allocate(new_layout);
        }
        if new_layout.align() == old_layout.align() {
            // SAFETY: caller proves `ptr` is live with `old_layout`.
            let raw = unsafe { realloc_same_align(ptr.as_ptr(), new_layout, new_layout.size()) };
            return unsafe { finish_slice(raw, new_layout.size()) };
        }
        let new_slice = self.allocate(new_layout)?;
        // SAFETY: old and new allocations do not overlap and are valid for `old_layout.size()`.
        unsafe {
            ptr::copy_nonoverlapping(
                ptr.as_ptr(),
                new_slice.as_ptr().cast::<u8>(),
                old_layout.size(),
            );
            self.deallocate(ptr, old_layout);
        }
        Ok(new_slice)
    }

    /// Like [`grow`](Self::grow), zero-initializing bytes in
    /// `old_layout.size()..returned.len()`.
    ///
    /// # Safety
    ///
    /// Same safety contract as [`grow`](Self::grow).
    #[inline]
    pub unsafe fn grow_zeroed(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        debug_assert!(new_layout.size() >= old_layout.size());
        if old_layout.size() == 0 {
            return self.allocate_zeroed(new_layout);
        }
        // SAFETY: forwarded from caller contract.
        let grown = unsafe { self.grow(ptr, old_layout, new_layout)? };
        let new_len = grown.len();
        if new_len > old_layout.size() {
            // SAFETY: `grown` is uniquely writable across `0..new_len`.
            unsafe {
                grown
                    .as_ptr()
                    .cast::<u8>()
                    .add(old_layout.size())
                    .write_bytes(0, new_len - old_layout.size());
            }
        }
        Ok(grown)
    }

    /// Shrinks an existing allocation to `new_layout` (`new_layout.size() <=
    /// old_layout.size()`), preserving the first `new_layout.size()` bytes.
    ///
    /// # Safety
    ///
    /// `ptr` and `old_layout` must describe a live allocation from this
    /// allocator, and `new_layout.size() <= old_layout.size()`.
    #[inline]
    pub unsafe fn shrink(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        debug_assert!(new_layout.size() <= old_layout.size());
        if new_layout.size() == 0 {
            // SAFETY: forwarded from caller contract.
            unsafe { self.deallocate(ptr, old_layout) };
            return Ok(NonNull::slice_from_raw_parts(dangling_for(new_layout), 0));
        }
        if new_layout.align() == old_layout.align() {
            // SAFETY: caller proves `ptr` is live with `old_layout`.
            let raw = unsafe { realloc_same_align(ptr.as_ptr(), new_layout, new_layout.size()) };
            return unsafe { finish_slice(raw, new_layout.size()) };
        }
        let new_slice = self.allocate(new_layout)?;
        // SAFETY: old and new allocations do not overlap and are valid for `new_layout.size()`.
        unsafe {
            ptr::copy_nonoverlapping(
                ptr.as_ptr(),
                new_slice.as_ptr().cast::<u8>(),
                new_layout.size(),
            );
            self.deallocate(ptr, old_layout);
        }
        Ok(new_slice)
    }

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
    /// allocator context, and any returned pointer must be freed via this
    /// allocator.
    #[inline]
    #[must_use]
    pub unsafe fn try_alloc_atomic(&self, layout: Layout) -> Option<NonNull<u8>> {
        // SAFETY: caller upholds exclusive access to the current thread context.
        unsafe { alloc::try_alloc_local_fast(layout, false) }
    }

    /// Zero-initialized variant of [`try_alloc_atomic`](Self::try_alloc_atomic).
    ///
    /// # Safety
    ///
    /// Same safety contract as [`try_alloc_atomic`](Self::try_alloc_atomic).
    #[inline]
    #[must_use]
    pub unsafe fn try_alloc_zeroed_atomic(&self, layout: Layout) -> Option<NonNull<u8>> {
        // SAFETY: caller upholds exclusive access to the current thread context.
        unsafe { alloc::try_alloc_local_fast(layout, true) }
    }

    /// Returns the usable byte capacity of a live allocation returned by this
    /// allocator.
    ///
    /// # Safety
    ///
    /// `ptr` must point to a live allocation returned by this allocator.
    #[inline]
    #[must_use]
    pub unsafe fn usable_size(&self, ptr: NonNull<u8>) -> usize {
        // SAFETY: caller proves `ptr` is a live allocation from this allocator.
        unsafe { free::mi_usable_size(ptr.as_ptr().cast()) }
    }

    /// Returns `true` if `ptr` points to an active allocation owned by
    /// `rimalloc`.
    #[inline]
    #[must_use]
    pub fn owns(&self, ptr: *const u8) -> bool {
        // SAFETY: `mi_check_owned` accepts null and arbitrary foreign pointers.
        unsafe { heap::mi_check_owned(ptr.cast()) }
    }

    /// Triggers garbage collection and memory reclamation for the current
    /// thread (`force = true` performs eager purging of idle arena slices).
    #[inline]
    pub fn collect(&self, force: bool) {
        // SAFETY: safe to invoke on any live thread.
        unsafe { thread_heap::mi_collect(force) };
    }
}

unsafe impl GlobalAlloc for Rimalloc {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: `GlobalAlloc::alloc` guarantees `layout.size() > 0`.
        unsafe { alloc_raw(layout, false) }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: `GlobalAlloc::alloc_zeroed` guarantees `layout.size() > 0`.
        unsafe { alloc_raw(layout, true) }
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `GlobalAlloc::dealloc` guarantees `ptr` is live with `layout`.
        unsafe { dealloc_raw(ptr, layout) }
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: `GlobalAlloc::realloc` guarantees `ptr` is live with `layout`
        // and `new_size > 0`.
        unsafe { realloc_same_align(ptr, layout, new_size) }
    }
}

/// An isolated allocator heap bound to its creating thread (`!Send`, `!Sync`).
///
/// Dropping a `Heap` destroys it and bulk-frees all allocations still belonging
/// to it in O(pages). Use [`abandon`](Self::abandon) if surviving allocations
/// must outlive the `Heap` handle.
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
pub struct Heap {
    ptr: NonNull<mi_heap_t>,
    _not_send_sync: PhantomData<*mut ()>,
}

impl Heap {
    /// Creates a new isolated heap owned by the calling thread.
    #[inline]
    pub fn new() -> Result<Self, AllocError> {
        // SAFETY: `mi_heap_new` initializes allocator state as needed and
        // returns either a valid thread-owned heap or null on OOM.
        let raw = unsafe { heap::mi_heap_new() };
        let ptr = NonNull::new(raw).ok_or(AllocError)?;
        Ok(Self {
            ptr,
            _not_send_sync: PhantomData,
        })
    }

    /// Allocates a block satisfying `layout` from this heap.
    #[inline]
    pub fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        if layout.size() == 0 {
            return Ok(NonNull::slice_from_raw_parts(dangling_for(layout), 0));
        }
        // SAFETY: `self.ptr` is a live heap owned by the calling thread.
        let raw = unsafe {
            if aligned::mi_malloc_satisfies_alignment(layout.size(), layout.align()) {
                alloc::mi_heap_malloc(self.ptr.as_ptr(), layout.size()).cast::<u8>()
            } else {
                aligned::mi_heap_malloc_aligned(self.ptr.as_ptr(), layout.size(), layout.align())
                    .cast::<u8>()
            }
        };
        unsafe { finish_slice(raw, layout.size()) }
    }

    /// Allocates a zero-initialized block satisfying `layout` from this heap.
    #[inline]
    pub fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        if layout.size() == 0 {
            return Ok(NonNull::slice_from_raw_parts(dangling_for(layout), 0));
        }
        // SAFETY: `self.ptr` is a live heap owned by the calling thread.
        let raw = unsafe {
            if aligned::mi_malloc_satisfies_alignment(layout.size(), layout.align()) {
                alloc::mi_heap_zalloc(self.ptr.as_ptr(), layout.size()).cast::<u8>()
            } else {
                aligned::mi_heap_zalloc_aligned(self.ptr.as_ptr(), layout.size(), layout.align())
                    .cast::<u8>()
            }
        };
        unsafe { finish_slice(raw, layout.size()) }
    }

    /// Deallocates a block previously allocated from this heap.
    ///
    /// # Safety
    ///
    /// If `layout.size() > 0`, `ptr` must denote a live allocation returned by
    /// this heap with a layout compatible with `layout`.
    #[inline]
    pub unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        if layout.size() == 0 {
            return;
        }
        // SAFETY: forwarded from caller contract.
        unsafe { dealloc_raw(ptr.as_ptr(), layout) };
    }

    /// Grows an existing allocation from this heap to `new_layout`.
    ///
    /// # Safety
    ///
    /// `ptr` and `old_layout` must describe a live allocation from this heap
    /// (or a zero-size layout), and `new_layout.size() >= old_layout.size()`.
    #[inline]
    pub unsafe fn grow(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        debug_assert!(new_layout.size() >= old_layout.size());
        if old_layout.size() == 0 {
            return self.allocate(new_layout);
        }
        if new_layout.align() == old_layout.align() {
            // SAFETY: `self.ptr` is live and `ptr` belongs to this heap.
            let raw = unsafe {
                if aligned::mi_malloc_satisfies_alignment(new_layout.size(), new_layout.align()) {
                    alloc::mi_heap_realloc(self.ptr.as_ptr(), ptr.as_ptr().cast(), new_layout.size())
                        .cast::<u8>()
                } else {
                    aligned::mi_heap_realloc_aligned(
                        self.ptr.as_ptr(),
                        ptr.as_ptr().cast(),
                        new_layout.size(),
                        new_layout.align(),
                    )
                    .cast::<u8>()
                }
            };
            return unsafe { finish_slice(raw, new_layout.size()) };
        }
        let new_slice = self.allocate(new_layout)?;
        // SAFETY: old and new allocations do not overlap and are valid for `old_layout.size()`.
        unsafe {
            ptr::copy_nonoverlapping(
                ptr.as_ptr(),
                new_slice.as_ptr().cast::<u8>(),
                old_layout.size(),
            );
            self.deallocate(ptr, old_layout);
        }
        Ok(new_slice)
    }

    /// Like [`grow`](Self::grow), zero-initializing newly added bytes.
    ///
    /// # Safety
    ///
    /// Same safety contract as [`grow`](Self::grow).
    #[inline]
    pub unsafe fn grow_zeroed(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        debug_assert!(new_layout.size() >= old_layout.size());
        if old_layout.size() == 0 {
            return self.allocate_zeroed(new_layout);
        }
        // SAFETY: forwarded from caller contract.
        let grown = unsafe { self.grow(ptr, old_layout, new_layout)? };
        let new_len = grown.len();
        if new_len > old_layout.size() {
            // SAFETY: `grown` is uniquely writable across `0..new_len`.
            unsafe {
                grown
                    .as_ptr()
                    .cast::<u8>()
                    .add(old_layout.size())
                    .write_bytes(0, new_len - old_layout.size());
            }
        }
        Ok(grown)
    }

    /// Shrinks an existing allocation from this heap to `new_layout`.
    ///
    /// # Safety
    ///
    /// `ptr` and `old_layout` must describe a live allocation from this heap,
    /// and `new_layout.size() <= old_layout.size()`.
    #[inline]
    pub unsafe fn shrink(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        debug_assert!(new_layout.size() <= old_layout.size());
        if new_layout.size() == 0 {
            // SAFETY: forwarded from caller contract.
            unsafe { self.deallocate(ptr, old_layout) };
            return Ok(NonNull::slice_from_raw_parts(dangling_for(new_layout), 0));
        }
        if new_layout.align() == old_layout.align() {
            // SAFETY: `self.ptr` is live and `ptr` belongs to this heap.
            let raw = unsafe {
                if aligned::mi_malloc_satisfies_alignment(new_layout.size(), new_layout.align()) {
                    alloc::mi_heap_realloc(self.ptr.as_ptr(), ptr.as_ptr().cast(), new_layout.size())
                        .cast::<u8>()
                } else {
                    aligned::mi_heap_realloc_aligned(
                        self.ptr.as_ptr(),
                        ptr.as_ptr().cast(),
                        new_layout.size(),
                        new_layout.align(),
                    )
                    .cast::<u8>()
                }
            };
            return unsafe { finish_slice(raw, new_layout.size()) };
        }
        let new_slice = self.allocate(new_layout)?;
        // SAFETY: old and new allocations do not overlap and are valid for `new_layout.size()`.
        unsafe {
            ptr::copy_nonoverlapping(
                ptr.as_ptr(),
                new_slice.as_ptr().cast::<u8>(),
                new_layout.size(),
            );
            self.deallocate(ptr, old_layout);
        }
        Ok(new_slice)
    }

    /// Returns `true` if `ptr` points to a live allocation belonging to this
    /// heap.
    #[inline]
    #[must_use]
    pub fn owns(&self, ptr: *const u8) -> bool {
        // SAFETY: `self.ptr` is live and `mi_heap_contains` accepts arbitrary `ptr`.
        unsafe { heap::mi_heap_contains(self.ptr.as_ptr().cast_const(), ptr.cast()) }
    }

    /// Collects unused memory belonging to this heap.
    #[inline]
    pub fn collect(&self, force: bool) {
        // SAFETY: `self.ptr` is a live heap owned by the calling thread.
        unsafe { thread_heap::mi_heap_collect(self.ptr.as_ptr(), force) };
    }

    /// Deletes the heap handle without freeing its surviving allocations,
    /// transferring their ownership to the process main heap so they may still
    /// be freed individually via [`Rimalloc::deallocate`].
    #[inline]
    pub fn abandon(self) {
        let this = ManuallyDrop::new(self);
        // SAFETY: `this.ptr` is owned exclusively and not dropped afterward.
        unsafe { heap::mi_heap_delete(this.ptr.as_ptr()) };
    }
}

impl Drop for Heap {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: `self.ptr` is owned exclusively by this `Heap` and destroyed once.
        unsafe { heap::mi_heap_destroy(self.ptr.as_ptr()) };
    }
}

/// Immutable snapshot of process-wide allocator statistics.
///
/// ```rust
/// use rimalloc::Stats;
///
/// let stats = Stats::capture();
/// assert!(stats.peak_reserved_bytes >= stats.reserved_bytes);
/// assert!(stats.peak_committed_bytes >= stats.committed_bytes);
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[must_use]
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
    #[inline]
    pub fn capture() -> Self {
        #[inline]
        const fn clamp_u64(v: i64) -> u64 {
            if v <= 0 { 0 } else { v as u64 }
        }

        let mut raw = stats::mi_stats_t::default();
        // SAFETY: `raw` is stack-local writable storage.
        unsafe { stats::mi_stats_init(ptr::addr_of_mut!(raw)) };
        init::mi_thread_init();
        if !unsafe { stats::mi_stats_get(ptr::addr_of_mut!(raw)) } {
            return Self::default();
        }
        Self {
            reserved_bytes: clamp_u64(raw.reserved.current),
            peak_reserved_bytes: clamp_u64(raw.reserved.peak),
            committed_bytes: clamp_u64(raw.committed.current),
            peak_committed_bytes: clamp_u64(raw.committed.peak),
            pages_active: clamp_u64(raw.pages.current),
            pages_abandoned: clamp_u64(raw.pages_abandoned.current),
            arena_count: clamp_u64(raw.arena_count.total),
            active_threads: clamp_u64(raw.threads.current),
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

impl Config {
    /// Delay in milliseconds before idle arena slices are purged/decommitted
    /// (`0` purges immediately; negative disables purging).
    #[inline]
    #[must_use]
    pub fn purge_delay_ms() -> i64 {
        options::mi_option_get(options::mi_option_t::mi_option_purge_delay) as i64
    }

    /// Sets the purge delay in milliseconds (`0` = immediate, `< 0` = disabled).
    #[inline]
    pub fn set_purge_delay_ms(delay_ms: i64) {
        options::mi_option_set(
            options::mi_option_t::mi_option_purge_delay,
            delay_ms as core::ffi::c_long,
        );
    }

    /// Whether newly reserved memory is eagerly committed.
    #[inline]
    #[must_use]
    pub fn eager_commit() -> bool {
        options::mi_option_is_enabled(options::mi_option_t::mi_option_arena_eager_commit)
    }

    /// Enables or disables eager commit.
    #[inline]
    pub fn set_eager_commit(enable: bool) {
        options::mi_option_set_enabled(options::mi_option_t::mi_option_arena_eager_commit, enable);
    }

    /// Whether explicit huge / large OS pages are permitted.
    #[inline]
    #[must_use]
    pub fn allow_large_os_pages() -> bool {
        options::mi_option_is_enabled(options::mi_option_t::mi_option_allow_large_os_pages)
    }

    /// Enables or disables explicit large OS pages.
    #[inline]
    pub fn set_allow_large_os_pages(enable: bool) {
        options::mi_option_set_enabled(
            options::mi_option_t::mi_option_allow_large_os_pages,
            enable,
        );
    }

    /// Whether transparent huge pages (THP) may be requested on supporting OSes.
    #[inline]
    #[must_use]
    pub fn allow_thp() -> bool {
        options::mi_option_is_enabled(options::mi_option_t::mi_option_allow_thp)
    }

    /// Enables or disables transparent huge pages.
    #[inline]
    pub fn set_allow_thp(enable: bool) {
        options::mi_option_set_enabled(options::mi_option_t::mi_option_allow_thp, enable);
    }

    /// Whether allocator errors are printed to diagnostic output.
    #[inline]
    #[must_use]
    pub fn show_errors() -> bool {
        options::mi_option_is_enabled(options::mi_option_t::mi_option_show_errors)
    }

    /// Enables or disables diagnostic error output.
    #[inline]
    pub fn set_show_errors(enable: bool) {
        options::mi_option_set_enabled(options::mi_option_t::mi_option_show_errors, enable);
    }

    /// Whether allocator statistics are printed on process exit.
    #[inline]
    #[must_use]
    pub fn show_stats_on_exit() -> bool {
        options::mi_option_is_enabled(options::mi_option_t::mi_option_show_stats)
    }

    /// Enables or disables process-exit statistics output.
    #[inline]
    pub fn set_show_stats_on_exit(enable: bool) {
        options::mi_option_set_enabled(options::mi_option_t::mi_option_show_stats, enable);
    }

    /// Pre-reserves `bytes` of OS arena memory up front.
    #[inline]
    pub fn reserve_os_memory(bytes: usize, commit: bool, allow_large: bool) -> Result<(), AllocError> {
        if arena::mi_reserve_os_memory(bytes, commit, allow_large) == 0 {
            Ok(())
        } else {
            Err(AllocError)
        }
    }
}

#[cfg(test)]
mod tests {
    use core::alloc::{GlobalAlloc, Layout};
    use core::ptr;

    use super::{AllocError, Config, Heap, Rimalloc, Stats};

    #[test]
    fn rimalloc_allocate_grow_shrink_and_zeroed() {
        let alloc = Rimalloc;
        let zst = Layout::from_size_align(0, 16).unwrap();
        let empty = alloc.allocate(zst).unwrap();
        assert_eq!(empty.len(), 0);
        assert_eq!(empty.as_ptr().cast::<u8>() as usize % 16, 0);
        unsafe { alloc.deallocate(empty.cast(), zst) };

        let l1 = Layout::from_size_align(64, 16).unwrap();
        let b1 = alloc.allocate_zeroed(l1).unwrap();
        assert!(b1.len() >= 64);
        assert!(alloc.owns(b1.as_ptr().cast()));
        assert_eq!(unsafe { alloc.usable_size(b1.cast()) }, b1.len());
        unsafe {
            let s = core::slice::from_raw_parts_mut(b1.as_ptr().cast::<u8>(), 64);
            assert!(s.iter().all(|&b| b == 0));
            s.fill(0x5A);
        }

        let l2 = Layout::from_size_align(256, 64).unwrap();
        let b2 = unsafe { alloc.grow_zeroed(b1.cast(), l1, l2).unwrap() };
        assert!(b2.len() >= 256);
        assert_eq!(b2.as_ptr().cast::<u8>() as usize % 64, 0);
        unsafe {
            let s = core::slice::from_raw_parts(b2.as_ptr().cast::<u8>(), b2.len());
            assert!(s[..64].iter().all(|&b| b == 0x5A));
            assert!(s[64..].iter().all(|&b| b == 0));
        }

        let l3 = Layout::from_size_align(32, 8).unwrap();
        let b3 = unsafe { alloc.shrink(b2.cast(), l2, l3).unwrap() };
        assert!(b3.len() >= 32);
        unsafe {
            let s = core::slice::from_raw_parts(b3.as_ptr().cast::<u8>(), 32);
            assert!(s.iter().all(|&b| b == 0x5A));
            alloc.deallocate(b3.cast(), l3);
        }

        assert!(!alloc.owns(ptr::null()));
        let stack = 0usize;
        assert!(!alloc.owns((&raw const stack).cast()));
    }

    #[test]
    fn rimalloc_global_alloc_and_atomic_fast_path() {
        let alloc = Rimalloc;
        let layout = Layout::from_size_align(64, 16).unwrap();
        let p = unsafe { alloc.alloc_zeroed(layout) };
        assert!(!p.is_null());
        unsafe { alloc.dealloc(p, layout) };

        let fast = unsafe { alloc.try_alloc_zeroed_atomic(layout) }.expect("warmed local page");
        assert_eq!(fast.as_ptr() as usize % 16, 0);
        unsafe {
            let bytes = core::slice::from_raw_parts(fast.as_ptr(), 64);
            assert!(bytes.iter().all(|&b| b == 0));
            alloc.dealloc(fast.as_ptr(), layout);
        }

        let huge = Layout::from_size_align(8192, 16).unwrap();
        assert!(unsafe { alloc.try_alloc_atomic(huge) }.is_none());
    }

    #[test]
    fn isolated_heap_bulk_destroy_and_abandon() {
        let heap = Heap::new().unwrap();
        let l1 = Layout::from_size_align(128, 32).unwrap();
        let b1 = heap.allocate_zeroed(l1).unwrap();
        assert!(heap.owns(b1.as_ptr().cast()));
        assert_eq!(b1.as_ptr().cast::<u8>() as usize % 32, 0);

        let l2 = Layout::from_size_align(512, 32).unwrap();
        let b2 = unsafe { heap.grow_zeroed(b1.cast(), l1, l2).unwrap() };
        assert!(heap.owns(b2.as_ptr().cast()));
        heap.collect(false);
        // Drop bulk-frees `b2` safely.
        drop(heap);

        let heap2 = Heap::new().unwrap();
        let surviving = heap2.allocate(l1).unwrap();
        heap2.abandon();
        assert!(Rimalloc.owns(surviving.as_ptr().cast()));
        unsafe { Rimalloc.deallocate(surviving.cast(), l1) };
    }

    #[test]
    fn stats_and_config_smoke() {
        let stats = Stats::capture();
        assert!(stats.peak_reserved_bytes >= stats.reserved_bytes);
        assert!(stats.peak_committed_bytes >= stats.committed_bytes);

        let prev = Config::show_errors();
        Config::set_show_errors(false);
        assert!(!Config::show_errors());
        Config::set_show_errors(prev);

        let _ = Config::purge_delay_ms();
        let _ = Config::eager_commit();
        let _ = Config::allow_large_os_pages();
        let _ = Config::allow_thp();
        let _ = Config::show_stats_on_exit();

        let err = AllocError;
        assert_eq!(err, AllocError);
    }
}
