//! Minimalist Rust public API for `rimalloc`.
//!
//! Exposes five core types: [`Rimalloc`], [`Heap`], [`Stats`], [`Config`], and
//! [`AllocError`].

use core::alloc::{GlobalAlloc, Layout};
use core::fmt;
use core::marker::PhantomData;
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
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
    // SAFETY: caller proves `ptr` is a live allocation from this allocator
    // matching `layout`; `mi_free_size_aligned` validates size and alignment
    // only when `MI_DEBUG != 0` and inlines straight to `mi_free` in release.
    unsafe { free::mi_free_size_aligned(ptr.cast(), layout.size(), layout.align()) };
}

#[inline]
unsafe fn finish_slice(
    raw: *mut u8,
    usable: usize,
    min_size: usize,
) -> Result<NonNull<[u8]>, AllocError> {
    let ptr = NonNull::new(raw).ok_or(AllocError)?;
    // SAFETY: `ptr` is a live allocation just returned by this allocator.
    let len = unsafe { free::resolve_usable(ptr.as_ptr().cast(), usable) }.max(min_size);
    Ok(NonNull::slice_from_raw_parts(ptr, len))
}

/// Allocates `size > 0` bytes aligned to the power of two `align`, from `heap`
/// or from the calling thread's default heap, and stores the block's usable
/// size in `usable` where the allocation path knows it.
///
/// This is the one place that chooses between the plain and the aligned
/// allocation paths.
///
/// # Safety
/// `heap`, if any, must be a live heap that the calling thread may allocate from.
#[inline]
pub(crate) unsafe fn alloc_routed(
    heap: Option<NonNull<mi_heap_t>>,
    size: usize,
    align: usize,
    zero: bool,
    usable: &mut usize,
) -> *mut u8 {
    let natural = aligned::mi_malloc_satisfies_alignment(size, align);
    unsafe {
        match (heap, natural) {
            (None, true) => alloc::alloc_with_usable(size, zero, usable).cast(),
            (None, false) => aligned::alloc_aligned_with_usable(size, align, zero, usable).cast(),
            (Some(h), true) => {
                alloc::heap_alloc_with_usable(h.as_ptr(), size, zero, usable).cast()
            }
            (Some(h), false) => {
                aligned::heap_alloc_aligned_with_usable(h.as_ptr(), size, align, zero, usable)
                    .cast()
            }
        }
    }
}

#[inline]
fn allocate_in(
    heap_ptr: Option<NonNull<mi_heap_t>>,
    layout: Layout,
    zero: bool,
) -> Result<NonNull<[u8]>, AllocError> {
    if layout.size() == 0 {
        return Ok(NonNull::slice_from_raw_parts(dangling_for(layout), 0));
    }
    let mut usable = 0usize;
    // SAFETY: `layout.size() > 0`, `layout.align()` is a power of two, and any
    // `Some(h)` is a live heap owned by the calling thread.
    let raw =
        unsafe { alloc_routed(heap_ptr, layout.size(), layout.align(), zero, &mut usable) };
    unsafe { finish_slice(raw, usable, layout.size()) }
}

/// Reallocates `ptr` to `new_size > 0` bytes aligned to the power of two
/// `new_align`, in `heap_ptr` or the calling thread's default heap. Returns the
/// new pointer with the usable sizes before and after, where known.
///
/// This is the one place that chooses between the plain and the aligned
/// reallocation paths: the plain one keeps a block in place, so it is only
/// taken when `ptr` already has the alignment.
///
/// # Safety
/// `ptr` must be null or a live allocation of this allocator, and `heap_ptr`,
/// if any, a live heap that the calling thread may allocate from.
#[inline]
pub(crate) unsafe fn realloc_in(
    heap_ptr: Option<NonNull<mi_heap_t>>,
    ptr: *mut u8,
    new_size: usize,
    new_align: usize,
    zero: bool,
    in_place_grow: bool,
) -> (*mut u8, usize, usize) {
    let natural = aligned::mi_malloc_satisfies_alignment(new_size, new_align)
        && (ptr as usize).is_multiple_of(new_align);
    // SAFETY: forwarded from the caller's contract.
    let (raw, usable_pre, usable_post) = unsafe {
        match (heap_ptr, natural) {
            (None, true) => {
                alloc::realloc_with_usable(ptr.cast(), new_size, zero, in_place_grow)
            }
            (None, false) => aligned::realloc_aligned_with_usable(
                ptr.cast(),
                new_size,
                new_align,
                zero,
                in_place_grow,
            ),
            (Some(h), true) => {
                alloc::heap_realloc_with_usable(h.as_ptr(), ptr.cast(), new_size, zero, in_place_grow)
            }
            (Some(h), false) => aligned::heap_realloc_aligned_with_usable(
                h.as_ptr(),
                ptr.cast(),
                new_size,
                new_align,
                zero,
                in_place_grow,
            ),
        }
    };
    (raw.cast(), usable_pre, usable_post)
}

