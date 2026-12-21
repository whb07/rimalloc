//! Minimalist Rust public API for `rimalloc`.
//!
//! Exposes five core types: [`Rimalloc`], [`Heap`], [`Stats`], [`Config`], and
//! [`AllocError`].

use core::alloc::{GlobalAlloc, Layout};
use core::fmt;
use core::marker::PhantomData;
use core::ptr::{self, NonNull};

use crate::allocator::alloc::{self, aligned};
use crate::allocator::arena;
use crate::allocator::free;
use crate::allocator::heap::{self, HeapPtr, HeapRef};
use crate::allocator::init;
use crate::allocator::layout::{AllocatedBlock, ReallocOutcome, ShrinkPolicy, Zeroed};
use crate::allocator::options;
use crate::allocator::stats;
use crate::allocator::thread_heap;
use crate::pal::{ActivePal as P, Pal};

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
unsafe fn dealloc_raw<P: Pal>(ptr: *mut u8, layout: Layout) {
    // SAFETY: caller proves `ptr` is a live allocation from this allocator
    // matching `layout`; `free_size_aligned` validates size and alignment
    // only when `DEBUG_MODE` is true and inlines straight to `free` in release.
    unsafe { free::free_size_aligned::<P>(ptr.cast(), layout.size(), layout.align()) };
}

#[inline]
unsafe fn finish_slice<P: Pal>(block: AllocatedBlock, min_size: usize) -> NonNull<[u8]> {
    // SAFETY: `block.ptr` is a live allocation just returned by this allocator.
    let len = unsafe { block.resolve_usable::<P>() }.max(min_size);
    NonNull::slice_from_raw_parts(block.ptr, len)
}

/// Allocates `size > 0` bytes aligned to the power of two `align`, from `heap`
/// or from the calling thread's default heap.
///
/// `R` selects the result: `Option<AllocatedBlock>` carries the known usable
/// size in a second register, while a bare `*mut c_void` lets the common
/// default-heap path tail-call its slow path (see [`alloc::AllocResult`]).
///
/// This is the one place that chooses between the plain and the aligned
/// allocation paths.
///
/// # Safety
/// `heap`, if any, must be a live heap that the calling thread may allocate from.
#[inline]
pub(crate) unsafe fn alloc_routed<P: Pal, R: alloc::AllocResult>(
    heap: Option<HeapRef<'_>>,
    size: usize,
    align: usize,
    zero: bool,
) -> R {
    let natural = aligned::malloc_satisfies_alignment(size, align);
    unsafe {
        match (heap, natural) {
            (None, true) => alloc::alloc_with_usable::<P, R>(size, zero),
            (None, false) => R::alloc_aligned::<P>(size, align, zero),
            (Some(h), true) => R::from_block(h.alloc_with_usable::<P>(size, zero)),
            (Some(h), false) => R::from_block(h.alloc_aligned_with_usable::<P>(size, align, zero)),
        }
    }
}

#[inline]
fn allocate_in<P: Pal>(
    heap_ptr: Option<HeapRef<'_>>,
    layout: Layout,
    zero: bool,
) -> Result<NonNull<[u8]>, AllocError> {
    if layout.size() == 0 {
        return Ok(NonNull::slice_from_raw_parts(dangling_for(layout), 0));
    }
    // SAFETY: `layout.size() > 0`, `layout.align()` is a power of two, and any
    // `Some(h)` is a live heap owned by the calling thread.
    let block = unsafe {
        alloc_routed::<P, Option<AllocatedBlock>>(heap_ptr, layout.size(), layout.align(), zero)
    }
    .ok_or(AllocError)?;
    Ok(unsafe { finish_slice::<P>(block, layout.size()) })
}

#[inline(always)]
fn is_aligned_pow2(ptr: *const u8, align: usize) -> bool {
    debug_assert!(align.is_power_of_two());
    (ptr.addr() & (align - 1)) == 0
}

