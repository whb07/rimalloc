//! Safe Rust public API for `rimalloc-core`.
//!
//! Exposes [`Allocator<P>`], [`Heap<P>`], [`Config<P>`], [`Stats`], and
//! [`AllocError`] parameterized over any platform `P: Pal`.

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
use crate::allocator::region;
use crate::allocator::stats;
use crate::allocator::thread_heap;
use crate::pal::{self, Pal};

/// Error returned when an allocation or reservation fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AllocError;

impl fmt::Display for AllocError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("memory allocation failed")
    }
}

impl core::error::Error for AllocError {}

/// Error returned by C-shaped allocation entry points on [`Allocator`] and
/// [`Heap`].
///
/// These entry points never touch `errno`; C libraries map
/// [`InvalidAlignment`](Self::InvalidAlignment) to `EINVAL` and
/// [`OutOfMemory`](Self::OutOfMemory) to `ENOMEM` at the C ABI boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CAllocError {
    /// Requested alignment was zero or not a power of two.
    InvalidAlignment,
    /// Allocation failed due to out-of-memory or size overflow.
    OutOfMemory,
}

impl fmt::Display for CAllocError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidAlignment => f.write_str("invalid allocation alignment"),
            Self::OutOfMemory => f.write_str("memory allocation failed"),
        }
    }
}

impl core::error::Error for CAllocError {}

/// Minimum allocation size used by C-shaped entry points so every plain
/// `malloc`/`calloc`/`realloc` result is at least 16-byte aligned (C
/// `max_align_t`) and every zero-size request returns a unique non-null block.
const C_MIN_ALIGN_SIZE: usize = 16;

#[inline(always)]
fn c_aligned_req(size: usize, align: usize) -> Result<usize, CAllocError> {
    if !align.is_power_of_two() {
        return Err(CAllocError::InvalidAlignment);
    }
    Ok(if align <= C_MIN_ALIGN_SIZE {
        size.max(C_MIN_ALIGN_SIZE)
    } else {
        size.max(1)
    })
}

#[inline]
fn c_alloc_in<P: Pal>(
    heap_ptr: Option<HeapRef<'_>>,
    size: usize,
    zero: bool,
) -> Result<NonNull<u8>, CAllocError> {
    c_alloc_aligned_in::<P>(heap_ptr, size, C_MIN_ALIGN_SIZE, zero)
}

#[inline]
fn c_alloc_aligned_in<P: Pal>(
    heap_ptr: Option<HeapRef<'_>>,
    size: usize,
    align: usize,
    zero: bool,
) -> Result<NonNull<u8>, CAllocError> {
    let req = c_aligned_req(size, align)?;
    // SAFETY: `req >= 1`, `align` is a power of two, and any `Some(h)` is live.
    let ptr = unsafe { alloc_routed::<P, *mut core::ffi::c_void>(heap_ptr, req, align, zero) };
    NonNull::new(ptr.cast()).ok_or(CAllocError::OutOfMemory)
}

#[inline]
unsafe fn c_realloc_in<P: Pal>(
    heap_ptr: Option<HeapRef<'_>>,
    ptr: Option<NonNull<u8>>,
    new_size: usize,
) -> Result<NonNull<u8>, CAllocError> {
    unsafe { c_realloc_aligned_in::<P>(heap_ptr, ptr, new_size, C_MIN_ALIGN_SIZE) }
}