#[inline]
unsafe fn alloc_copy_dealloc(
    heap_ptr: Option<NonNull<mi_heap_t>>,
    ptr: NonNull<u8>,
    old_layout: Layout,
    new_layout: Layout,
    copy_len: usize,
    zero: bool,
) -> Result<NonNull<[u8]>, AllocError> {
    let new_slice = allocate_in(heap_ptr, new_layout, zero)?;
    // SAFETY: old and new allocations do not overlap and are valid for `copy_len` bytes.
    unsafe {
        ptr::copy_nonoverlapping(ptr.as_ptr(), new_slice.as_ptr().cast::<u8>(), copy_len);
        dealloc_raw(ptr.as_ptr(), old_layout);
    }
    Ok(new_slice)
}

#[inline]
unsafe fn resize_in(
    heap_ptr: Option<NonNull<mi_heap_t>>,
    ptr: NonNull<u8>,
    old_layout: Layout,
    new_layout: Layout,
    copy_len: usize,
) -> Result<NonNull<[u8]>, AllocError> {
    if old_layout == new_layout {
        return unsafe { finish_slice(ptr.as_ptr(), 0, new_layout.size()) };
    }
    if new_layout.align() <= old_layout.align()
        || (ptr.as_ptr() as usize).is_multiple_of(new_layout.align())
    {
        let in_place_grow = new_layout.size() >= old_layout.size();
        // SAFETY: caller proves `ptr` is live in `heap_ptr` with `old_layout`.
        let (raw, _, usable_post) = unsafe {
            realloc_in(
                heap_ptr,
                ptr.as_ptr(),
                new_layout.size(),
                new_layout.align(),
                false,
                in_place_grow,
            )
        };
        return unsafe { finish_slice(raw, usable_post, new_layout.size()) };
    }
    unsafe { alloc_copy_dealloc(heap_ptr, ptr, old_layout, new_layout, copy_len, false) }
}

