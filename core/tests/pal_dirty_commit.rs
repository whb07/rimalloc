//! A platform that reserves address space and commits recycled frames: `commit`
//! hands out dirty memory, says so, and must not be called on a page that is
//! already committed, as that would replace its contents.

#![cfg(all(unix, not(miri)))]

use core::alloc::Layout;
use core::ffi::c_void;
use core::ptr::NonNull;
use std::collections::HashSet;
use std::sync::Mutex;

use rimalloc_core::conformance::check_memory;
use rimalloc_core::{
    Allocator, CommitMode, CommitOutcome, Config, DecommitOutcome, MemConfig, Memory, MemorySource,
    OsAlloc, OsAllocRequest, OsError, PageAccess,
};

#[path = "support/pal_embedder.rs"]
mod embedder;

/// The largest page size, above the page map's commit chunk on x86-64.
const PAGE: usize = 64 * 1024;

static COMMITTED: Mutex<Option<HashSet<usize>>> = Mutex::new(None);

fn pages(start: NonNull<u8>, size: usize) -> impl Iterator<Item = usize> {
    let start = start.addr().get();
    assert!(start.is_multiple_of(PAGE) && size.is_multiple_of(PAGE));
    (start..start + size).step_by(PAGE)
}

/// Fills newly committed pages with garbage.
fn hand_out(start: NonNull<u8>, size: usize) {
    let mut committed = COMMITTED.lock().unwrap();
    let committed = committed.get_or_insert_default();
    for page in pages(start, size) {
        assert!(
            committed.insert(page),
            "a committed page is committed again"
        );
    }
    // SAFETY: the range is mapped and not in use yet.
    unsafe { start.as_ptr().write_bytes(0xAA, size) };
}

fn take_back(start: NonNull<u8>, size: usize) {
    let mut committed = COMMITTED.lock().unwrap();
    let committed = committed.get_or_insert_default();
    for page in pages(start, size) {
        committed.remove(&page);
    }
}

fn set_access(start: NonNull<u8>, size: usize, access: PageAccess) -> Result<(), OsError> {
    let prot = match access {
        PageAccess::NoAccess => libc::PROT_NONE,
        PageAccess::ReadWrite => libc::PROT_READ | libc::PROT_WRITE,
    };
    // SAFETY: the range is mapped by `embedder::os_alloc`.
    match unsafe { libc::mprotect(start.as_ptr().cast::<c_void>(), size, prot) } {
        0 => Ok(()),
        _ => Err(OsError::ENOMEM),
    }
}

struct DirtyMemory;

// SAFETY: every range is a private mapping, inaccessible until committed; the
// zero reports are truthful.
unsafe impl Memory for DirtyMemory {
    const SOURCE: MemorySource = MemorySource::Reservable;
    const FOREIGN_POINTERS: bool = true;
    const ADDRESS_BASE: bool = false;

    fn mem_config() -> MemConfig {
        MemConfig::new(PAGE, PAGE, MemConfig::DEFAULT.virtual_address_bits())
            .with_can_decommit(true)
    }

    unsafe fn alloc(req: OsAllocRequest) -> Result<OsAlloc, OsError> {
        let size = req.size.get();
        let align = req.try_alignment.get().max(PAGE);
        let ptr = embedder::os_alloc(size, align).ok_or(OsError::ENOMEM)?;
        match req.commit {
            CommitMode::Commit => hand_out(ptr, size),
            CommitMode::ReserveOnly => set_access(ptr, size, PageAccess::NoAccess)?,
        }
        Ok(OsAlloc {
            ptr,
            is_large: false,
            is_zero: false,
        })
    }

    unsafe fn free(addr: NonNull<u8>, size: usize) -> Result<(), OsError> {
        take_back(addr, size);
        embedder::os_free(addr, size);
        Ok(())
    }

    unsafe fn commit(start: NonNull<u8>, size: usize) -> Result<CommitOutcome, OsError> {
        set_access(start, size, PageAccess::ReadWrite)?;
        hand_out(start, size);
        Ok(CommitOutcome { is_zero: false })
    }

    unsafe fn decommit(start: NonNull<u8>, size: usize) -> Result<DecommitOutcome, OsError> {
        take_back(start, size);
        set_access(start, size, PageAccess::NoAccess)?;
        Ok(DecommitOutcome {
            needs_recommit: true,
        })
    }

    unsafe fn reset(_start: NonNull<u8>, _size: usize) -> Result<(), OsError> {
        Ok(())
    }

    unsafe fn protect(start: NonNull<u8>, size: usize, access: PageAccess) -> Result<(), OsError> {
        set_access(start, size, access)
    }
}

type DirtyPal = embedder::PosixPal<DirtyMemory>;

static ALLOC: Allocator<DirtyPal> = Allocator::new();

#[test]
fn dirty_commits_never_show_through() {
    check_memory::<DirtyMemory>().expect("conformance");
    for round in 0..3u8 {
        let mut blocks = Vec::new();
        for i in 0..4000usize {
            let layout = Layout::from_size_align(1 + (i * 7919) % 60_000, 16).unwrap();
            let zeroed = i % 2 == 0;
            let block = if zeroed {
                ALLOC.allocate_zeroed(layout)
            } else {
                ALLOC.allocate(layout)
            };
            let block: NonNull<u8> = block.expect("host memory").cast();
            // SAFETY: the block is live and `layout.size()` bytes long.
            let bytes = unsafe { core::slice::from_raw_parts_mut(block.as_ptr(), layout.size()) };
            assert!(
                !zeroed || embedder::bytes_all_eq(bytes, 0),
                "dirty zeroed block"
            );
            let tag = round ^ i as u8;
            bytes.fill(tag);
            blocks.push((block, layout, tag));
        }
        for (block, layout, tag) in blocks {
            // SAFETY: the block is live, `layout.size()` bytes, and freed once.
            unsafe {
                let bytes = core::slice::from_raw_parts(block.as_ptr(), layout.size());
                assert!(
                    embedder::bytes_all_eq(bytes, tag),
                    "a block was overwritten"
                );
                ALLOC.deallocate(block, layout);
            }
        }
    }
}

/// Arenas are committed up front for explicit large pages. This platform has
/// none (its `large_page_size` is zero), so allowing them changes nothing.
#[test]
fn allowing_large_pages_the_platform_lacks_commits_nothing_up_front() {
    assert!(!Config::<DirtyPal>::eager_commit());
    Config::<DirtyPal>::set_allow_large_os_pages(true);
    assert!(!Config::<DirtyPal>::eager_commit());
}
