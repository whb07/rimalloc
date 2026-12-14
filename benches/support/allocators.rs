#[cfg(feature = "compare")]
use std::alloc::System;
use std::alloc::{GlobalAlloc, Layout};

pub struct PublicMiMalloc;
pub struct RawMiMalloc;
#[cfg(feature = "compare")]
pub struct SystemAllocator;

pub static PUBLIC_MIMALLOC: PublicMiMalloc = PublicMiMalloc;
pub static RAW_MIMALLOC: RawMiMalloc = RawMiMalloc;
#[cfg(feature = "compare")]
pub static SYSTEM_ALLOCATOR: SystemAllocator = SystemAllocator;

unsafe impl GlobalAlloc for PublicMiMalloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe { rimalloc::Rimalloc.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        unsafe { rimalloc::Rimalloc.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { rimalloc::Rimalloc.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        unsafe { rimalloc::Rimalloc.realloc(ptr, layout, new_size) }
    }
}

unsafe impl GlobalAlloc for RawMiMalloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe { rimalloc::Rimalloc.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        unsafe { rimalloc::Rimalloc.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { rimalloc::Rimalloc.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        unsafe { rimalloc::Rimalloc.realloc(ptr, layout, new_size) }
    }
}

#[cfg(feature = "compare")]
unsafe impl GlobalAlloc for SystemAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}
