use core::ffi::c_void;
use core::ptr;

use crate::allocator::aligned::mi_malloc_aligned;
use crate::allocator::init::_mi_theap_default;
use crate::allocator::options::_mi_error_message_fmt;
use crate::core_types::Errno;
use crate::internal::mi_unlikely;
use crate::types::mi_theap_t;

use super::{alignment_or_report, mi_malloc, mi_theap_malloc};

type StdNewHandler = Option<unsafe extern "C" fn()>;

fn mi_get_new_handler() -> StdNewHandler {
    type GetNewHandler = unsafe extern "C" fn() -> StdNewHandler;

    let symbol = crate::prim::cxx_get_new_handler();
    if symbol.is_null() {
        None
    } else {
        // SAFETY: the fixed Itanium ABI symbol denotes `std::get_new_handler` with exactly the
        // `GetNewHandler` calling convention and return shape used here.
        let get_new_handler = unsafe { core::mem::transmute::<*mut c_void, GetNewHandler>(symbol) };
        // SAFETY: `get_new_handler` was resolved and typed from that exact fixed symbol.
        unsafe { get_new_handler() }
    }
}

/// # Safety
/// Any nonnull handler returned by the process C++ runtime must remain valid for the synchronous
/// call, use the declared ABI, and not unwind across this Rust/C ABI boundary.
unsafe fn mi_try_new_handler(nothrow: bool) -> bool {
    let h = mi_get_new_handler();
    if let Some(h) = h {
        // SAFETY: the caller guarantees the runtime-provided handler is synchronously callable
        // with this ABI and cannot unwind across the boundary.
        unsafe { h() };
        true
    } else {
        _mi_error_message_fmt(Errno::ENOMEM, format_args!("out of memory in 'new'"));
        if !nothrow {
            // SAFETY: the C `abort` function takes no arguments and does not return.
            crate::prim::abort();
        }
        false
    }
}

/// # Safety
/// `theap` must be null only as a supported default/lazy sentinel, or name a live current-thread
/// heap whose local allocation state may be mutated exclusively by this call. Any nonnull C++
/// new-handler returned during a retry must remain synchronously callable with the declared ABI and
/// must not unwind across this Rust/C ABI boundary.
#[inline(never)]
pub(crate) unsafe extern "C" fn mi_theap_try_new(
    theap: *mut mi_theap_t,
    size: usize,
    nothrow: bool,
) -> *mut c_void {
    // SAFETY: the caller provides the heap dispatch/local-mutation epoch and guarantees that every
    // runtime-provided handler is live, ABI-compatible, and non-unwinding for each synchronous retry.
    unsafe {
        let mut p = mi_theap_malloc(theap, size);
        while p.is_null() && mi_try_new_handler(nothrow) {
            p = mi_theap_malloc(theap, size);
        }
        p
    }
}

/// # Safety
/// The allocator default heap must be available for current-thread exclusive local allocation.
/// Any nonnull C++ new-handler returned during a retry must remain synchronously callable with the
/// declared ABI and must not unwind across this Rust/C ABI boundary.
#[inline(never)]
unsafe extern "C" fn mi_try_new(size: usize, nothrow: bool) -> *mut c_void {
    // SAFETY: the caller supplies the default-heap allocation epoch and the handler
    // liveness/ABI/non-unwind guarantee required by the retry loop.
    unsafe { mi_theap_try_new(_mi_theap_default(), size, nothrow) }
}

/// # Safety
/// `theap` must be null only as a supported default/lazy sentinel, or name a live current-thread
/// heap whose local allocation state may be mutated exclusively by this call. Any nonnull C++
/// new-handler returned during a retry must remain synchronously callable with the declared ABI and
/// must not unwind across this Rust/C ABI boundary.
pub(crate) unsafe extern "C" fn mi_theap_alloc_new(
    theap: *mut mi_theap_t,
    size: usize,
) -> *mut c_void {
    // SAFETY: the caller supplies the heap dispatch/local-mutation epoch and guarantees every
    // runtime-provided handler is live, ABI-compatible, and non-unwinding for synchronous retry.
    unsafe {
        let p = mi_theap_malloc(theap, size);
        if mi_unlikely(p.is_null()) {
            mi_theap_try_new(theap, size, false)
        } else {
            p
        }
    }
}

