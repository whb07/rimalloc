//! Minimal mmap-backed bootstrap allocator used on Unix before rimalloc's
//! thread/process state has finished attaching under `interpose`.

#![cfg(target_family = "unix")]

use core::ffi::c_void;
use core::num::NonZeroUsize;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::pal::ActivePal;
use rimalloc_core::{Memory as _, Pal};

const BOOTSTRAP_PAGE_SIZE: usize = 4096;
const BOOTSTRAP_SLOT_COUNT: usize = 256;
const BOOTSTRAP_MAGIC: usize = 0x6d69_626f;

#[repr(C, align(16))]
struct BootstrapHeader {
    magic: usize,
    map_size: usize,
    requested: usize,
    _padding: usize,
}

static BOOTSTRAP_COUNT: AtomicUsize = AtomicUsize::new(0);
static BOOTSTRAP_PTRS: [AtomicUsize; BOOTSTRAP_SLOT_COUNT] =
    [const { AtomicUsize::new(0) }; BOOTSTRAP_SLOT_COUNT];

#[inline]
unsafe fn header_from_user(p: *mut c_void) -> *mut BootstrapHeader {
    unsafe { p.cast::<BootstrapHeader>().sub(1) }
}

fn register(p: *mut c_void) -> bool {
    let value = p.addr();
    // Increment before inserting so `BOOTSTRAP_COUNT` is always at least
    // the number of registered slots visible to `contains`/`unregister`.
    BOOTSTRAP_COUNT.fetch_add(1, Ordering::AcqRel);
    for slot in &BOOTSTRAP_PTRS {
        if slot.load(Ordering::Relaxed) == 0
            && slot
                .compare_exchange(0, value, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            return true;
        }
    }
    BOOTSTRAP_COUNT.fetch_sub(1, Ordering::Release);
    false
}

/// Whether any bootstrap block may be live, for `free` to check inline.
///
/// `Relaxed` suffices: a block's registration happens before the `malloc`
/// that returns it, and a program frees a block only after that `malloc`
/// (on another thread, after synchronizing with it), so this load sees the
/// registration or a later count. Each live block holds the count above 0
/// until its own `unregister`.
#[inline(always)]
pub(super) fn any_live() -> bool {
    BOOTSTRAP_COUNT.load(Ordering::Relaxed) != 0
}

pub(super) fn contains(p: *const c_void) -> bool {
    if p.is_null() || BOOTSTRAP_COUNT.load(Ordering::Acquire) == 0 {
        return false;
    }
    let value = p.addr();
    BOOTSTRAP_PTRS
        .iter()
        .any(|slot| slot.load(Ordering::Acquire) == value)
}

fn unregister(p: *mut c_void) -> bool {
    if p.is_null() || BOOTSTRAP_COUNT.load(Ordering::Acquire) == 0 {
        return false;
    }
    let value = p.addr();
    for slot in &BOOTSTRAP_PTRS {
        if slot.load(Ordering::Relaxed) == value
            && slot
                .compare_exchange(value, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            BOOTSTRAP_COUNT.fetch_sub(1, Ordering::Release);
            return true;
        }
    }
    false
}

pub(super) unsafe fn malloc(size: usize) -> *mut c_void {
    unsafe {
        let requested = size.max(1);
        let Some(size) = requested
            .checked_add(core::mem::size_of::<BootstrapHeader>())
            .and_then(|total| total.checked_next_multiple_of(BOOTSTRAP_PAGE_SIZE))
            .and_then(NonZeroUsize::new)
        else {
            crate::pal::set_errno(crate::pal::ENOMEM);
            return ptr::null_mut();
        };
        let map_size = size.get();
        let request = rimalloc_core::OsAllocRequest {
            size,
            try_alignment: NonZeroUsize::MIN,
            commit: rimalloc_core::CommitMode::Commit,
            hint: None,
            overcommit: false,
            large_pages: rimalloc_core::LargePageRequest::default(),
            os_tag: 0,
            numa_node: None,
        };
        let Ok(mapping) = <<ActivePal as Pal>::Memory>::alloc(request) else {
            return ptr::null_mut();
        };
        let base = mapping.ptr;

        let header = base.as_ptr().cast::<BootstrapHeader>();
        header.write(BootstrapHeader {
            magic: BOOTSTRAP_MAGIC,
            map_size,
            requested,
            _padding: 0,
        });
        let user = header.add(1).cast::<c_void>();
        if register(user) {
            user
        } else {
            let _ = <<ActivePal as Pal>::Memory>::free(base, map_size);
            ptr::null_mut()
        }
    }
}

#[cfg(rimalloc_export_libc_aliases)]
pub(super) unsafe fn calloc(count: usize, size: usize) -> *mut c_void {
    let Some(total) = count.checked_mul(size) else {
        crate::pal::set_errno(crate::pal::ENOMEM);
        return ptr::null_mut();
    };
    unsafe { malloc(total) }
}

pub(super) unsafe fn usable_size(p: *const c_void) -> Option<usize> {
    if !contains(p) {
        return None;
    }
    unsafe {
        let header = header_from_user(p.cast_mut());
        Some(if (*header).magic == BOOTSTRAP_MAGIC {
            (*header).requested
        } else {
            0
        })
    }
}

pub(super) unsafe fn free(p: *mut c_void) -> bool {
    if p.is_null() {
        return false;
    }
    if !unregister(p) {
        return false;
    }
    unsafe {
        let header = header_from_user(p);
        if (*header).magic != BOOTSTRAP_MAGIC {
            return true;
        }
        (*header).magic = 0;
        let map_size = (*header).map_size;
        if let Some(base) = NonNull::new(header.cast::<u8>()) {
            let _ = <<ActivePal as Pal>::Memory>::free(base, map_size);
        }
        true
    }
}

/// Frees `p` if it is a bootstrap block; otherwise it is the allocator's.
///
/// The page map is asked first: a block it knows is the allocator's, and
/// bootstrap blocks are mappings of their own. A process that keeps a
/// bootstrap block for good then pays a page-map lookup per `free`, not a
/// scan of the bootstrap table.
pub(super) unsafe fn free_if_bootstrap(p: *mut c_void) -> bool {
    unsafe {
        rimalloc_core::__raw::page_map::lookup_registered::<ActivePal, _>(p).is_none() && free(p)
    }
}

// Serialize tests that intentionally probe freed bootstrap addresses after
// `munmap`, preventing concurrent `mmap` reuse in sibling tests.
#[cfg(test)]
pub(super) static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_bootstrap_tracks_and_releases_allocations() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            let p = malloc(17);
            assert!(!p.is_null());
            assert!(contains(p));
            assert_eq!(usable_size(p), Some(17));
            p.cast::<u8>().write(0xa5);
            assert!(free(p));
            assert!(!contains(p));
            assert!(!free(p));
        }
    }
}