#[inline]
unsafe fn grow_zeroed_in(
    heap_ptr: Option<NonNull<mi_heap_t>>,
    ptr: NonNull<u8>,
    old_layout: Layout,
    new_layout: Layout,
) -> Result<NonNull<[u8]>, AllocError> {
    if old_layout.size() == 0 {
        return allocate_in(heap_ptr, new_layout, true);
    }
    if new_layout.align() <= old_layout.align()
        || (ptr.as_ptr() as usize).is_multiple_of(new_layout.align())
    {
        // SAFETY: caller proves `ptr` is live in `heap_ptr` with `old_layout`.
        // Zero-aware realloc keeps freshly mapped OS zero pages demand-zeroed when moving.
        let (raw, usable_pre, usable_post) = unsafe {
            realloc_in(
                heap_ptr,
                ptr.as_ptr(),
                new_layout.size(),
                new_layout.align(),
                true,
                true,
            )
        };
        let grown = unsafe { finish_slice(raw, usable_post, new_layout.size())? };
        let new_len = grown.len();
        // Stayed in place: zero newly exposed bytes up to usable capacity.
        // Moved to a newly zeroed block: only clear copied old slack beyond `old_layout.size()`.
        let zero_end = if raw == ptr.as_ptr() {
            new_len
        } else {
            usable_pre.min(new_layout.size()).min(new_len)
        };
        if zero_end > old_layout.size() {
            // SAFETY: `raw` is valid for `new_len >= zero_end >= old_layout.size()` bytes.
            unsafe {
                raw.add(old_layout.size())
                    .write_bytes(0, zero_end - old_layout.size());
            }
        }
        return Ok(grown);
    }
    // Tighter alignment not satisfied by `ptr`: allocate_zeroed preserves OS
    // demand-zeroing on fresh pages without eagerly zeroing the tail.
    unsafe {
        alloc_copy_dealloc(
            heap_ptr,
            ptr,
            old_layout,
            new_layout,
            old_layout.size(),
            true,
        )
    }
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
        allocate_in(None, layout, false)
    }

    /// Allocates a zero-initialized block satisfying `layout`.
    #[inline]
    pub fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        allocate_in(None, layout, true)
    }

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
        unsafe { resize_in(None, ptr, old_layout, new_layout, old_layout.size()) }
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
        unsafe { grow_zeroed_in(None, ptr, old_layout, new_layout) }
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
        unsafe { resize_in(None, ptr, old_layout, new_layout, new_layout.size()) }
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
    /// allocator context — this call must not interrupt any in-progress
    /// allocator operation (`allocate`, `deallocate`, `grow`, `shrink`,
    /// `collect`, or `try_alloc_atomic`) on that same thread/context — and any
    /// returned pointer must be freed via this allocator.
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
    #[inline]
    #[must_use]
    pub unsafe fn usable_size(&self, ptr: NonNull<u8>) -> usize {
        // SAFETY: caller proves `ptr` is a live non-ZST allocation from this allocator.
        unsafe { free::mi_usable_size(ptr.as_ptr().cast()) }
    }

    /// Returns `true` if `ptr` maps to a registered allocator page slice
    /// currently managed by `rimalloc`.
    ///
    /// This performs a lock-free page-map membership check: it is exact for
    /// allocation base pointers (and interior offsets `< 4 MiB - 64 KiB`), does
    /// not test whether an individual block inside a live page has already been
    /// freed, and returns `false` for zero-sized dangling pointers and interior
    /// offsets past the first page-map registration window of multi-megabyte
    /// huge allocations.
    #[inline]
    #[must_use]
    pub fn owns(&self, ptr: *const u8) -> bool {
        // SAFETY: `mi_check_owned` reads only the immortal atomic page map and
        // accepts null and arbitrary foreign pointers without dereferencing
        // page metadata.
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
        unsafe {
            realloc_in(
                None,
                ptr,
                new_size,
                layout.align(),
                false,
                new_size >= layout.size(),
            )
            .0
        }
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
        allocate_in(Some(self.ptr), layout, false)
    }

    /// Allocates a zero-initialized block satisfying `layout` from this heap.
    #[inline]
    pub fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        allocate_in(Some(self.ptr), layout, true)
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
        unsafe { resize_in(Some(self.ptr), ptr, old_layout, new_layout, old_layout.size()) }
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
        unsafe { grow_zeroed_in(Some(self.ptr), ptr, old_layout, new_layout) }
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
        unsafe { resize_in(Some(self.ptr), ptr, old_layout, new_layout, new_layout.size()) }
    }

    /// Returns `true` if `ptr` maps to a registered allocator page slice
    /// currently owned by this heap.
    ///
    /// Like [`Rimalloc::owns`], this checks page-level registration (exact for
    /// non-ZST allocation base pointers and interior offsets `< 4 MiB - 64 KiB`)
    /// without testing individual block free state.
    #[inline]
    #[must_use]
    pub fn owns(&self, ptr: *const u8) -> bool {
        // SAFETY: `self.ptr` is live, `Heap` is `!Send`/`!Sync` so any active
        // thread heap belongs exclusively to the calling thread, and
        // `mi_heap_contains` accepts arbitrary `ptr` without dereferencing
        // foreign page metadata.
        unsafe { heap::mi_heap_contains(self.ptr.as_ptr().cast_const(), ptr.cast()) }
    }

    /// Collects unused memory belonging to this heap.
    #[inline]
    pub fn collect(&self, force: bool) {
        // SAFETY: `self.ptr` is a live heap owned by the calling thread.
        unsafe { thread_heap::mi_heap_collect(self.ptr.as_ptr(), force) };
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
        #[inline]
        const fn clamp_u64(v: i64) -> u64 {
            if v <= 0 { 0 } else { v as u64 }
        }

        let Some(raw) = stats::mi_stats_summary_get() else {
            return Self::default();
        };
        Self {
            reserved_bytes: clamp_u64(raw.reserved_current),
            peak_reserved_bytes: clamp_u64(raw.reserved_peak),
            committed_bytes: clamp_u64(raw.committed_current),
            peak_committed_bytes: clamp_u64(raw.committed_peak),
            pages_active: clamp_u64(raw.pages_current),
            pages_abandoned: clamp_u64(raw.pages_abandoned_current),
            arena_count: clamp_u64(raw.arena_count_total),
            active_threads: clamp_u64(raw.threads_current),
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
        let clamped = core::ffi::c_long::try_from(delay_ms).unwrap_or(if delay_ms < 0 {
            core::ffi::c_long::MIN
        } else {
            core::ffi::c_long::MAX
        });
        options::mi_option_set(options::mi_option_t::mi_option_purge_delay, clamped);
    }

    /// Whether newly reserved memory is eagerly committed.
    ///
    /// Unless [`set_eager_commit`](Self::set_eager_commit) or the environment
    /// chose, this follows the platform: memory is committed eagerly only
    /// where that costs nothing, because the OS overcommits or large OS pages
    /// are allowed. Reading it initializes the allocator, which is what
    /// learns the platform's answer.
    #[inline]
    #[must_use]
    pub fn eager_commit() -> bool {
        // SAFETY: process initialization is idempotent and thread-safe.
        unsafe { init::mi_process_init() };
        arena::mi_arena_eager_commit()
    }

    /// Forces eager commit on or off, replacing the platform default.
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
    fn isolated_heap_bulk_destroy() {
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
    }

    #[test]
    fn stats_and_config_smoke() {
        let probe_layout = Layout::from_size_align(32, 8).unwrap();
        let probe = Rimalloc.allocate(probe_layout).unwrap();
        let stats = Stats::capture();
        assert!(stats.peak_reserved_bytes >= stats.reserved_bytes);
        assert!(stats.peak_committed_bytes >= stats.committed_bytes);
        assert!(stats.active_threads >= 1);
        unsafe { Rimalloc.deallocate(probe.cast(), probe_layout) };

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

    #[cfg(all(feature = "std", not(miri)))]
    #[test]
    fn owns_is_safe_under_concurrent_os_page_teardown() {
        use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;

        let addr = Arc::new(AtomicUsize::new(0));
        let done = Arc::new(AtomicBool::new(false));

        let addr_reader = Arc::clone(&addr);
        let done_reader = Arc::clone(&done);
        let reader = std::thread::spawn(move || {
            let local_heap = Heap::new().unwrap();
            let probe = local_heap
                .allocate(Layout::from_size_align(64, 16).unwrap())
                .unwrap();
            while !done_reader.load(Ordering::Acquire) {
                let p = addr_reader.load(Ordering::Acquire) as *const u8;
                let _ = Rimalloc.owns(p);
                assert!(!local_heap.owns(p));
                assert!(local_heap.owns(probe.as_ptr().cast()));
            }
            unsafe {
                local_heap.deallocate(probe.cast(), Layout::from_size_align(64, 16).unwrap())
            };
        });

        let os_layout = Layout::from_size_align(64, 128 * 1024).unwrap();
        for _ in 0..64 {
            let heap = Heap::new().unwrap();
            let block = heap.allocate(os_layout).unwrap();
            addr.store(block.as_ptr().cast::<u8>() as usize, Ordering::Release);
            std::thread::yield_now();
            drop(heap);
        }
        done.store(true, Ordering::Release);
        reader.join().unwrap();
    }

    #[cfg(feature = "std")]
    #[test]
    fn stats_capture_does_not_initialize_fresh_thread() {
        std::thread::spawn(|| {
            // Under `--features interpose`, `std::thread::spawn` itself may
            // allocate through rimalloc before the closure runs; explicitly
            // tear down the thread's allocator state so we always test the
            // uninitialized -> `Stats::capture()` -> still uninitialized path.
            unsafe { crate::allocator::init::_mi_thread_done(core::ptr::null_mut()) };
            assert!(!unsafe { crate::allocator::init::_mi_thread_is_initialized() });
            let stats = Stats::capture();
            assert!(stats.peak_reserved_bytes >= stats.reserved_bytes);
            assert!(stats.peak_committed_bytes >= stats.committed_bytes);
            assert!(!unsafe { crate::allocator::init::_mi_thread_is_initialized() });
        })
        .join()
        .unwrap();
    }

    #[test]
    fn config_setters_and_reserve_os_memory_bounds() {
        // Reserve rejects zero and overflow without panicking.
        assert_eq!(Config::reserve_os_memory(0, false, false), Err(AllocError));
        assert_eq!(
            Config::reserve_os_memory(usize::MAX, false, false),
            Err(AllocError)
        );
        assert_eq!(
            Config::reserve_os_memory(usize::MAX - 1024, false, false),
            Err(AllocError)
        );

        let prev_delay = Config::purge_delay_ms();
        Config::set_purge_delay_ms(50);
        assert_eq!(Config::purge_delay_ms(), 50);
        Config::set_purge_delay_ms(i64::MAX);
        assert!(Config::purge_delay_ms() > 0);
        Config::set_purge_delay_ms(i64::MIN);
        assert!(Config::purge_delay_ms() < 0);
        Config::set_purge_delay_ms(prev_delay);

        let prev_eager = Config::eager_commit();
        Config::set_eager_commit(!prev_eager);
        assert_eq!(Config::eager_commit(), !prev_eager);
        Config::set_eager_commit(prev_eager);

        let prev_large = Config::allow_large_os_pages();
        Config::set_allow_large_os_pages(!prev_large);
        assert_eq!(Config::allow_large_os_pages(), !prev_large);
        Config::set_allow_large_os_pages(prev_large);

        let prev_thp = Config::allow_thp();
        Config::set_allow_thp(!prev_thp);
        assert_eq!(Config::allow_thp(), !prev_thp);
        Config::set_allow_thp(prev_thp);

        let prev_stats = Config::show_stats_on_exit();
        Config::set_show_stats_on_exit(!prev_stats);
        assert_eq!(Config::show_stats_on_exit(), !prev_stats);
        Config::set_show_stats_on_exit(prev_stats);
    }

    #[test]
    fn try_alloc_atomic_handles_zst_and_sub_align_layouts() {
        let alloc = Rimalloc;
        // Warm up the 16-byte / 32-byte and 64-byte bins.
        let warm16 = Layout::from_size_align(16, 16).unwrap();
        let w16 = alloc.allocate(warm16).unwrap();
        unsafe { alloc.deallocate(w16.cast(), warm16) };

        // Zero-sized layouts must return None rather than leaking a real block.
        for &align in &[1usize, 2, 4, 8, 16] {
            let zst = Layout::from_size_align(0, align).unwrap();
            assert!(unsafe { alloc.try_alloc_atomic(zst) }.is_none());
            assert!(unsafe { alloc.try_alloc_zeroed_atomic(zst) }.is_none());
        }

        // `0 < size < align <= 16` must succeed cleanly without tripping MI_PADDING assertions.
        for &(size, align) in &[(1usize, 8usize), (4, 16), (12, 16)] {
            let layout = Layout::from_size_align(size, align).unwrap();
            if let Some(p) = unsafe { alloc.try_alloc_zeroed_atomic(layout) } {
                assert_eq!(p.as_ptr() as usize % align, 0);
                unsafe {
                    assert!(core::slice::from_raw_parts(p.as_ptr(), size).iter().all(|&b| b == 0));
                    alloc.deallocate(p, layout);
                }
            }
        }
    }

    #[test]
    fn grow_zeroed_clears_old_slack_and_preserves_prefix() {
        let alloc = Rimalloc;
        let l1 = Layout::from_size_align(20, 8).unwrap();
        let b1 = alloc.allocate(l1).unwrap();
        let b1_len = b1.len();
        unsafe {
            // Fill the ENTIRE usable span (including slack beyond 20 bytes) with 0xDD.
            b1.as_ptr().cast::<u8>().write_bytes(0xDD, b1_len);
        }
        // Grow within same or larger class via grow_zeroed; bytes 20..new_len MUST be zero.
        let l2 = Layout::from_size_align(28, 8).unwrap();
        let b2 = unsafe { alloc.grow_zeroed(b1.cast(), l1, l2).unwrap() };
        unsafe {
            let s = core::slice::from_raw_parts(b2.as_ptr().cast::<u8>(), b2.len());
            assert!(s[..20].iter().all(|&b| b == 0xDD));
            assert!(s[20..].iter().all(|&b| b == 0));
            // Fill again and force a move across size classes with alignment relaxation.
            b2.as_ptr().cast::<u8>().write_bytes(0xEE, b2.len());
        }
        let l3 = Layout::from_size_align(512, 4).unwrap();
        let b3 = unsafe { alloc.grow_zeroed(b2.cast(), l2, l3).unwrap() };
        unsafe {
            let s = core::slice::from_raw_parts(b3.as_ptr().cast::<u8>(), b3.len());
            assert!(s[..28].iter().all(|&b| b == 0xEE));
            assert!(s[28..].iter().all(|&b| b == 0));
            alloc.deallocate(b3.cast(), l3);
        }
    }

    #[test]
    fn grow_zeroed_into_a_recycled_dirty_block_zeroes_everything_past_the_old_size() {
        let alloc = Rimalloc;
        // The last pair moves a prefix shorter than a word; alignment 64 takes
        // the aligned reallocation path.
        for &(from, to) in &[(48usize, 96usize), (512, 1024), (8 << 10, 16 << 10), (4, 64)] {
            for &align in &[1usize, 16, 64] {
                let old = Layout::from_size_align(from, align).unwrap();
                let new = Layout::from_size_align(to, align).unwrap();
                for _ in 0..4 {
                    let p = alloc.allocate(old).unwrap();
                    unsafe { p.as_ptr().cast::<u8>().write_bytes(0xAA, p.len()) };
                    // Leave a dirty block of the new size at the head of its free list.
                    let dirty = alloc.allocate(new).unwrap();
                    unsafe {
                        dirty.as_ptr().cast::<u8>().write_bytes(0xBB, dirty.len());
                        alloc.deallocate(dirty.cast(), new);
                    }
                    let grown = unsafe { alloc.grow_zeroed(p.cast(), old, new) }.unwrap();
                    assert_eq!(grown.as_ptr().cast::<u8>() as usize % align, 0);
                    unsafe {
                        let bytes =
                            core::slice::from_raw_parts(grown.as_ptr().cast::<u8>(), grown.len());
                        assert!(bytes[..from].iter().all(|&b| b == 0xAA), "{from}->{to}@{align}");
                        assert!(bytes[from..].iter().all(|&b| b == 0), "{from}->{to}@{align}");
                        alloc.deallocate(grown.cast(), new);
                    }
                }
            }
        }
    }

    #[test]
    fn overaligned_interior_grow_shrink_and_grow_zeroed_preserve_neighbors() {
        let alloc = Rimalloc;
        let small_overaligned = Layout::from_size_align(4, 64).unwrap();
        // Verify incremental small over-aligned grow stays in-place when usable
        // capacity already covers `new_layout.size()`.
        let init = alloc.allocate(small_overaligned).unwrap();
        let init_ptr = init.as_ptr().cast::<u8>();
        let init_cap = init.len();
        unsafe { init_ptr.write_bytes(0x3C, 4) };
        if init_cap >= 16 {
            let l8 = Layout::from_size_align(8, 64).unwrap();
            let g8 = unsafe { alloc.grow_zeroed(init.cast(), small_overaligned, l8) }.unwrap();
            assert_eq!(g8.as_ptr().cast::<u8>(), init_ptr);
            unsafe {
                let s = core::slice::from_raw_parts(g8.as_ptr().cast::<u8>(), g8.len());
                assert!(s[..4].iter().all(|&b| b == 0x3C));
                assert!(s[4..].iter().all(|&b| b == 0));
                alloc.deallocate(g8.cast(), l8);
            }
        } else {
            unsafe { alloc.deallocate(init.cast(), small_overaligned) };
        }

        // Regression for interior-pointer `usable_pre`/`usable_post`: ensure
        // growing or shrinking an interior over-aligned pointer never reports
        // raw block size past the block end or corrupts adjacent live blocks.
        let l16 = Layout::from_size_align(16, 64).unwrap();
        let mut slots = [None; 48];
        let mut target_idx = None;
        for (i, slot) in slots.iter_mut().enumerate() {
            let slice = alloc.allocate(l16).unwrap();
            let fill = 0x20u8.wrapping_add(i as u8);
            unsafe { slice.as_ptr().cast::<u8>().write_bytes(fill, slice.len()) };
            if target_idx.is_none() && !(slice.as_ptr().cast::<u8>() as usize).is_multiple_of(128) {
                target_idx = Some(i);
            }
            *slot = Some((slice, l16, fill));
        }

        if let Some(idx) = target_idx {
            let (orig, _, fill) = slots[idx].take().unwrap();
            let l32 = Layout::from_size_align(32, 64).unwrap();
            let grown = unsafe { alloc.grow_zeroed(orig.cast(), l16, l32) }.unwrap();
            let actual_usable = unsafe { alloc.usable_size(grown.cast()) };
            assert_eq!(grown.len(), actual_usable);
            unsafe {
                let bytes = core::slice::from_raw_parts(grown.as_ptr().cast::<u8>(), grown.len());
                assert!(bytes[..16].iter().all(|&b| b == fill));
                assert!(bytes[16..].iter().all(|&b| b == 0));
                grown.as_ptr().cast::<u8>().write_bytes(0x7E, grown.len());
            }

            let l24 = Layout::from_size_align(24, 64).unwrap();
            let shrunk = unsafe { alloc.shrink(grown.cast(), l32, l24) }.unwrap();
            assert_eq!(shrunk.len(), unsafe { alloc.usable_size(shrunk.cast()) });
            slots[idx] = Some((shrunk, l24, 0x7E));
        }

        for (slice, layout, expected) in slots.into_iter().flatten() {
            unsafe {
                let bytes = core::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), layout.size());
                assert!(
                    bytes.iter().all(|&b| b == expected),
                    "adjacent allocation corrupted during interior aligned resize"
                );
                alloc.deallocate(slice.cast(), layout);
            }
        }
    }

    #[cfg(feature = "std")]
    #[test]
    fn concurrent_stats_capture_during_heap_drop() {
        use core::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let stop = Arc::new(AtomicBool::new(false));
        let mut readers = std::vec::Vec::new();
        for _ in 0..2 {
            let stop_r = Arc::clone(&stop);
            readers.push(std::thread::spawn(move || {
                while !stop_r.load(Ordering::Acquire) {
                    let s = Stats::capture();
                    assert!(s.peak_reserved_bytes >= s.reserved_bytes);
                    assert!(s.peak_committed_bytes >= s.committed_bytes);
                }
            }));
        }

        let mut workers = std::vec::Vec::new();
        for t in 0..2usize {
            workers.push(std::thread::spawn(move || {
                let small = Layout::from_size_align(128, 32).unwrap();
                let huge = Layout::from_size_align(5 << 20, 4096).unwrap();
                for i in 0..24usize {
                    let heap = Heap::new().unwrap();
                    let a = heap.allocate_zeroed(small).unwrap();
                    let h = if i % 6 == 0 {
                        Some(heap.allocate(huge).unwrap())
                    } else {
                        None
                    };
                    if (i + t).is_multiple_of(2) {
                        unsafe {
                            heap.deallocate(a.cast(), small);
                            if let Some(h) = h {
                                heap.deallocate(h.cast(), huge);
                            }
                        }
                    }
                    drop(heap);
                }
            }));
        }

        for w in workers {
            w.join().unwrap();
        }
        stop.store(true, Ordering::Release);
        for r in readers {
            r.join().unwrap();
        }
    }

    #[test]
    fn usable_size_dangling_zst_returns_zero_safely() {
        // Ensure page map is initialized, then verify `mi_usable_size` returns 0
        // rather than crashing on dangling ZST addresses.
        let warm_layout = Layout::from_size_align(32, 16).unwrap();
        let warm = Rimalloc.allocate(warm_layout).unwrap();
        unsafe { Rimalloc.deallocate(warm.cast(), warm_layout) };
        for align in [1usize, 8, 16, 4096] {
            let dangling = super::dangling_for(Layout::from_size_align(0, align).unwrap());
            assert_eq!(
                unsafe { crate::allocator::free::mi_usable_size(dangling.as_ptr().cast()) },
                0
            );
        }
    }

    #[cfg(all(feature = "std", not(miri)))]
    #[test]
    fn committed_bytes_and_purge_delay_regressions_isolated() {
        const CHILD_ENV: &str = "RIMALLOC_TEST_SAFE_COMMITTED_DRIFT_CHILD";
        if std::env::var_os(CHILD_ENV).is_none() {
            let exe = std::env::current_exe().expect("current test binary");
            let status = std::process::Command::new(exe)
                .env(CHILD_ENV, "1")
                .args([
                    "--exact",
                    "safe::tests::committed_bytes_and_purge_delay_regressions_isolated",
                    "--nocapture",
                ])
                .status()
                .expect("spawn committed-bytes regression child");
            assert!(
                status.success(),
                "committed-bytes regression child failed: {status}"
            );
            return;
        }

        let warm_layout = Layout::from_size_align(32, 16).unwrap();
        let warm = Rimalloc.allocate(warm_layout).unwrap();
        unsafe { Rimalloc.deallocate(warm.cast(), warm_layout) };

        // 1. Sub-arena `Config::reserve_os_memory` must fail without polluting
        // `committed_bytes` or `peak_committed_bytes`.
        let before = Stats::capture();
        assert_eq!(
            Config::reserve_os_memory(4096, false, false),
            Err(AllocError)
        );
        let after_failed = Stats::capture();
        assert_eq!(after_failed.committed_bytes, before.committed_bytes);
        assert_eq!(
            after_failed.peak_committed_bytes,
            before.peak_committed_bytes
        );

        // 2. Direct over-aligned OS alloc + free (`align > 64 KiB` slice size)
        // and offset-aligned OS alloc + free must leave zero committed drift.
        if crate::pal::os_alloc_available() {
            let over_os = Layout::from_size_align(512 * 1024, 256 * 1024).unwrap();
            // Warm any immortal page-map submap and purge the initial small
            // warmup page before capturing the steady-state baseline.
            let warm_os = Rimalloc.allocate_zeroed(over_os).unwrap();
            unsafe { Rimalloc.deallocate(warm_os.cast(), over_os) };
            Rimalloc.collect(true);

            let baseline = Stats::capture().committed_bytes;
            for _ in 0..4 {
                let block = Rimalloc.allocate_zeroed(over_os).unwrap();
                assert_eq!((block.as_ptr().cast::<u8>() as usize) % (256 * 1024), 0);
                unsafe { Rimalloc.deallocate(block.cast(), over_os) };
            }
            unsafe {
                let mut memid = crate::internal::memid::_mi_memid_none();
                let off_p = crate::allocator::os::_mi_os_alloc_aligned_at_offset(
                    256 * 1024,
                    128 * 1024,
                    64 * 1024,
                    true,
                    false,
                    &mut memid,
                );
                assert!(!off_p.is_null());
                crate::allocator::os::_mi_os_free(off_p, 256 * 1024, memid);
            }
            Rimalloc.collect(true);
            assert_eq!(Stats::capture().committed_bytes, baseline);
        }

        // 3. Extreme `purge_delay_ms` values with `collect(true)` must never
        // overflow `mi_arena_purge_delay()` or wedge `purge_expire`.
        let prev = Config::purge_delay_ms();
        Config::set_purge_delay_ms(i64::MAX);
        Rimalloc.collect(true);
        Config::set_purge_delay_ms(i64::MIN);
        Rimalloc.collect(false);
        Config::set_purge_delay_ms(10);
        Rimalloc.collect(true);

        // 4. Memory queued for purging under a positive delay stays counted as
        // committed, and is purged by a forced collect once the delay is zero.
        // The block's range mixes a slice purged above with slices never used
        // before, which are counted on first use.
        #[cfg(not(mi_pal = "hooks"))]
        if crate::pal::can_decommit() {
            let purged_bytes = || unsafe {
                let mut stats = crate::allocator::stats::mi_stats_t::default();
                crate::allocator::stats::mi_stats_header_init(&mut stats);
                assert!(crate::allocator::stats::mi_subproc_stats_get(&mut stats));
                stats.purged.total
            };
            Rimalloc.collect(true);
            let idle = Stats::capture().committed_bytes;
            Config::set_purge_delay_ms(60_000);
            let big = Layout::from_size_align(8 << 20, 4096).unwrap();
            let block = Rimalloc.allocate(big).unwrap();
            unsafe {
                block.as_ptr().cast::<u8>().write_bytes(0x5a, 8 << 20);
                Rimalloc.deallocate(block.cast(), big);
            }
            // The range may reuse a few slices that were already committed
            // and idle, which add nothing.
            let queued = Stats::capture().committed_bytes;
            assert!(queued >= idle + (7 << 20), "{idle} -> {queued}");
            let purged_before = purged_bytes();
            Config::set_purge_delay_ms(0);
            Rimalloc.collect(true);
            assert!(purged_bytes() - purged_before >= 8 << 20);
            // A decommit lowers the committed count only where the memory then
            // has to be committed again before use: debug and `secure` builds.
            let committed = Stats::capture().committed_bytes;
            if crate::internal::MI_DEBUG != 0 || crate::internal::MI_SECURE != 0 {
                assert!(committed <= idle, "{idle} -> {queued} -> {committed}");
            } else {
                assert_eq!(committed, queued);
            }
        }
        Config::set_purge_delay_ms(prev);
    }
}
