//! Low-level internal utilities: synchronization primitives, bitmaps, PRNG,
//! stack-formatted strings, assertions, and alignment math.

pub(crate) mod atomic;
pub(crate) mod bitmap;
pub(crate) mod intrusive;
pub(crate) mod random;
pub(crate) mod stack_str;

use core::mem::size_of;

pub const DEBUG_MODE: bool = cfg!(debug_assertions);
pub const SECURE_MODE: bool = cfg!(feature = "secure");
// Valgrind takes precedence when both tracking features are enabled.
pub const TRACK_VALGRIND: bool = cfg!(feature = "track-valgrind");
pub const TRACK_ASAN: bool = cfg!(all(feature = "track-asan", not(feature = "track-valgrind")));
pub const TRACK_ENABLED: bool = TRACK_VALGRIND || TRACK_ASAN;
// At most one tracking tool is active (checked by the all-features build).
const _: () = assert!(!(TRACK_VALGRIND && TRACK_ASAN));
pub const GUARDED_MODE: bool = cfg!(feature = "guarded");

#[cfg(debug_assertions)]
static DEBUG_FAIL_HANDLER: core::sync::atomic::AtomicPtr<()> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// Latches the platform's debug-assertion report-and-abort callback once during
/// process initialization so pure non-generic core helpers can abort on tripped
/// debug assertions without taking `<P: Pal>`.
#[cfg(debug_assertions)]
pub(crate) fn install_debug_fail_handler(handler: fn(&str, &str, u32) -> !) {
    let _ = DEBUG_FAIL_HANDLER.compare_exchange(
        core::ptr::null_mut(),
        handler as *mut (),
        core::sync::atomic::Ordering::Release,
        core::sync::atomic::Ordering::Relaxed,
    );
}

#[cfg(rimalloc_model_trace)]
static TRACE_THREAD_ID: core::sync::atomic::AtomicPtr<()> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// Latches the platform's thread-ID query once during process initialization so
/// non-generic page and list helpers can stamp trace events without taking
/// `<P: Pal>`.
#[cfg(rimalloc_model_trace)]
pub(crate) fn install_trace_thread_id(query: fn() -> usize) {
    let _ = TRACE_THREAD_ID.compare_exchange(
        core::ptr::null_mut(),
        query as *mut (),
        core::sync::atomic::Ordering::Release,
        core::sync::atomic::Ordering::Relaxed,
    );
}

/// The calling thread's ID for a trace event, or 0 before process initialization.
#[cfg(rimalloc_model_trace)]
pub(crate) fn trace_thread_id() -> usize {
    let ptr = TRACE_THREAD_ID.load(core::sync::atomic::Ordering::Acquire);
    if ptr.is_null() {
        return 0;
    }
    // SAFETY: `install_trace_thread_id` only stores `fn() -> usize`.
    let query: fn() -> usize = unsafe { core::mem::transmute(ptr) };
    query()
}

#[cfg(debug_assertions)]
#[cold]
pub(crate) fn assert_fail_impl(assertion: &str, fname: &str, line: u32) -> ! {
    let ptr = DEBUG_FAIL_HANDLER.load(core::sync::atomic::Ordering::Acquire);
    if !ptr.is_null() {
        // SAFETY: `install_debug_fail_handler` only stores `fn(&str, &str, u32) -> !`.
        let handler: fn(&str, &str, u32) -> ! = unsafe { core::mem::transmute(ptr) };
        handler(assertion, fname, line)
    }
    #[cfg(test)]
    panic!("rimalloc debug assertion failed at {fname}:{line}: {assertion}");
    #[cfg(not(test))]
    crate::pal::trap_abort()
}

#[cfg(not(debug_assertions))]
#[cold]
pub(crate) fn assert_fail_impl(_assertion: &str, _fname: &str, _line: u32) -> ! {
    // Unreachable in release builds: `alloc_debug_assert!` guards every call
    // with `cfg!(debug_assertions)` so LLVM eliminates this branch completely.
    loop {
        core::hint::spin_loop();
    }
}

macro_rules! alloc_debug_assert {
    ($expr:expr $(,)?) => {{
        if cfg!(debug_assertions) && !$expr {
            $crate::internal::assert_fail_impl(stringify!($expr), file!(), line!())
        }
    }};
    ($expr:expr, $msg:literal $(,)?) => {{
        if cfg!(debug_assertions) && !$expr {
            $crate::internal::assert_fail_impl(
                concat!(stringify!($expr), ": ", $msg),
                file!(),
                line!(),
            )
        }
    }};
}
pub(crate) use alloc_debug_assert;

#[inline]
pub(crate) const fn align_up(sz: usize, alignment: usize) -> usize {
    if alignment == 0 {
        sz
    } else if alignment.is_power_of_two() {
        let mask = alignment - 1;
        (sz + mask) & !mask
    } else {
        sz.next_multiple_of(alignment)
    }
}

#[inline]
pub(crate) const fn align_down(sz: usize, alignment: usize) -> usize {
    if alignment == 0 {
        sz
    } else if alignment.is_power_of_two() {
        sz & !(alignment - 1)
    } else {
        (sz / alignment) * alignment
    }
}

/// # Safety
/// `p..p + size` must be valid for reads.
#[inline]
pub(crate) unsafe fn mem_is_zero(p: *const u8, size: usize) -> bool {
    if size == 0 {
        return true;
    }
    let bytes = unsafe { core::slice::from_raw_parts(p, size) };
    // All zero when the first byte is zero and every byte equals the one
    // before it: one `memcmp`, where a byte loop is slow in debug builds and
    // far slower under Miri, which runs this for every fresh page.
    bytes[0] == 0 && bytes[..size - 1] == bytes[1..]
}

#[inline]
pub(crate) const fn words_for_bytes(size: usize) -> usize {
    size.div_ceil(size_of::<usize>())
}

#[cfg(test)]
mod tests {
    use super::mem_is_zero;

    #[test]
    fn mem_is_zero_finds_a_nonzero_byte_anywhere() {
        for len in [1usize, 2, 7, 64, 4097] {
            let mut bytes = vec![0u8; len];
            // SAFETY: each call reads the `len` bytes of `bytes`.
            unsafe {
                assert!(mem_is_zero(bytes.as_ptr(), 0));
                assert!(mem_is_zero(bytes.as_ptr(), len));
                for at in [0, len / 2, len - 1] {
                    bytes[at] = 1;
                    assert!(!mem_is_zero(bytes.as_ptr(), len), "len {len}, byte {at}");
                    bytes[at] = 0;
                }
            }
        }
    }
}