/// # Safety
/// Any nonnull C++ new-handler returned for a synchronous allocation retry must remain live, use the
/// declared ABI, and not unwind across this Rust/C ABI boundary. A nonnull result is allocator-owned
/// and may be released through this allocator.
pub unsafe extern "C" fn mi_new(size: usize) -> *mut c_void {
    // SAFETY: the caller supplies the default-heap allocation epoch and guarantees any
    // runtime-provided handler is live, ABI-compatible, and non-unwinding for synchronous retry.
    unsafe { mi_theap_alloc_new(_mi_theap_default(), size) }
}

/// # Safety
/// Any nonnull C++ new-handler returned during a synchronous allocation retry must remain live, use
/// the declared ABI, and not unwind across this Rust/C ABI boundary. A nonnull result is
/// allocator-owned and may be released through this allocator.
pub unsafe extern "C" fn mi_new_nothrow(size: usize) -> *mut c_void {
    let p = mi_malloc(size);
    if mi_unlikely(p.is_null()) {
        // SAFETY: the caller supplies the default-heap allocation epoch and guarantees any
        // runtime-provided handler is live, ABI-compatible, and non-unwinding for this retry.
        unsafe { mi_try_new(size, true) }
    } else {
        p
    }
}

/// # Safety
/// `alignment` must be valid for the aligned allocation API. Returned memory must be released
/// through this allocator. Any nonnull C++ new-handler returned during a retry must remain live,
/// use the declared ABI, and not unwind across this Rust/C ABI boundary.
pub unsafe extern "C" fn mi_new_aligned(size: usize, alignment: usize) -> *mut c_void {
    let Some(alignment) = alignment_or_report(size, alignment) else {
        return ptr::null_mut();
    };
    // SAFETY: validation produced the typed alignment; the caller supplies the default-heap
    // allocation epoch and handler liveness/ABI/non-unwind guarantee for any synchronous retry.
    unsafe { mi_new_aligned_typed(crate::core_types::RequestedSize::new(size), alignment) }
}

/// # Safety
/// The allocator's default heap must be available for current-thread allocation. Any nonnull C++
/// new-handler returned during a retry must remain synchronously callable with the declared ABI and
/// must not unwind across this Rust/C ABI boundary.
unsafe fn mi_new_aligned_typed(
    size: crate::core_types::RequestedSize,
    alignment: crate::core_types::Alignment,
) -> *mut c_void {
    unsafe {
        let mut p: *mut c_void;
        loop {
            p = mi_malloc_aligned(size.get(), alignment.get());
            // SAFETY: the caller guarantees each runtime-provided handler is live, ABI-compatible,
            // and non-unwinding for this synchronous retry.
            if !p.is_null() || !mi_try_new_handler(false) {
                return p;
            }
        }
    }
}

/// # Safety
/// `alignment` must be valid for the aligned allocation API. Returned memory must be released
/// through this allocator. Any nonnull C++ new-handler returned during a retry must remain live,
/// use the declared ABI, and not unwind across this Rust/C ABI boundary.
pub unsafe extern "C" fn mi_new_aligned_nothrow(size: usize, alignment: usize) -> *mut c_void {
    let Some(alignment) = alignment_or_report(size, alignment) else {
        return ptr::null_mut();
    };
    // SAFETY: validation produced the typed alignment; the caller supplies the default-heap
    // allocation epoch and handler liveness/ABI/non-unwind guarantee for any synchronous retry.
    unsafe { mi_new_aligned_nothrow_typed(crate::core_types::RequestedSize::new(size), alignment) }
}

/// # Safety
/// The allocator's default heap must be available for current-thread allocation. Any nonnull C++
/// new-handler returned during a retry must remain synchronously callable with the declared ABI and
/// must not unwind across this Rust/C ABI boundary.
unsafe fn mi_new_aligned_nothrow_typed(
    size: crate::core_types::RequestedSize,
    alignment: crate::core_types::Alignment,
) -> *mut c_void {
    unsafe {
        let mut p: *mut c_void;
        loop {
            p = mi_malloc_aligned(size.get(), alignment.get());
            // SAFETY: the caller guarantees each runtime-provided handler is live, ABI-compatible,
            // and non-unwinding for this synchronous retry.
            if !p.is_null() || !mi_try_new_handler(true) {
                return p;
            }
        }
    }
}
