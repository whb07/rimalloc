//! A test embedder for the no-OS backend, hosted on a POSIX system: thread
//! contexts live in a `pthread` key and pages come from `mmap`.
//!
//! The including module provides `hooks` (the crate's `hooks` module), and
//! forwards a `Platform` implementation to these functions.

// Each including test forwards only the hooks its platform uses.
#![allow(dead_code)]

use core::ffi::c_void;
use core::ptr::{self, NonNull};
use std::sync::OnceLock;

use super::hooks::{self, OsAllocation, ThreadContext};

fn context_key() -> libc::pthread_key_t {
    static KEY: OnceLock<libc::pthread_key_t> = OnceLock::new();
    *KEY.get_or_init(|| {
        let mut key = 0;
        // SAFETY: `key` is writable and the destructor has the required ABI.
        let rc = unsafe { libc::pthread_key_create(&raw mut key, Some(context_destructor)) };
        assert_eq!(rc, 0, "pthread_key_create failed");
        key
    })
}

/// Runs when a thread that has a context exits: the embedder's obligation to
/// call `thread_exit` before the context is freed.
unsafe extern "C" fn context_destructor(context: *mut c_void) {
    // SAFETY: this is the exiting thread. `pthread` cleared the key before
    // calling here, so restore it while the allocator tears the thread down.
    unsafe {
        libc::pthread_setspecific(context_key(), context);
        hooks::thread_exit();
        libc::pthread_setspecific(context_key(), ptr::null());
        libc::free(context);
    }
}

pub fn thread_context() -> NonNull<ThreadContext> {
    let key = context_key();
    // SAFETY: the key is valid; a new context is zeroed, which is its initial
    // state, and aligned as `ThreadContext` requires.
    unsafe {
        let mut context = libc::pthread_getspecific(key);
        if context.is_null() {
            let rc = libc::posix_memalign(
                &raw mut context,
                align_of::<ThreadContext>(),
                size_of::<ThreadContext>(),
            );
            assert_eq!(rc, 0, "out of memory for a thread context");
            context
                .cast::<u8>()
                .write_bytes(0, size_of::<ThreadContext>());
            libc::pthread_setspecific(key, context);
        }
        NonNull::new_unchecked(context.cast())
    }
}

/// `size` bytes of fresh pages aligned to `align`.
pub fn os_alloc(size: usize, align: usize) -> Option<OsAllocation> {
    assert!(
        align >= 4096 && align.is_power_of_two(),
        "os_alloc must receive a power-of-two alignment of at least Platform::PAGE_SIZE (got {align})"
    );
    let page = page_size();
    let align = align.max(page);
    let reserve = size.checked_add(align)?;
    // SAFETY: an anonymous private mapping; the unaligned head and the tail
    // are unmapped again, leaving exactly the aligned range.
    unsafe {
        let base = libc::mmap(
            ptr::null_mut(),
            reserve,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        );
        if base == libc::MAP_FAILED {
            return None;
        }
        let base = base as usize;
        let start = base.next_multiple_of(align);
        let size = size.next_multiple_of(page);
        if start > base {
            libc::munmap(ptr::with_exposed_provenance_mut(base), start - base);
        }
        let end = base + reserve;
        if end > start + size {
            libc::munmap(
                ptr::with_exposed_provenance_mut(start + size),
                end - (start + size),
            );
        }
        Some(OsAllocation {
            ptr: NonNull::new_unchecked(ptr::with_exposed_provenance_mut(start)),
            is_zero: true,
        })
    }
}

pub fn os_free(ptr: NonNull<u8>, size: usize) {
    // SAFETY: the allocator returns a range `os_alloc` produced.
    unsafe { libc::munmap(ptr.as_ptr().cast(), size.next_multiple_of(page_size())) };
}

/// Maps `len` bytes at a hinted slot inside `[base, base + slots * step)`.
pub fn map_in_span(base: usize, step: usize, slots: usize, len: usize) -> NonNull<u8> {
    for slot in 0..slots {
        let hint = base + slot * step;
        // SAFETY: anonymous private mapping at a hinted address without
        // `MAP_FIXED`, so the kernel never replaces an existing mapping.
        let p = unsafe {
            libc::mmap(
                ptr::with_exposed_provenance_mut(hint),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED, "mmap failed");
        if p as usize == hint {
            return NonNull::new(p.cast()).expect("non-null mmap");
        }
        // SAFETY: freeing the mapping just created outside the requested slot.
        unsafe { libc::munmap(p, len) };
    }
    panic!("host could not map memory inside the configured address span");
}

pub fn page_size() -> usize {
    // SAFETY: `sysconf` takes a scalar query identifier.
    unsafe { libc::sysconf(libc::_SC_PAGESIZE) as usize }
}

pub fn clock_ms() -> Option<u64> {
    let mut now = core::mem::MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: `now` is writable storage for one `timespec`.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, now.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: a successful `clock_gettime` initialized `now`.
    let now = unsafe { now.assume_init() };
    Some(now.tv_sec as u64 * 1000 + now.tv_nsec as u64 / 1_000_000)
}

pub fn entropy(buf: &mut [u8]) -> bool {
    // `getentropy` takes at most 256 bytes at a time.
    buf.chunks_mut(256).all(|chunk| {
        // SAFETY: `chunk` is writable for its length.
        unsafe { libc::getentropy(chunk.as_mut_ptr().cast(), chunk.len()) == 0 }
    })
}

pub fn diagnostic(msg: &[u8]) {
    // SAFETY: `msg` is readable for its length.
    unsafe { libc::write(2, msg.as_ptr().cast(), msg.len()) };
}

pub fn abort() -> ! {
    // SAFETY: `abort` has no preconditions.
    unsafe { libc::abort() }
}
