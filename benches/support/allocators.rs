#[cfg(feature = "compare")]
use std::alloc::System;
use std::alloc::{GlobalAlloc, Layout};

pub struct RawMiMalloc;

pub static PUBLIC_MIMALLOC: rimalloc::Rimalloc = rimalloc::Rimalloc;
pub static RAW_MIMALLOC: RawMiMalloc = RawMiMalloc;
#[cfg(feature = "compare")]
pub static SYSTEM_ALLOCATOR: System = System;

unsafe impl GlobalAlloc for RawMiMalloc {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe {
            if rimalloc::__bench::satisfies_alignment(layout.size(), layout.align()) {
                rimalloc::__bench::mi_malloc(layout.size()).cast()
            } else {
                rimalloc::__bench::mi_malloc_aligned(layout.size(), layout.align()).cast()
            }
        }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        unsafe {
            if rimalloc::__bench::satisfies_alignment(layout.size(), layout.align()) {
                rimalloc::__bench::mi_zalloc(layout.size()).cast()
            } else {
                rimalloc::__bench::mi_zalloc_aligned(layout.size(), layout.align()).cast()
            }
        }
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, _layout: Layout) {
        unsafe { rimalloc::__bench::mi_free(ptr.cast()) };
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        unsafe {
            if rimalloc::__bench::satisfies_alignment(new_size, layout.align()) {
                rimalloc::__bench::mi_realloc(ptr.cast(), new_size).cast()
            } else {
                rimalloc::__bench::mi_realloc_aligned(ptr.cast(), new_size, layout.align()).cast()
            }
        }
    }
}
