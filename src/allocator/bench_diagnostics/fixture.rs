//! RAII fixture driving page-batch slow-path microbenchmarks.

use core::mem;
use core::ptr;

use crate::allocator::block::Block;
use crate::allocator::page::Page;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PageBatchKind {
    Force,
    Local,
    Remote,
}

impl PageBatchKind {
    fn from_raw(kind: u8) -> Option<Self> {
        match kind {
            0 => Some(Self::Force),
            1 => Some(Self::Local),
            2 => Some(Self::Remote),
            _ => None,
        }
    }
}

const PAGE_BATCH_MAX_LEN: usize = 128;
const PAGE_BATCH_MAX_DESTINATION: usize = 3;

/// RAII wrapper around a zeroed allocator-owned raw allocation.
struct RawAlloc<T> {
    ptr: ptr::NonNull<T>,
}

impl<T> RawAlloc<T> {
    unsafe fn zalloc_array(count: usize) -> Option<Self> {
        let p = crate::allocator::alloc::zalloc(count * mem::size_of::<T>()).cast::<T>();
        ptr::NonNull::new(p).map(|ptr| Self { ptr })
    }

    fn as_ptr(&self) -> *mut T {
        self.ptr.as_ptr()
    }

    fn into_raw(self) -> *mut T {
        let p = self.ptr.as_ptr();
        mem::forget(self);
        p
    }
}

impl<T> Drop for RawAlloc<T> {
    fn drop(&mut self) {
        unsafe { crate::allocator::free::free(self.ptr.as_ptr().cast()) };
    }
}

pub(super) struct PageBatchBenchFixture {
    page_storage: RawAlloc<Page>,
    blocks: RawAlloc<Block>,
    len: usize,
    destination_len: usize,
    kind: PageBatchKind,
}

impl PageBatchBenchFixture {
    pub(super) unsafe fn allocate(kind: u8, len: usize, destination_len: usize) -> *mut Self {
        let Some(kind) = PageBatchKind::from_raw(kind) else {
            return ptr::null_mut();
        };
        if len == 0 || len > PAGE_BATCH_MAX_LEN || destination_len > PAGE_BATCH_MAX_DESTINATION {
            return ptr::null_mut();
        }
        let thread_id = crate::pal::thread_id();
        let block_count = len + destination_len;
        // Partial failures automatically unwind and release earlier allocations via `RawAlloc::drop`.
        let Some(page_storage) = (unsafe { RawAlloc::<Page>::zalloc_array(1) }) else {
            return ptr::null_mut();
        };
        let Some(blocks) = (unsafe { RawAlloc::<Block>::zalloc_array(block_count) }) else {
            return ptr::null_mut();
        };
        let Some(fixture_storage) = (unsafe { RawAlloc::<Self>::zalloc_array(1) }) else {
            return ptr::null_mut();
        };
        unsafe {
            let page_raw = page_storage.as_ptr();
            let page = crate::allocator::page::PagePtr::from_non_null(page_storage.ptr);
            (*page_raw).capacity = block_count as u16;
            (*page_raw).reserved = block_count as u16;
            (*page_raw).block_size = mem::size_of::<Block>();
            (*page_raw).start = blocks.as_ptr().cast();
            page.set_keys(crate::allocator::block::PageKeys::disabled());
            page.thread_id_cell()
                .store_owner(crate::allocator::page::PageOwnerId::Thread(thread_id));
            page.thread_free_cell()
                .store_relaxed(crate::allocator::block::ThreadFreeWord::owned_empty());
            ptr::write(
                fixture_storage.as_ptr(),
                Self {
                    page_storage,
                    blocks,
                    len,
                    destination_len,
                    kind,
                },
            );
        }
        fixture_storage.into_raw()
    }

    fn page(&self) -> crate::allocator::page::PagePtr {
        crate::allocator::page::PagePtr::from_non_null(self.page_storage.ptr)
    }

    fn block(&self, slot: usize) -> crate::allocator::block::BlockPtr {
        unsafe { crate::allocator::block::BlockPtr::new_unchecked(self.blocks.as_ptr().add(slot)) }
    }

    unsafe fn link_range(&self, start: usize, len: usize) {
        if len == 0 {
            return;
        }
        let page = self.page();
        for slot in start + 1..start + len {
            unsafe { self.block(slot - 1).set_next(page, Some(self.block(slot))) };
        }
        unsafe { self.block(start + len - 1).set_next(page, None) };
    }

    pub(super) unsafe fn prepare(&self) {
        unsafe {
            self.link_range(0, self.len);
            self.link_range(self.len, self.destination_len);
        }
        let destination = if self.destination_len == 0 {
            None
        } else {
            Some(self.block(self.len))
        };
        let page = self.page();
        unsafe {
            page.set_used(crate::allocator::scalar::UsedBlockCount::new(
                if self.kind == PageBatchKind::Remote {
                    self.len as u16
                } else {
                    0
                },
            ));
            if self.kind == PageBatchKind::Remote {
                page.set_free(crate::allocator::block::AvailableFreeList::empty());
                page.set_local_free(match destination {
                    Some(head) => crate::allocator::block::LocalFreeList::from_head(head),
                    None => crate::allocator::block::LocalFreeList::empty(),
                });
            } else {
                page.set_local_free(crate::allocator::block::LocalFreeList::from_head(
                    self.block(0),
                ));
                page.set_free(match destination {
                    Some(head) => crate::allocator::block::AvailableFreeList::from_head(head),
                    None => crate::allocator::block::AvailableFreeList::empty(),
                });
            }
        }
    }

    pub(super) unsafe fn run(&self) -> bool {
        let page = self.page();
        if self.kind == PageBatchKind::Force {
            unsafe { crate::allocator::page::page_collect_free_lists(page, true) };
            return true;
        }
        let owner = unsafe { crate::allocator::page::LocalPage::new_unchecked(page) };
        if self.kind == PageBatchKind::Local {
            let Ok(Some(batch)) =
                (unsafe { crate::allocator::page::detach_local_free_batch(&owner) })
            else {
                return false;
            };
            let available = unsafe { page.free() };
            let available = unsafe { batch.prepend_to_available(&owner, available) };
            unsafe { page.set_free(available) };
            true
        } else {
            let Ok(batch) = (unsafe {
                crate::allocator::page::RemoteFreeBatch::from_detached(
                    page,
                    self.block(0),
                    page.capacity(),
                    page.used(),
                )
            }) else {
                return false;
            };
            let local = unsafe { page.local_free() };
            unsafe { batch.collect_into(&owner, local) };
            true
        }
    }
}
