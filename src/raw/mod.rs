//! Crate-private C/C++ interposition entrypoints (`interpose` and
//! `cxx-overrides` features).

#[cfg(all(
    mi_os_process,
    not(mi_c_malloc_fast),
    any(test, all(mi_export_libc_aliases, not(mi_sanitizer_runtime)))
))]
mod bootstrap;
#[cfg(mi_export_cxx_aliases)]
mod cxx;
#[cfg(any(test, mi_c_malloc_fast, mi_export_libc_aliases))]
mod libc_unix;
#[cfg(mi_osx_interpose)]
mod macos_interpose;
#[cfg(mi_export_msvc_aliases)]
mod msvc;
#[cfg(any(test, mi_export_libc_aliases, mi_osx_interpose))]
mod posix;

/// Sets `errno = ENOMEM` and returns null on an allocation failure. Outlined
/// cold so hot allocation exports never inline errno TLS lookups.
#[cfg(any(
    all(mi_export_libc_aliases, not(mi_sanitizer_runtime)),
    mi_export_msvc_aliases,
    all(test, mi_os_process)
))]
#[cold]
#[inline(never)]
fn oom_null() -> *mut core::ffi::c_void {
    crate::pal::set_errno(crate::pal::ENOMEM);
    core::ptr::null_mut()
}

/// Sets `errno = ENOMEM` if an allocation returned null.
#[cfg(any(
    all(mi_export_libc_aliases, not(mi_sanitizer_runtime)),
    mi_export_msvc_aliases,
    all(test, mi_os_process)
))]
#[inline(always)]
fn finish_alloc(p: *mut core::ffi::c_void) -> *mut core::ffi::c_void {
    if p.is_null() {
        return oom_null();
    }
    p
}

/// Bare pointer result for libc/MSVC `malloc` and `calloc` entry points whose
/// slow paths set `errno = ENOMEM` before returning null, keeping the hot fast
/// paths frameless tail-callers.
#[cfg(any(
    all(mi_export_libc_aliases, not(mi_sanitizer_runtime)),
    mi_export_msvc_aliases,
    all(test, mi_os_process)
))]
#[repr(transparent)]
struct ErrnoPtr(*mut core::ffi::c_void);

#[cfg(any(
    all(mi_export_libc_aliases, not(mi_sanitizer_runtime)),
    mi_export_msvc_aliases,
    all(test, mi_os_process)
))]
#[inline(never)]
unsafe fn malloc_generic_errno(
    theap: *mut crate::types::ThreadHeap,
    padded: usize,
    zero_huge_alignment: usize,
) -> *mut core::ffi::c_void {
    // SAFETY: forwarded from `AllocResult::malloc_generic`.
    match unsafe {
        crate::allocator::page::malloc_generic_entry(theap, padded, zero_huge_alignment)
    } {
        Some(block) => block.as_c_void(),
        None => oom_null(),
    }
}

#[cfg(any(
    all(mi_export_libc_aliases, not(mi_sanitizer_runtime)),
    mi_export_msvc_aliases,
    all(test, mi_os_process)
))]
#[inline(never)]
unsafe fn theap_malloc_zero_errno(
    theap: *mut crate::types::ThreadHeap,
    size: usize,
    zero: bool,
) -> *mut core::ffi::c_void {
    // SAFETY: forwarded from `AllocResult::theap_malloc_zero`.
    match unsafe { crate::allocator::alloc::_mi_theap_malloc_zero_ex(theap, size, zero, None) } {
        Some(block) => block.as_c_void(),
        None => oom_null(),
    }
}

#[cfg(any(
    all(mi_export_libc_aliases, not(mi_sanitizer_runtime)),
    mi_export_msvc_aliases,
    all(test, mi_os_process)
))]
impl crate::allocator::alloc::AllocResult for ErrnoPtr {
    #[inline(always)]
    fn from_block(block: Option<crate::types::AllocatedBlock>) -> Self {
        Self(match block {
            Some(block) => block.as_c_void(),
            None => oom_null(),
        })
    }