#[inline]
unsafe fn c_realloc_aligned_in<P: Pal>(
    heap_ptr: Option<HeapRef<'_>>,
    ptr: Option<NonNull<u8>>,
    new_size: usize,
    align: usize,
) -> Result<NonNull<u8>, CAllocError> {
    let Some(p) = ptr else {
        return c_alloc_aligned_in::<P>(heap_ptr, new_size, align, false);
    };
    let req = c_aligned_req(new_size, align)?;
    let ptr_aligned = is_aligned_pow2(p.as_ptr(), align);
    // SAFETY: caller proves `p` is a live allocation from this allocator/heap.
    let outcome = unsafe {
        realloc_in::<P>(
            heap_ptr,
            p.as_ptr(),
            req,
            align,
            Zeroed::No,
            ShrinkPolicy::MayShrink,
            ptr_aligned,
        )
    }
    .ok_or(CAllocError::OutOfMemory)?;
    Ok(outcome.block().ptr)
}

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
/// # Safety
/// `heap`, if any, must be a live heap that the calling thread may allocate from.
#[inline]
pub unsafe fn alloc_routed<P: Pal, R: alloc::AllocResult>(
    heap: Option<HeapRef<'_>>,
    size: usize,
    align: usize,
    zero: bool,
) -> R {
    init::debug_assert_bound_pal::<P>();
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

// Forced: at LLVM's threshold, and each caller is a one-line public method.
#[inline(always)]
fn allocate_in<P: Pal>(
    heap_ptr: Option<HeapRef<'_>>,
    layout: Layout,
    zero: bool,
) -> Result<NonNull<[u8]>, AllocError> {
    init::debug_assert_bound_pal::<P>();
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
/// # Safety
/// `ptr` must be null or a live allocation of this allocator, `heap_ptr`,
/// if any, a live heap that the calling thread may allocate from, and when
/// `ptr_aligned` is `true`, `ptr` must already be aligned to `new_align`.
#[inline]
pub unsafe fn realloc_in<P: Pal>(
    heap_ptr: Option<HeapRef<'_>>,
    ptr: *mut u8,
    new_size: usize,
    new_align: usize,
    zeroed: Zeroed,
    shrink: ShrinkPolicy,
    ptr_aligned: bool,
) -> Option<ReallocOutcome> {
    init::debug_assert_bound_pal::<P>();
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
        pal::memcpy_fast::<P>(new_slice.as_ptr().cast(), ptr.as_ptr(), copy_len);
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

/// Process-wide allocator handle bound statically to platform `P`.
///
/// Only one `Pal` type may be used in a process (`Pal` obligation 11). Control
/// and slow paths enforce this at runtime; initialized-thread allocation and
/// free fast paths rely on the embedder upholding obligation 11 (checked in
/// debug builds).
pub struct Allocator<P: Pal>(PhantomData<fn() -> P>);

impl<P: Pal> Clone for Allocator<P> {
    #[inline]
    fn clone(&self) -> Self {
        *self
    }
}

impl<P: Pal> Copy for Allocator<P> {}

impl<P: Pal> Default for Allocator<P> {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl<P: Pal> fmt::Debug for Allocator<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Allocator").finish()
    }
}

impl<P: Pal> Allocator<P> {
    /// Creates a zero-sized handle to the process-wide allocator for `P`.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self(PhantomData)
    }

    /// Initializes process-wide allocator state eagerly (idempotent).
    #[inline]
    pub fn init(&self) {
        // SAFETY: process initialization is idempotent and thread-safe.
        unsafe { init::process_init::<P>() };
    }

    /// Runs process-wide teardown once: folds main-heap statistics into the
    /// subprocess, prints statistics if [`Config::show_stats_on_exit`] (or
    /// verbose mode) is enabled, and releases process-global resources if
    /// destructive teardown (`RIMALLOC_DESTROY_ON_EXIT=1`) is configured.
    ///
    /// In default (non-destructive) mode the allocator, arenas, purging, and
    /// diagnostics remain usable afterward for late destructors and detached
    /// threads.
    ///
    /// # Safety
    /// Must be called at most once during process shutdown after no other
    /// threads are performing destructive lifecycle operations. When
    /// destructive teardown (`RIMALLOC_DESTROY_ON_EXIT=1`) is enabled, all
    /// heaps, arenas, and the page map are unmapped: no other threads may
    /// remain active in the allocator or fire thread-exit hooks afterward, and
    /// no pre-existing allocations or [`Heap<P>`] handles may be accessed or
    /// freed after this call (subsequent allocation attempts fail closed).
    #[inline]
    pub unsafe fn process_exit(&self) {
        init::check_bound_pal::<P>();
        // SAFETY: forwarded from caller contract.
        unsafe { init::process_done::<P>() };
    }

    /// Prints current process-wide allocator statistics to the platform
    /// diagnostic sink ([`Services::write_stderr`](crate::Services::write_stderr)).
    #[inline]
    pub fn print_stats(&self) {
        init::prepare::<P>();
        stats::print_subproc::<P>();
    }

    /// Tears down the calling thread's allocator state before its TLS or
    /// [`ThreadContext`](crate::parts::ThreadContext) is freed or reused.
    ///
    /// Embedders using [`ManualExit`](crate::parts::ManualExit) must call this
    /// when a thread that may have allocated exits (obligation 3 of [`Pal`]).
    ///
    /// # Safety
    /// The calling thread must not hold any live [`Heap<P>`] references into
    /// its own thread heap across this call, and its TLS/context must remain
    /// valid for the duration of this call.
    #[inline]
    pub unsafe fn thread_exit(&self) {
        init::check_bound_pal::<P>();
        // SAFETY: caller upholds thread-teardown context validity; passing null
        // resolves the calling thread's armed default thread heap.
        unsafe { init::thread_done::<P>(ptr::null_mut()) };
    }

    #[inline(always)]
    fn check_fork_pal() {
        const {
            assert!(
                <P::Services as pal::Services>::HAS_FORK,
                "fork hooks require a platform whose `Services::HAS_FORK` is true"
            );
        }
        init::check_bound_pal::<P>();
    }

    /// Quiesces allocator locks and fork-sensitive critical sections before
    /// `fork(2)`.
    ///
    /// Must be paired with [`fork_parent`](Self::fork_parent) in the parent
    /// process and [`fork_child`](Self::fork_child) in the child process.
    ///
    /// The platform must set [`Services::HAS_FORK`](crate::Services::HAS_FORK):
    /// without it nothing enters the fork gate, and there is nothing to wait for.
    ///
    /// # Safety
    /// Must be called on the forking thread immediately before `fork(2)` with
    /// no concurrent allocator guard held by the calling thread, and paired
    /// exactly once with `fork_parent` / `fork_child`.
    #[inline]
    pub unsafe fn fork_prepare(&self) {
        Self::check_fork_pal();
        init::fork_prepare::<P>();
    }

    /// Reopens the allocator in the parent process after `fork(2)`.
    ///
    /// # Safety
    /// Must pair with a preceding [`fork_prepare`](Self::fork_prepare) on the
    /// calling thread.
    #[inline]
    pub unsafe fn fork_parent(&self) {
        Self::check_fork_pal();
        init::fork_reopen();
    }

    /// Reopens the allocator in the freshly forked child process after
    /// `fork(2)`.
    ///
    /// # Safety
    /// Must run once in the child process after a preceding
    /// [`fork_prepare`](Self::fork_prepare) in the parent. If the parent had
    /// other threads allocating or freeing concurrently across `fork(2)` and
    /// the child spawns new threads without calling `exec`, new child threads
    /// must not reuse a vanished parent thread's [`Tls::thread_id`](crate::Tls::thread_id)
    /// while freeing blocks owned by that vanished thread.
    #[inline]
    pub unsafe fn fork_child(&self) {
        Self::check_fork_pal();
        init::fork_reopen();
    }

    /// C-shaped `malloc`: allocates at least `size` bytes, clamping sizes below
    /// 16 up to 16 so every returned block is at least 16-byte aligned (C
    /// `max_align_t`) and `size == 0` returns a unique non-null allocation.
    ///
    /// Never writes `errno`.
    #[inline]
    pub fn alloc_raw(&self, size: usize) -> Result<NonNull<u8>, CAllocError> {
        c_alloc_in::<P>(None, size, false)
    }

    /// C-shaped zeroed allocation (`calloc` after overflow-checked
    /// multiplication): allocates at least `size` zero-initialized bytes,
    /// clamping sizes below 16 up to 16 for 16-byte alignment and unique
    /// zero-size blocks.
    ///
    /// Never writes `errno`.
    #[inline]
    pub fn zalloc_raw(&self, size: usize) -> Result<NonNull<u8>, CAllocError> {
        c_alloc_in::<P>(None, size, true)
    }

    /// C-shaped aligned allocation (`aligned_alloc` / `posix_memalign` /
    /// `memalign`): rejects zero or non-power-of-two alignments with
    /// [`CAllocError::InvalidAlignment`], returns a unique non-null block for
    /// `size == 0`, and never writes `errno`.
    #[inline]
    pub fn alloc_aligned_raw(&self, size: usize, align: usize) -> Result<NonNull<u8>, CAllocError> {
        c_alloc_aligned_in::<P>(None, size, align, false)
    }

    /// Zero-initialized variant of
    /// [`alloc_aligned_raw`](Self::alloc_aligned_raw). Never writes `errno`.
    #[inline]
    pub fn zalloc_aligned_raw(
        &self,
        size: usize,
        align: usize,
    ) -> Result<NonNull<u8>, CAllocError> {
        c_alloc_aligned_in::<P>(None, size, align, true)
    }

    /// C-shaped `realloc`: resizes `ptr` to at least `new_size` bytes,
    /// preserving the smaller of the old and new byte counts.
    ///
    /// - `ptr = None` behaves like [`alloc_raw(new_size)`](Self::alloc_raw).
    /// - Sizes below 16 (including `new_size == 0`) are clamped up to 16 so
    ///   shrink-realloc always remains 16-byte aligned and `realloc_raw(Some(p), 0)`
    ///   returns a unique non-null block (matching musl and mimalloc semantics).
    /// - On [`Err(CAllocError::OutOfMemory)`](CAllocError::OutOfMemory), the
    ///   original allocation remains live and untouched.
    /// - Never writes `errno`.
    ///
    /// # Safety
    /// If `ptr` is `Some(p)`, `p` must denote a live allocation returned by
    /// this allocator that is not concurrently freed or reallocated.
    #[inline]
    pub unsafe fn realloc_raw(
        &self,
        ptr: Option<NonNull<u8>>,
        new_size: usize,
    ) -> Result<NonNull<u8>, CAllocError> {
        // SAFETY: forwarded from caller contract.
        unsafe { c_realloc_in::<P>(None, ptr, new_size) }
    }

    /// Aligned variant of [`realloc_raw`](Self::realloc_raw): resizes `ptr` to
    /// at least `new_size` bytes aligned to `align`, preserving the smaller of
    /// the old and new byte counts.
    ///
    /// - Rejects zero or non-power-of-two `align` with
    ///   [`CAllocError::InvalidAlignment`], leaving any `Some(p)` untouched.
    /// - `ptr = None` behaves like
    ///   [`alloc_aligned_raw(new_size, align)`](Self::alloc_aligned_raw).
    /// - On [`Err(CAllocError::OutOfMemory)`](CAllocError::OutOfMemory), the
    ///   original allocation remains live and untouched.
    /// - Never writes `errno`.
    ///
    /// # Safety
    /// If `ptr` is `Some(p)`, `p` must denote a live allocation returned by
    /// this allocator that is not concurrently freed or reallocated.
    #[inline]
    pub unsafe fn realloc_aligned_raw(
        &self,
        ptr: Option<NonNull<u8>>,
        new_size: usize,
        align: usize,
    ) -> Result<NonNull<u8>, CAllocError> {
        // SAFETY: forwarded from caller contract.
        unsafe { c_realloc_aligned_in::<P>(None, ptr, new_size, align) }
    }

    /// C-shaped `free`: releases `ptr` (no-op when `None`). Never writes
    /// `errno`.
    ///
    /// # Safety
    /// If `ptr` is `Some(p)`, `p` must denote a live allocation returned by
    /// this allocator or a live [`Heap<P>`] that has not already been freed.
    #[inline]
    pub unsafe fn free_raw(&self, ptr: Option<NonNull<u8>>) {
        init::debug_assert_bound_pal::<P>();
        if let Some(p) = ptr {
            // SAFETY: caller proves `p` is a live allocation from this allocator.
            unsafe { free::free::<P>(p.as_ptr().cast()) };
        }
    }

    /// C23-shaped `free_sized`: releases `ptr` (no-op when `None`), validating
    /// `size` against the block's usable size in debug builds. Never writes
    /// `errno`.
    ///
    /// # Safety
    /// If `ptr` is `Some(p)`, `p` must denote a live allocation returned by
    /// this allocator or a live [`Heap<P>`] with requested size `size` that has
    /// not already been freed.
    #[inline]
    pub unsafe fn free_sized_raw(&self, ptr: Option<NonNull<u8>>, size: usize) {
        init::debug_assert_bound_pal::<P>();
        if let Some(p) = ptr {
            // SAFETY: caller proves `p` is live and matches `size`.
            unsafe { free::free_size::<P>(p.as_ptr().cast(), size) };
        }
    }

    /// C23-shaped `free_aligned_sized`: releases `ptr` (no-op when `None`),
    /// validating `size` and power-of-two `align` in debug builds. Never writes
    /// `errno`.
    ///
    /// # Safety
    /// If `ptr` is `Some(p)`, `p` must denote a live allocation returned by
    /// this allocator or a live [`Heap<P>`] with requested size `size` and
    /// power-of-two alignment `align` that has not already been freed.
    #[inline]
    pub unsafe fn free_aligned_sized_raw(
        &self,
        ptr: Option<NonNull<u8>>,
        size: usize,
        align: usize,
    ) {
        init::debug_assert_bound_pal::<P>();
        if let Some(p) = ptr {
            // SAFETY: caller proves `p` is live and matches `size` and `align`.
            unsafe { free::free_size_aligned::<P>(p.as_ptr().cast(), size, align) };
        }
    }

    /// C-shaped `malloc_good_size` / `nallocx`: returns the rounded allocation
    /// size that the allocator would actually reserve for a request of `size`
    /// bytes.
    #[inline]
    #[must_use]
    pub fn good_size(&self, size: usize) -> usize {
        init::check_bound_pal::<P>();
        alloc::rounded_alloc_size::<P>(size)
    }

    /// C-shaped `malloc_usable_size`: returns the usable byte capacity of
    /// `ptr`, or `0` when `ptr` is `None`.
    ///
    /// # Safety
    /// If `ptr` is `Some(p)`, `p` must denote a live allocation returned by
    /// this allocator or a live [`Heap<P>`].
    #[inline]
    #[must_use]
    pub unsafe fn usable_size_raw(&self, ptr: Option<NonNull<u8>>) -> usize {
        init::debug_assert_bound_pal::<P>();
        match ptr {
            // SAFETY: caller proves `p` is a live allocation from this allocator.
            Some(p) => unsafe { free::usable_size::<P>(p.as_ptr().cast()) },
            None => 0,
        }
    }

    /// Donates `len` bytes at `start` to the allocator permanently.
    ///
    /// # Safety
    /// `start..start + len` must satisfy [`Pal`] obligation 4 (exclusively
    /// owned by the allocator for the rest of the process lifetime), and
    /// `is_zero` must be true only if every byte is zero.
    #[inline]
    #[must_use]
    pub unsafe fn add_region(&self, start: NonNull<u8>, len: usize, is_zero: bool) -> bool {
        // SAFETY: forwarded from caller contract.
        unsafe { region::add_region::<P>(start, len, is_zero) }
    }

    /// Allocates a block satisfying `layout`.
    #[inline]
    pub fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        allocate_in::<P>(None, layout, false)
    }

    /// Allocates a zero-initialized block satisfying `layout`.
    #[inline]
    pub fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        allocate_in::<P>(None, layout, true)
    }

    /// Deallocates a block previously returned by this allocator.
    ///
    /// # Safety
    /// If `layout.size() > 0`, `ptr` must denote a live allocation returned by
    /// this allocator with a layout compatible with `layout`, and must not be
    /// used after this call.
    #[inline]
    pub unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        if layout.size() > 0 {
            // SAFETY: caller proves `ptr` is live for `layout`.
            unsafe { dealloc_raw::<P>(ptr.as_ptr(), layout) };
        }
    }

    /// Grows an existing allocation to `new_layout` (`new_layout.size() >=
    /// old_layout.size()`), preserving the first `old_layout.size()` bytes.
    ///
    /// # Safety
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
    /// Never initializes a thread heap or refills an empty direct-cache bin.
    /// Embedders using a dedicated interrupt [`ThreadContext`](crate::parts::ThreadContext)
    /// (per `Pal` obligation 9) must pre-warm the required size classes on that
    /// context from non-interrupt code while interrupts are masked, **keeping at
    /// least one live anchor block allocated per pre-warmed size class** until
    /// context teardown (for example, allocating two blocks and freeing one) so
    /// periodic retired-page collection never releases the page and local
    /// [`try_free_atomic`](Self::try_free_atomic) sees `used > 1`.
    ///
    /// # Safety
    /// The caller must hold exclusive access to the calling thread/CPU's
    /// allocator context — this call must not interrupt any in-progress
    /// allocator operation on that same thread/context — and any returned
    /// pointer must be freed via this allocator.
    #[inline]
    #[must_use]
    pub unsafe fn try_alloc_atomic(&self, layout: Layout) -> Option<NonNull<u8>> {
        init::debug_assert_bound_pal::<P>();
        // SAFETY: caller upholds exclusive access to the current thread context.
        unsafe { alloc::try_alloc_local_fast::<P>(layout, false) }
    }

    /// Zero-initialized variant of [`try_alloc_atomic`](Self::try_alloc_atomic).
    ///
    /// # Safety
    /// Same safety contract as [`try_alloc_atomic`](Self::try_alloc_atomic).
    #[inline]
    #[must_use]
    pub unsafe fn try_alloc_zeroed_atomic(&self, layout: Layout) -> Option<NonNull<u8>> {
        init::debug_assert_bound_pal::<P>();
        // SAFETY: caller upholds exclusive access to the current thread context.
        unsafe { alloc::try_alloc_local_fast::<P>(layout, true) }
    }

    /// Lock-free, non-blocking free attempt that never takes an allocator lock
    /// or calls the OS/platform memory layer.
    ///
    /// Returns `true` when `ptr` was freed immediately, or `false` if freeing
    /// could block or require locking (the block is not freed and must still be
    /// passed to [`deallocate`](Self::deallocate) later, though word 0 may have
    /// been modified by an uncommitted foreign push attempt).
    ///
    /// # Safety
    /// `ptr` must point to a live non-zero-sized allocation returned by this
    /// allocator or a live [`Heap<P>`] that is not concurrently freed or
    /// reallocated, and the caller must hold exclusive access to the calling
    /// thread/CPU's allocator context.
    #[inline]
    #[must_use]
    pub unsafe fn try_free_atomic(&self, ptr: NonNull<u8>) -> bool {
        init::debug_assert_bound_pal::<P>();
        // SAFETY: caller upholds liveness of `ptr` and current-context exclusivity.
        unsafe { free::try_free_atomic::<P>(ptr) }
    }

    /// Returns the usable byte capacity of a live non-zero-sized allocation.
    ///
    /// # Safety
    /// `ptr` must point to a live non-zero-sized allocation returned by this
    /// allocator or a [`Heap<P>`].
    #[inline]
    #[must_use]
    pub unsafe fn usable_size(&self, ptr: NonNull<u8>) -> usize {
        // SAFETY: caller proves `ptr` is a live non-ZST allocation from this allocator.
        unsafe { free::usable_size::<P>(ptr.as_ptr().cast()) }
    }

    /// Returns `true` if `ptr` maps to a registered allocator page slice
    /// currently managed by this allocator.
    #[inline]
    #[must_use]
    pub fn owns(&self, ptr: *const u8) -> bool {
        init::check_bound_pal::<P>();
        // SAFETY: `check_owned` reads only the immortal atomic page map.
        unsafe { heap::check_owned::<P>(ptr.cast()) }
    }

    /// Triggers garbage collection and memory reclamation for the current
    /// thread (`force = true` performs eager purging of idle arena slices).
    #[inline]
    pub fn collect(&self, force: bool) {
        // SAFETY: safe to invoke on any live thread.
        unsafe { thread_heap::collect::<P>(force) };
    }

    /// Captures a point-in-time snapshot of process-wide allocator statistics.
    #[inline]
    pub fn stats(&self) -> Stats {
        Stats::capture::<P>()
    }
}

