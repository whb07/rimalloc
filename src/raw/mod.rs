//! Crate-private C/C++ interposition entrypoints (`interpose` and
//! `cxx-overrides` features).

#[cfg(feature = "bench-diagnostics")]
pub(crate) mod bench_diagnostics;
#[cfg(all(
    rimalloc_os_process,
    not(rimalloc_no_bootstrap),
    any(
        test,
        all(rimalloc_export_libc_aliases, not(rimalloc_sanitizer_runtime))
    )
))]
mod bootstrap;
#[cfg(rimalloc_export_cxx_aliases)]
mod cxx;
#[cfg(any(test, rimalloc_c_malloc_fast, rimalloc_export_libc_aliases))]
mod libc_unix;
#[cfg(rimalloc_osx_interpose)]
mod macos_interpose;
#[cfg(rimalloc_export_msvc_aliases)]
mod msvc;
#[cfg(any(test, rimalloc_export_libc_aliases, rimalloc_osx_interpose))]
mod posix;

#[cfg(any(
    all(rimalloc_export_libc_aliases, not(rimalloc_sanitizer_runtime)),
    rimalloc_export_msvc_aliases,
    all(test, rimalloc_os_process)
))]
mod errno_alloc {
    use core::ffi::c_void;

    use crate::pal::ActivePal;
    use rimalloc_core::__raw::alloc::AllocResult;
    use rimalloc_core::__raw::layout::AllocatedBlock;
    use rimalloc_core::Pal;

    /// Sets `errno = ENOMEM` and returns null on an allocation failure.
    /// Outlined cold so hot allocation exports never inline errno TLS lookups.
    #[cold]
    #[inline(never)]
    pub(super) fn oom_null() -> *mut c_void {
        crate::pal::set_errno(crate::pal::ENOMEM);
        core::ptr::null_mut()
    }

    /// Sets `errno = ENOMEM` if an allocation returned null.
    #[inline(always)]
    pub(super) fn finish_alloc(p: *mut c_void) -> *mut c_void {
        if p.is_null() {
            return oom_null();
        }
        p
    }

    /// Bare pointer result for libc/MSVC `malloc` and `calloc` entry points
    /// whose slow paths set `errno = ENOMEM` before returning null, keeping
    /// the hot fast paths frameless tail-callers.
    #[repr(transparent)]
    struct ErrnoPtr(*mut c_void);

    #[inline(never)]
    unsafe fn malloc_generic_errno<P: Pal>(
        theap: rimalloc_core::__raw::thread_heap::ThreadHeapPtr,
        padded: usize,
        zero: bool,
    ) -> *mut c_void {
        // SAFETY: forwarded from `AllocResult::malloc_generic`.
        ErrnoPtr::from_block(unsafe {
            rimalloc_core::__raw::page::malloc_generic_entry::<P>(Some(theap), padded, zero)
        })
        .0
    }

    #[inline(never)]
    unsafe fn theap_alloc_errno<P: Pal>(
        theap: rimalloc_core::__raw::thread_heap::ThreadHeapPtr,
        size: usize,
        zero: bool,
    ) -> *mut c_void {
        // SAFETY: forwarded from `AllocResult::theap_alloc`.
        ErrnoPtr::from_block(unsafe { theap.alloc_ex::<P>(size, zero, None) }).0
    }

    impl AllocResult for ErrnoPtr {
        #[inline(always)]
        fn from_block(block: Option<AllocatedBlock>) -> Self {
            Self(block.map_or_else(oom_null, AllocatedBlock::as_c_void))
        }

        #[inline(always)]
        fn as_c_void(&self) -> *mut c_void {
            self.0
        }

        #[inline(always)]
        unsafe fn malloc_generic<P: Pal>(
            theap: rimalloc_core::__raw::thread_heap::ThreadHeapPtr,
            padded: usize,
            zero: bool,
        ) -> Self {
            // SAFETY: forwarded from caller.
            Self(unsafe { malloc_generic_errno::<P>(theap, padded, zero) })
        }

        #[inline(always)]
        unsafe fn theap_alloc<P: Pal>(
            theap: rimalloc_core::__raw::thread_heap::ThreadHeapPtr,
            size: usize,
            zero: bool,
        ) -> Self {
            // SAFETY: forwarded from caller.
            Self(unsafe { theap_alloc_errno::<P>(theap, size, zero) })
        }
    }

    #[inline(always)]
    pub(super) fn alloc_malloc_errno(size: usize) -> *mut c_void {
        // SAFETY: `alloc_with_usable` uses the calling thread's default heap.
        unsafe {
            rimalloc_core::__raw::alloc::alloc_with_usable::<ActivePal, ErrnoPtr>(size, false)
        }
        .0
    }

    #[cfg(any(
        not(rimalloc_c_malloc_fast),
        rimalloc_export_msvc_aliases,
        all(test, rimalloc_os_process)
    ))]
    #[inline(always)]
    pub(super) fn alloc_calloc_errno(count: usize, size: usize) -> *mut c_void {
        #[cold]
        #[inline(never)]
        fn overflow(count: usize, size: usize) -> *mut c_void {
            rimalloc_core::__raw::alloc::report_calloc_mul_overflow::<ActivePal>(count, size);
            oom_null()
        }

        let total = if count == 1 {
            size
        } else if let Some(total) = count.checked_mul(size) {
            total
        } else {
            return overflow(count, size);
        };
        // SAFETY: `alloc_with_usable` uses the calling thread's default heap.
        unsafe {
            rimalloc_core::__raw::alloc::alloc_with_usable::<ActivePal, ErrnoPtr>(total, true)
        }
        .0
    }
}

/// Sets `errno` for an aligned allocation that returned null and returns null:
/// `EINVAL` for an alignment the allocator rejects (not a power of two, the
/// rule of `Alignment::new`), `ENOMEM` for overflow or exhaustion.
///
/// Classifying after the fact keeps the allocation itself on the plain
/// pointer-returning path, with no error value carried back from it.
#[cfg(any(test, rimalloc_errno))]
#[cold]
#[inline(never)]
fn aligned_failure(alignment: usize) -> *mut core::ffi::c_void {
    let err = if rimalloc_core::__raw::scalar::Alignment::new(alignment).is_some() {
        crate::pal::ENOMEM
    } else {
        crate::pal::EINVAL
    };
    crate::pal::set_errno(err);
    core::ptr::null_mut()
}

/// Sets `errno` from `alignment` if an aligned allocation returned null.
#[cfg(any(test, rimalloc_errno))]
#[inline(always)]
pub(super) fn finish_aligned(
    p: *mut core::ffi::c_void,
    alignment: usize,
) -> *mut core::ffi::c_void {
    if p.is_null() {
        return aligned_failure(alignment);
    }
    p
}

#[cfg(all(test, rimalloc_os_process))]
mod tests {
    use super::errno_alloc::{alloc_calloc_errno, alloc_malloc_errno, finish_alloc};
    use crate::pal::ActivePal as P;
    use rimalloc_core::__raw::free::free;

    #[test]
    fn errno_alloc_helpers_allocate_and_report_oom() {
        let p = alloc_malloc_errno(64);
        assert!(!p.is_null());
        unsafe { free::<P>(p) };

        let z = alloc_calloc_errno(4, 16);
        assert!(!z.is_null());
        unsafe {
            assert!(
                core::slice::from_raw_parts(z.cast::<u8>(), 64)
                    .iter()
                    .all(|&b| b == 0)
            );
            free::<P>(z);
        }

        assert!(alloc_calloc_errno(usize::MAX, 2).is_null());
        assert!(finish_alloc(core::ptr::null_mut()).is_null());
    }
}
