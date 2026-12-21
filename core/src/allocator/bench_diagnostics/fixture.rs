//! RAII fixture driving page-batch slow-path microbenchmarks.

use core::marker::PhantomData;
use core::mem;
use core::ptr;

use crate::allocator::alloc::zalloc;
use crate::allocator::block::Block;
use crate::allocator::block::{
    AvailableFreeList, BlockPtr, LocalFreeList, PageKeys, ThreadFreeWord,
};
use crate::allocator::free::free;
use crate::allocator::init::thread_id;
use crate::allocator::page::Page;
use crate::allocator::page::{
    LocalPage, PageOwnerId, PagePtr, RemoteFreeBatch, detach_local_free_batch,
};
use crate::allocator::scalar::{ReservedBlockCount, UsedBlockCount};
use crate::pal::Pal;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PageBatchKind {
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
struct RawAlloc<T, P: Pal> {
    ptr: ptr::NonNull<T>,
    _pal: PhantomData<fn() -> P>,
}

impl<T, P: Pal> RawAlloc<T, P> {
    unsafe fn zalloc_array(count: usize) -> Option<Self> {
        let p = zalloc::<P>(count * mem::size_of::<T>()).cast::<T>();
        ptr::NonNull::new(p).map(|ptr| Self {
            ptr,
            _pal: PhantomData,
        })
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

impl<T, P: Pal> Drop for RawAlloc<T, P> {
    fn drop(&mut self) {
        unsafe { free::<P>(self.ptr.as_ptr().cast()) };
    }
}

pub struct PageBatchBenchFixture<P: Pal> {
    page_storage: RawAlloc<Page, P>,
    blocks: RawAlloc<Block, P>,
    len: usize,
    destination_len: usize,
    kind: PageBatchKind,
}

impl<P: Pal> PageBatchBenchFixture<P> {
    /// Allocates and initializes a page-batch benchmark fixture.
    ///
    /// # Safety
    /// Must be called on a thread with an active allocator context; the returned
    /// pointer must be destroyed via `drop_in_place` and `free`.
    pub unsafe fn allocate(kind: u8, len: usize, destination_len: usize) -> *mut Self {
        let Some(kind) = PageBatchKind::from_raw(kind) else {
            return ptr::null_mut();
        };
        if len == 0 || len > PAGE_BATCH_MAX_LEN || destination_len > PAGE_BATCH_MAX_DESTINATION {
            return ptr::null_mut();
        }
        let tid = thread_id::<P>();
        let block_count = len + destination_len;
        // Partial failures automatically unwind and release earlier allocations via `RawAlloc::drop`.
        let Some(page_storage) = (unsafe { RawAlloc::<Page, P>::zalloc_array(1) }) else {
            return ptr::null_mut();
        };
        let Some(blocks) = (unsafe { RawAlloc::<Block, P>::zalloc_array(block_count) }) else {
            return ptr::null_mut();
        };
        let Some(fixture_storage) = (unsafe { RawAlloc::<Self, P>::zalloc_array(1) }) else {
            return ptr::null_mut();
        };
        unsafe {
            let page = PagePtr::from_non_null(page_storage.ptr);
            page.as_held().set_capacity_raw(block_count as u16);
            page.set_reserved(ReservedBlockCount::new(block_count as u16));
            page.set_block_size_raw(mem::size_of::<Block>());
            page.set_start_raw(blocks.as_ptr().cast());
            page.set_keys(PageKeys::disabled());
            page.thread_id_cell().store_owner(PageOwnerId::Thread(tid));
            page.thread_free_cell()
                .store_relaxed(ThreadFreeWord::owned_empty());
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

    fn page(&self) -> PagePtr {
        PagePtr::from_non_null(self.page_storage.ptr)
    }

    fn block(&self, slot: usize) -> BlockPtr {
        unsafe { BlockPtr::new_unchecked(self.blocks.as_ptr().add(slot)) }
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

    /// Resets the fixture lists for the next benchmark iteration.
    ///
    /// # Safety
    /// Caller must hold exclusive access to this fixture on its creating thread.
    pub unsafe fn prepare(&self) {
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
            page.as_held()
                .set_used(UsedBlockCount::new(if self.kind == PageBatchKind::Remote {
                    self.len as u16
                } else {
                    0
                }));
            if self.kind == PageBatchKind::Remote {
                page.as_held().set_free(AvailableFreeList::empty());
                page.as_held().set_local_free(match destination {
                    Some(head) => LocalFreeList::from_head(head),
                    None => LocalFreeList::empty(),
                });
            } else {
                page.as_held()
                    .set_local_free(LocalFreeList::from_head(self.block(0)));
                page.as_held().set_free(match destination {
                    Some(head) => AvailableFreeList::from_head(head),
                    None => AvailableFreeList::empty(),
                });
            }
        }
    }

    /// Executes one prepared page-batch transition.
    ///
    /// # Safety
    /// Caller must have prepared this fixture and hold exclusive access on its
    /// creating thread.
    pub unsafe fn run(&self) -> bool {
        let page = self.page();
        if self.kind == PageBatchKind::Force {
            unsafe { LocalPage::new_unchecked(page) }.collect_free_lists::<P>(true);
            return true;
        }
        let owner = unsafe { LocalPage::new_unchecked(page) };
        if self.kind == PageBatchKind::Local {
            let Ok(Some(batch)) = (unsafe { detach_local_free_batch::<P, _>(&owner) }) else {
                return false;
            };
            let available = unsafe { page.as_held().free() };
            let available = unsafe { batch.prepend_to_available(&owner, available) };
            unsafe { page.as_held().set_free(available) };
            true
        } else {
            let Ok(batch) = (unsafe {
                RemoteFreeBatch::from_detached::<P>(
                    page,
                    self.block(0),
                    page.as_held().capacity(),
                    page.as_held().used(),
                )
            }) else {
                return false;
            };
            let local = unsafe { page.as_held().local_free() };
            unsafe { batch.collect_into(&owner, local) };
            true
        }
    }
}