unsafe impl<P: Pal> GlobalAlloc for Allocator<P> {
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
#[must_use = "dropping a Heap immediately bulk-frees all allocations belonging to it"]
pub struct Heap<P: Pal> {
    ptr: HeapPtr,
    _not_send_sync: PhantomData<*mut P>,
}

impl<P: Pal> fmt::Debug for Heap<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Heap").finish_non_exhaustive()
    }
}

impl<P: Pal> Heap<P> {
    /// Creates a new isolated heap owned by the calling thread.
    #[inline]
    pub fn new() -> Result<Self, AllocError> {
        // SAFETY: `heap::create` initializes allocator state as needed.
        let raw = unsafe { heap::create::<P>() };
        let ptr = HeapPtr::new(raw).ok_or(AllocError)?;
        Ok(Self {
            ptr,
            _not_send_sync: PhantomData,
        })
    }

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
    /// If `layout.size() > 0`, `ptr` must denote a live allocation returned by
    /// this heap with a layout compatible with `layout`.
    #[inline]
    pub unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        // SAFETY: forwarded from caller contract.
        unsafe { Allocator::<P>::new().deallocate(ptr, layout) };
    }

    /// Grows an existing allocation from this heap to `new_layout`.
    ///
    /// # Safety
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

    /// C-shaped `malloc` scoped to this heap (clamps sizes `< 16` up to 16).
    /// Never writes `errno`.
    #[inline]
    pub fn alloc_raw(&self, size: usize) -> Result<NonNull<u8>, CAllocError> {
        c_alloc_in::<P>(Some(self.heap()), size, false)
    }

    /// C-shaped zeroed allocation scoped to this heap (clamps sizes `< 16` up
    /// to 16). Never writes `errno`.
    #[inline]
    pub fn zalloc_raw(&self, size: usize) -> Result<NonNull<u8>, CAllocError> {
        c_alloc_in::<P>(Some(self.heap()), size, true)
    }

    /// C-shaped aligned allocation scoped to this heap. Never writes `errno`.
    #[inline]
    pub fn alloc_aligned_raw(&self, size: usize, align: usize) -> Result<NonNull<u8>, CAllocError> {
        c_alloc_aligned_in::<P>(Some(self.heap()), size, align, false)
    }

    /// Zero-initialized aligned allocation scoped to this heap. Never writes
    /// `errno`.
    #[inline]
    pub fn zalloc_aligned_raw(
        &self,
        size: usize,
        align: usize,
    ) -> Result<NonNull<u8>, CAllocError> {
        c_alloc_aligned_in::<P>(Some(self.heap()), size, align, true)
    }

    /// C-shaped `realloc` scoped to this heap (clamps sizes `< 16` up to 16,
    /// returning a unique non-null block for `new_size == 0`). Never writes
    /// `errno`.
    ///
    /// # Safety
    /// If `ptr` is `Some(p)`, `p` must denote a live allocation returned by
    /// this heap.
    #[inline]
    pub unsafe fn realloc_raw(
        &self,
        ptr: Option<NonNull<u8>>,
        new_size: usize,
    ) -> Result<NonNull<u8>, CAllocError> {
        // SAFETY: forwarded from caller contract.
        unsafe { c_realloc_in::<P>(Some(self.heap()), ptr, new_size) }
    }

    /// Aligned variant of [`realloc_raw`](Self::realloc_raw) scoped to this
    /// heap. Rejects zero or non-power-of-two `align` with
    /// [`CAllocError::InvalidAlignment`] (leaving `ptr` live) and never writes
    /// `errno`.
    ///
    /// # Safety
    /// If `ptr` is `Some(p)`, `p` must denote a live allocation returned by
    /// this heap.
    #[inline]
    pub unsafe fn realloc_aligned_raw(
        &self,
        ptr: Option<NonNull<u8>>,
        new_size: usize,
        align: usize,
    ) -> Result<NonNull<u8>, CAllocError> {
        // SAFETY: forwarded from caller contract.
        unsafe { c_realloc_aligned_in::<P>(Some(self.heap()), ptr, new_size, align) }
    }

    /// C-shaped `free` for a block allocated from this heap (`None` is a
    /// no-op). Never writes `errno`.
    ///
    /// # Safety
    /// If `ptr` is `Some(p)`, `p` must denote a live allocation returned by
    /// this heap.
    #[inline]
    pub unsafe fn free_raw(&self, ptr: Option<NonNull<u8>>) {
        // SAFETY: forwarded from caller contract.
        unsafe { Allocator::<P>::new().free_raw(ptr) };
    }

    /// C23-shaped `free_sized` for a block allocated from this heap (`None` is
    /// a no-op), validating `size` in debug builds. Never writes `errno`.
    ///
    /// # Safety
    /// If `ptr` is `Some(p)`, `p` must denote a live allocation returned by
    /// this heap with requested size `size`.
    #[inline]
    pub unsafe fn free_sized_raw(&self, ptr: Option<NonNull<u8>>, size: usize) {
        // SAFETY: forwarded from caller contract.
        unsafe { Allocator::<P>::new().free_sized_raw(ptr, size) };
    }

    /// C23-shaped `free_aligned_sized` for a block allocated from this heap
    /// (`None` is a no-op), validating `size` and power-of-two `align` in debug
    /// builds. Never writes `errno`.
    ///
    /// # Safety
    /// If `ptr` is `Some(p)`, `p` must denote a live allocation returned by
    /// this heap with requested size `size` and power-of-two alignment `align`.
    #[inline]
    pub unsafe fn free_aligned_sized_raw(
        &self,
        ptr: Option<NonNull<u8>>,
        size: usize,
        align: usize,
    ) {
        // SAFETY: forwarded from caller contract.
        unsafe { Allocator::<P>::new().free_aligned_sized_raw(ptr, size, align) };
    }

    /// C-shaped usable-size query (`0` for `None`).
    ///
    /// # Safety
    /// If `ptr` is `Some(p)`, `p` must denote a live allocation returned by
    /// this heap.
    #[inline]
    #[must_use]
    pub unsafe fn usable_size_raw(&self, ptr: Option<NonNull<u8>>) -> usize {
        // SAFETY: forwarded from caller contract.
        unsafe { Allocator::<P>::new().usable_size_raw(ptr) }
    }

    /// Returns `true` if `ptr` maps to a registered allocator page slice
    /// currently owned by this heap.
    #[inline]
    #[must_use]
    pub fn owns(&self, ptr: *const u8) -> bool {
        self.heap().contains_ptr::<P>(ptr.cast())
    }

    /// Collects unused memory belonging to this heap.
    #[inline]
    pub fn collect(&self, force: bool) {
        // SAFETY: the caller holds no internal token or page proof.
        unsafe { self.heap().collect::<P>(force) };
    }
}