/// Reallocates `ptr` to `new_size > 0` bytes aligned to the power of two
/// `new_align`, in `heap_ptr` or the calling thread's default heap.
///
/// This is the one place that chooses between the plain and the aligned
/// reallocation paths: the plain one keeps a block in place, so it is only
/// taken when `ptr` already has the alignment (`ptr_aligned`).
///
/// # Safety
/// `ptr` must be null or a live allocation of this allocator, `heap_ptr`,
/// if any, a live heap that the calling thread may allocate from, and when
/// `ptr_aligned` is `true`, `ptr` must already be aligned to `new_align`.
#[inline]
pub(crate) unsafe fn realloc_in<P: Pal>(
    heap_ptr: Option<HeapRef<'_>>,
    ptr: *mut u8,
    new_size: usize,
    new_align: usize,
    zeroed: Zeroed,
    shrink: ShrinkPolicy,
    ptr_aligned: bool,
) -> Option<ReallocOutcome> {
    debug_assert!(!ptr_aligned || is_aligned_pow2(ptr, new_align));
    let natural = ptr_aligned && aligned::malloc_satisfies_alignment(new_size, new_align);
    // SAFETY: forwarded from the caller's contract.
    unsafe {
        match (heap_ptr, natural) {
            (None, true) => alloc::realloc_with_usable::<P>(ptr.cast(), new_size, zeroed, shrink),
            (None, false) => aligned::realloc_aligned_with_usable::<P>(
                ptr.cast(),
                new_size,
                new_align,
                zeroed,
                shrink,
            ),
            (Some(h), true) => h.realloc_with_usable::<P>(ptr.cast(), new_size, zeroed, shrink),
            (Some(h), false) => {
                h.realloc_aligned_with_usable::<P>(ptr.cast(), new_size, new_align, zeroed, shrink)
            }
        }
    }
}

#[inline]
unsafe fn alloc_copy_dealloc<P: Pal>(
    heap_ptr: Option<HeapRef<'_>>,
    ptr: NonNull<u8>,
    old_layout: Layout,
    new_layout: Layout,
    copy_len: usize,
    zero: bool,
) -> Result<NonNull<[u8]>, AllocError> {
    let new_slice = allocate_in::<P>(heap_ptr, new_layout, zero)?;
    // SAFETY: old and new allocations do not overlap and are valid for `copy_len` bytes.
    unsafe {
        ptr::copy_nonoverlapping(ptr.as_ptr(), new_slice.as_ptr().cast::<u8>(), copy_len);
        dealloc_raw::<P>(ptr.as_ptr(), old_layout);
    }
    Ok(new_slice)
}

#[inline]
unsafe fn resize_in<P: Pal>(
    heap_ptr: Option<HeapRef<'_>>,
    ptr: NonNull<u8>,
    old_layout: Layout,
    new_layout: Layout,
) -> Result<NonNull<[u8]>, AllocError> {
    if old_layout.size() == 0 {
        return allocate_in::<P>(heap_ptr, new_layout, false);
    }
    if new_layout.size() == 0 {
        // SAFETY: `old_layout.size() > 0` and caller proves `ptr` is live.
        unsafe { dealloc_raw::<P>(ptr.as_ptr(), old_layout) };
        return Ok(NonNull::slice_from_raw_parts(dangling_for(new_layout), 0));
    }
    if old_layout == new_layout {
        return Ok(unsafe { finish_slice::<P>(AllocatedBlock::new(ptr, 0), new_layout.size()) });
    }
    if new_layout.align() <= old_layout.align() || is_aligned_pow2(ptr.as_ptr(), new_layout.align())
    {
        let shrink = if new_layout.size() >= old_layout.size() {
            ShrinkPolicy::KeepInPlace
        } else {
            ShrinkPolicy::MayShrink
        };
        // SAFETY: caller proves `ptr` is live in `heap_ptr` with `old_layout`,
        // and the branch condition proves `ptr` is aligned to `new_layout.align()`.
        let outcome = unsafe {
            realloc_in::<P>(
                heap_ptr,
                ptr.as_ptr(),
                new_layout.size(),
                new_layout.align(),
                Zeroed::No,
                shrink,
                true,
            )
        }
        .ok_or(AllocError)?;
        return Ok(unsafe { finish_slice::<P>(outcome.block(), new_layout.size()) });
    }
    let copy_len = old_layout.size().min(new_layout.size());
    unsafe { alloc_copy_dealloc::<P>(heap_ptr, ptr, old_layout, new_layout, copy_len, false) }
}