    #[inline(always)]
    fn as_c_void(&self) -> *mut core::ffi::c_void {
        self.0
    }

    #[inline(always)]
    unsafe fn malloc_generic(
        theap: *mut crate::types::ThreadHeap,
        padded: usize,
        zero_huge_alignment: usize,
    ) -> Self {
        // SAFETY: forwarded from caller.
        Self(unsafe { malloc_generic_errno(theap, padded, zero_huge_alignment) })
    }

    #[inline(always)]
    unsafe fn theap_malloc_zero(
        theap: *mut crate::types::ThreadHeap,
        size: usize,
        zero: bool,
    ) -> Self {
        // SAFETY: forwarded from caller.
        Self(unsafe { theap_malloc_zero_errno(theap, size, zero) })
    }
}

#[cfg(any(
    all(mi_export_libc_aliases, not(mi_sanitizer_runtime)),
    mi_export_msvc_aliases,
    all(test, mi_os_process)
))]
#[inline(always)]
fn alloc_malloc_errno(size: usize) -> *mut core::ffi::c_void {
    // SAFETY: `alloc_with_usable` uses the calling thread's default heap.
    unsafe { crate::allocator::alloc::alloc_with_usable::<ErrnoPtr>(size, false) }.0
}

#[cfg(any(
    all(
        mi_export_libc_aliases,
        not(mi_c_malloc_fast),
        not(mi_sanitizer_runtime)
    ),
    mi_export_msvc_aliases,
    all(test, mi_os_process)
))]
#[cold]
#[inline(never)]
fn calloc_mul_overflow_errno(count: usize, size: usize) -> *mut core::ffi::c_void {
    crate::allocator::alloc::report_calloc_mul_overflow(count, size);
    oom_null()
}

#[cfg(any(
    all(
        mi_export_libc_aliases,
        not(mi_c_malloc_fast),
        not(mi_sanitizer_runtime)
    ),
    mi_export_msvc_aliases,
    all(test, mi_os_process)
))]
#[inline(always)]
fn alloc_calloc_errno(count: usize, size: usize) -> *mut core::ffi::c_void {
    let total = if count == 1 {
        size
    } else if let Some(total) = count.checked_mul(size) {
        total
    } else {
        return calloc_mul_overflow_errno(count, size);
    };
    // SAFETY: `alloc_with_usable` uses the calling thread's default heap.
    unsafe { crate::allocator::alloc::alloc_with_usable::<ErrnoPtr>(total, true) }.0
}

/// Sets `errno` for an aligned allocation that returned null and returns null:
/// `EINVAL` for an alignment the allocator rejects (not a power of two, the
/// rule of `Alignment::new`), `ENOMEM` for overflow or exhaustion.
///
/// Classifying after the fact keeps the allocation itself on the plain
/// pointer-returning path, with no error value carried back from it.
#[cfg(mi_errno)]
#[cold]
#[inline(never)]
fn aligned_failure(alignment: usize) -> *mut core::ffi::c_void {
    let err = if crate::types::Alignment::new(alignment).is_some() {
        crate::pal::ENOMEM
    } else {
        crate::pal::EINVAL
    };
    crate::pal::set_errno(err);
    core::ptr::null_mut()
}

#[cfg(all(test, mi_os_process))]
mod tests {
    use super::{alloc_calloc_errno, alloc_malloc_errno, finish_alloc};
    use crate::allocator::free::mi_free;

    #[test]
    fn errno_alloc_helpers_allocate_and_report_oom() {
        let p = alloc_malloc_errno(64);
        assert!(!p.is_null());
        unsafe { mi_free(p) };

        let z = alloc_calloc_errno(4, 16);
        assert!(!z.is_null());
        unsafe {
            assert!(
                core::slice::from_raw_parts(z.cast::<u8>(), 64)
                    .iter()
                    .all(|&b| b == 0)
            );
            mi_free(z);
        }

        assert!(alloc_calloc_errno(usize::MAX, 2).is_null());
        assert!(finish_alloc(core::ptr::null_mut()).is_null());
    }
}
