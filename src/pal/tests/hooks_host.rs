//! The platform the crate's own unit tests run on when the no-OS backend is
//! forced on a host with `--cfg mi_pal="hooks"` (PAL_SPEC.md gate G10): a page
//! allocator over `mmap`, with the default address span.

use core::ptr::NonNull;

use crate::hooks;

#[path = "../../../tests/support/hooks_embedder.rs"]
mod embedder;

struct Host;

// SAFETY: the embedder gives each thread its own zeroed context for the
// thread's life, calls `thread_exit` from the context's destructor, and
// returns exclusively owned, zeroed pages.
unsafe impl hooks::Platform for Host {
    fn thread_context() -> NonNull<hooks::ThreadContext> {
        embedder::thread_context()
    }

    unsafe fn os_alloc(size: usize, align: usize) -> Option<hooks::OsAllocation> {
        embedder::os_alloc(size, align)
    }

    unsafe fn os_free(ptr: NonNull<u8>, size: usize) {
        embedder::os_free(ptr, size);
    }

    fn relax() {
        std::thread::yield_now();
    }

    fn clock_ms() -> Option<u64> {
        embedder::clock_ms()
    }

    fn entropy(buf: &mut [u8]) -> bool {
        embedder::entropy(buf)
    }

    fn diagnostic(msg: &[u8]) {
        embedder::diagnostic(msg);
    }

    fn abort() -> ! {
        embedder::abort()
    }
}

crate::pal::set_platform_in_crate!(Host);