#[inline]
unsafe fn grow_zeroed_in<P: Pal>(
    heap_ptr: Option<HeapRef<'_>>,
    ptr: NonNull<u8>,
    old_layout: Layout,
    new_layout: Layout,
) -> Result<NonNull<[u8]>, AllocError> {
    if old_layout.size() == 0 {
        return allocate_in::<P>(heap_ptr, new_layout, true);
    }
    if new_layout.align() <= old_layout.align() || is_aligned_pow2(ptr.as_ptr(), new_layout.align())
    {
        // SAFETY: caller proves `ptr` is live in `heap_ptr` with `old_layout`,
        // and the branch condition proves `ptr` is aligned to `new_layout.align()`.
        // Zero-aware realloc keeps freshly mapped OS zero pages demand-zeroed when moving.
        let outcome = unsafe {
            realloc_in::<P>(
                heap_ptr,
                ptr.as_ptr(),
                new_layout.size(),
                new_layout.align(),
                Zeroed::Yes,
                ShrinkPolicy::KeepInPlace,
                true,
            )
        }
        .ok_or(AllocError)?;
        let block = outcome.block();
        let grown = unsafe { finish_slice::<P>(block, new_layout.size()) };
        let new_len = grown.len();
        // Stayed in place: zero newly exposed bytes up to usable capacity.
        // Moved to a newly zeroed block: only clear copied old slack beyond `old_layout.size()`.
        let zero_end = match outcome {
            ReallocOutcome::InPlace { .. } => new_len,
            ReallocOutcome::Moved { old_usable, .. } => {
                old_usable.min(new_layout.size()).min(new_len)
            }
        };
        if zero_end > old_layout.size() {
            // SAFETY: `block` is valid for `new_len >= zero_end >= old_layout.size()` bytes.
            unsafe {
                block
                    .as_ptr()
                    .add(old_layout.size())
                    .write_bytes(0, zero_end - old_layout.size());
            }
        }
        return Ok(grown);
    }
    // Tighter alignment not satisfied by `ptr`: allocate_zeroed preserves OS
    // demand-zeroing on fresh pages without eagerly zeroing the tail.
    unsafe {
        alloc_copy_dealloc::<P>(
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
    /// Allocates a block satisfying `layout`.
    ///
    /// For zero-size layouts, returns a dangling properly aligned empty slice
    /// without touching the allocator. For non-zero layouts, the returned slice
    /// length is the actual usable capacity (`>= layout.size()`).
    #[inline]
    pub fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        allocate_in::<P>(None, layout, false)
    }

    /// Allocates a zero-initialized block satisfying `layout`.
    #[inline]
    pub fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        allocate_in::<P>(None, layout, true)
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
        unsafe { dealloc_raw::<P>(ptr.as_ptr(), layout) };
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
        unsafe { resize_in::<P>(None, ptr, old_layout, new_layout) }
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
        unsafe { grow_zeroed_in::<P>(None, ptr, old_layout, new_layout) }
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
        unsafe { resize_in::<P>(None, ptr, old_layout, new_layout) }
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
        unsafe { alloc::try_alloc_local_fast::<P>(layout, false) }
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
        unsafe { alloc::try_alloc_local_fast::<P>(layout, true) }
    }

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
    #[inline]
    #[must_use]
    pub unsafe fn try_free_atomic(&self, ptr: NonNull<u8>) -> bool {
        // SAFETY: caller upholds liveness of `ptr` and current-context exclusivity.
        unsafe { free::try_free_atomic::<P>(ptr) }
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
        unsafe { free::usable_size::<P>(ptr.as_ptr().cast()) }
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
        // SAFETY: `check_owned` reads only the immortal atomic page map and
        // accepts null and arbitrary foreign pointers without dereferencing
        // page metadata.
        unsafe { heap::check_owned::<P>(ptr.cast()) }
    }

    /// Triggers garbage collection and memory reclamation for the current
    /// thread (`force = true` performs eager purging of idle arena slices).
    #[inline]
    pub fn collect(&self, force: bool) {
        // SAFETY: safe to invoke on any live thread.
        unsafe { thread_heap::collect::<P>(force) };
    }
}

unsafe impl GlobalAlloc for Rimalloc {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: `GlobalAlloc::alloc` guarantees `layout.size() > 0`.
        unsafe {
            alloc_routed::<P, *mut core::ffi::c_void>(None, layout.size(), layout.align(), false)
        }
        .cast()
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: `GlobalAlloc::alloc_zeroed` guarantees `layout.size() > 0`.
        unsafe {
            alloc_routed::<P, *mut core::ffi::c_void>(None, layout.size(), layout.align(), true)
        }
        .cast()
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `GlobalAlloc::dealloc` guarantees `ptr` is live with `layout`.
        unsafe { dealloc_raw::<P>(ptr, layout) }
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let shrink = if new_size >= layout.size() {
            ShrinkPolicy::KeepInPlace
        } else {
            ShrinkPolicy::MayShrink
        };
        // SAFETY: `GlobalAlloc::realloc` guarantees `ptr` is live with `layout`
        // and `new_size > 0`.
        unsafe {
            realloc_in::<P>(
                None,
                ptr,
                new_size,
                layout.align(),
                Zeroed::No,
                shrink,
                true,
            )
        }
        .map_or(ptr::null_mut(), ReallocOutcome::as_ptr)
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
    ptr: HeapPtr,
    _not_send_sync: PhantomData<*mut ()>,
}