impl<P: Pal> Drop for Heap<P> {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: `self.ptr` is owned exclusively by this `Heap` and destroyed once.
        unsafe { heap::destroy::<P>(self.ptr.as_ptr()) };
    }
}

/// Immutable snapshot of process-wide allocator statistics.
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
    #[inline]
    pub fn capture<P: Pal>() -> Self {
        init::prepare::<P>();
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

/// Process-wide runtime allocator configuration for platform `P`.
pub struct Config<P: Pal>(PhantomData<fn() -> P>);

impl<P: Pal> Clone for Config<P> {
    #[inline]
    fn clone(&self) -> Self {
        *self
    }
}

impl<P: Pal> Copy for Config<P> {}

impl<P: Pal> Default for Config<P> {
    #[inline]
    fn default() -> Self {
        Self(PhantomData)
    }
}

impl<P: Pal> fmt::Debug for Config<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config").finish()
    }
}

impl<P: Pal> Config<P> {
    /// Delay in milliseconds before idle arena slices are purged/decommitted.
    #[inline]
    #[must_use]
    pub fn purge_delay_ms() -> i64 {
        init::prepare::<P>();
        options::purge_delay_ms()
    }

    /// Sets the purge delay in milliseconds (`0` = immediate, `< 0` = disabled).
    #[inline]
    pub fn set_purge_delay_ms(delay_ms: i64) {
        init::prepare::<P>();
        options::OptionId::PurgeDelay.set::<P>(delay_ms);
        arena::on_purge_delay_changed::<P>();
    }