impl Heap {
    /// Creates a new isolated heap owned by the calling thread.
    #[inline]
    pub fn new() -> Result<Self, AllocError> {
        // SAFETY: `heap::create` initializes allocator state as needed and
        // returns either a valid thread-owned heap or null on OOM.
        let raw = unsafe { heap::create::<P>() };
        let ptr = HeapPtr::new(raw).ok_or(AllocError)?;
        Ok(Self {
            ptr,
            _not_send_sync: PhantomData,
        })
    }

    /// This heap, live for as long as the handle is borrowed: only dropping the
    /// handle destroys it.
    #[inline(always)]
    fn heap(&self) -> HeapRef<'_> {
        // SAFETY: `self.ptr` is the initialized heap this handle owns.
        unsafe { HeapRef::new_unchecked(self.ptr) }
    }

    /// Allocates a block satisfying `layout` from this heap.
    #[inline]
    pub fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        allocate_in::<P>(Some(self.heap()), layout, false)
    }

    /// Allocates a zero-initialized block satisfying `layout` from this heap.
    #[inline]
    pub fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        allocate_in::<P>(Some(self.heap()), layout, true)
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
        unsafe { dealloc_raw::<P>(ptr.as_ptr(), layout) };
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
        unsafe { resize_in::<P>(Some(self.heap()), ptr, old_layout, new_layout) }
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
        unsafe { grow_zeroed_in::<P>(Some(self.heap()), ptr, old_layout, new_layout) }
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
        unsafe { resize_in::<P>(Some(self.heap()), ptr, old_layout, new_layout) }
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
        self.heap().contains_ptr::<P>(ptr.cast())
    }

    /// Collects unused memory belonging to this heap.
    #[inline]
    pub fn collect(&self, force: bool) {
        // SAFETY: the caller is outside the allocator, so it holds no token or
        // page proof of this heap's thread heap.
        unsafe { self.heap().collect::<P>(force) };
    }
}

impl Drop for Heap {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: `self.ptr` is owned exclusively by this `Heap` and destroyed once.
        unsafe { heap::destroy::<P>(self.ptr.as_ptr()) };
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

        let raw = stats::summary::<P>();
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
        options::purge_delay_ms::<P>()
    }

    /// Sets the purge delay in milliseconds (`0` = immediate, `< 0` = disabled).
    #[inline]
    pub fn set_purge_delay_ms(delay_ms: i64) {
        options::OptionId::PurgeDelay.set::<P>(delay_ms);
        arena::on_purge_delay_changed::<P>();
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
        unsafe { init::process_init::<P>() };
        arena::eager_commit_enabled::<P>()
    }

    /// Forces eager commit on or off, replacing the platform default.
    #[inline]
    pub fn set_eager_commit(enable: bool) {
        options::OptionId::ArenaEagerCommit.set_enabled::<P>(enable);
    }

    /// Whether explicit huge / large OS pages are permitted.
    #[inline]
    #[must_use]
    pub fn allow_large_os_pages() -> bool {
        options::allow_large_os_pages::<P>()
    }

    /// Enables or disables explicit large OS pages.
    #[inline]
    pub fn set_allow_large_os_pages(enable: bool) {
        options::OptionId::AllowLargeOsPages.set_enabled::<P>(enable);
    }

    /// Whether transparent huge pages (THP) may be requested on supporting OSes.
    #[inline]
    #[must_use]
    pub fn allow_thp() -> bool {
        options::thp_policy::<P>().is_enabled()
    }

    /// Enables or disables transparent huge pages.
    #[inline]
    pub fn set_allow_thp(enable: bool) {
        options::OptionId::AllowThp.set_enabled::<P>(enable);
        if enable {
            arena::on_thp_enabled::<P>();
        }
    }

    /// Whether allocator errors are printed to diagnostic output.
    #[inline]
    #[must_use]
    pub fn show_errors() -> bool {
        options::show_errors::<P>()
    }

    /// Enables or disables diagnostic error output.
    #[inline]
    pub fn set_show_errors(enable: bool) {
        options::OptionId::ShowErrors.set_enabled::<P>(enable);
    }

    /// Whether allocator statistics are printed on process exit.
    #[inline]
    #[must_use]
    pub fn show_stats_on_exit() -> bool {
        options::show_stats::<P>()
    }

    /// Enables or disables process-exit statistics output.
    #[inline]
    pub fn set_show_stats_on_exit(enable: bool) {
        options::OptionId::ShowStats.set_enabled::<P>(enable);
    }

    /// Pre-reserves `bytes` of OS arena memory up front.
    #[inline]
    pub fn reserve_os_memory(
        bytes: usize,
        commit: bool,
        allow_large: bool,
    ) -> Result<(), AllocError> {
        arena::reserve_os_memory::<P>(bytes, commit, allow_large)
    }
}

#[cfg(test)]
mod tests;