    /// Whether newly reserved memory is eagerly committed.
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
        init::prepare::<P>();
        options::OptionId::ArenaEagerCommit.set_enabled::<P>(enable);
    }

    /// Whether explicit huge / large OS pages are permitted.
    #[inline]
    #[must_use]
    pub fn allow_large_os_pages() -> bool {
        init::prepare::<P>();
        options::allow_large_os_pages()
    }

    /// Enables or disables explicit large OS pages.
    #[inline]
    pub fn set_allow_large_os_pages(enable: bool) {
        init::prepare::<P>();
        options::OptionId::AllowLargeOsPages.set_enabled::<P>(enable);
    }

    /// Whether transparent huge pages (THP) may be requested on supporting OSes.
    #[inline]
    #[must_use]
    pub fn allow_thp() -> bool {
        init::prepare::<P>();
        options::thp_policy().is_enabled()
    }

    /// Enables or disables transparent huge pages.
    #[inline]
    pub fn set_allow_thp(enable: bool) {
        init::prepare::<P>();
        options::OptionId::AllowThp.set_enabled::<P>(enable);
        if enable {
            arena::on_thp_enabled::<P>();
        }
    }

    /// Whether allocator errors are printed to diagnostic output.
    #[inline]
    #[must_use]
    pub fn show_errors() -> bool {
        init::prepare::<P>();
        options::show_errors()
    }

    /// Enables or disables diagnostic error output.
    #[inline]
    pub fn set_show_errors(enable: bool) {
        init::prepare::<P>();
        options::OptionId::ShowErrors.set_enabled::<P>(enable);
    }

    /// Whether allocator statistics are printed during
    /// [`Allocator::process_exit`].
    #[inline]
    #[must_use]
    pub fn show_stats_on_exit() -> bool {
        init::prepare::<P>();
        options::show_stats()
    }

    /// Enables or disables process-exit statistics output during
    /// [`Allocator::process_exit`].
    #[inline]
    pub fn set_show_stats_on_exit(enable: bool) {
        init::prepare::<P>();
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

    /// Effective maximum allocation size, in bytes, served from arenas.
    ///
    /// Allocations whose slice footprint exceeds this threshold bypass arenas
    /// and use direct OS mappings that are immediately released when freed.
    #[inline]
    #[must_use]
    pub fn arena_max_object_size() -> usize {
        init::prepare::<P>();
        arena::arena_max_object_size()
    }

    /// Sets the maximum allocation size, in bytes, served from arenas.
    ///
    /// Values are clamped to `[64 KiB, ARENA_MAX_SIZE - BCHUNK_SIZE]` and
    /// rounded up to the 64 KiB arena slice granularity.
    #[inline]
    pub fn set_arena_max_object_size(bytes: usize) {
        init::prepare::<P>();
        arena::set_arena_max_object_size::<P>(bytes);
    }
}
