//! Heap ownership witnesses and thread-heap lifecycle classification.

use super::page_states::ThreadHeapLocal;
use super::ptr::{HeapPtr, ThreadHeapPtr};

#[cfg(any(test, rimalloc_os_process))]
#[repr(transparent)]
#[derive(Clone, Copy)]
pub(crate) struct MainHeap(HeapPtr);

#[cfg(any(test, rimalloc_os_process))]
impl MainHeap {
    /// # Safety
    /// `heap` must point to initialized heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn new(heap: HeapPtr) -> Option<Self> {
        if crate::allocator::init::is_heap_main(heap) {
            Some(Self(heap))
        } else {
            None
        }
    }

    /// # Safety
    /// `heap` must point to the process main heap.
    #[cfg(test)]
    #[inline(always)]
    pub(crate) unsafe fn new_unchecked(heap: HeapPtr) -> Self {
        Self(heap)
    }

    #[inline(always)]
    pub(crate) fn ptr(self) -> HeapPtr {
        self.0
    }
}

#[repr(transparent)]
pub(crate) struct OwnedHeap(HeapPtr);

impl OwnedHeap {
    /// # Safety
    /// `heap` must point to initialized heap metadata owned by the current
    /// delete or destroy path.
    #[inline(always)]
    pub(crate) unsafe fn new(heap: HeapPtr) -> Option<Self> {
        if crate::allocator::init::is_heap_main(heap) {
            None
        } else {
            Some(Self(heap))
        }
    }

    /// # Safety
    /// `heap` must point to a non-main heap owned by the current deletion or
    /// destruction path.
    #[cfg(test)]
    #[inline(always)]
    pub(crate) unsafe fn new_unchecked(heap: HeapPtr) -> Self {
        Self(heap)
    }

    #[inline(always)]
    pub(crate) fn ptr(&self) -> HeapPtr {
        self.0
    }
}

pub(crate) enum ThreadHeapState {
    Uninitialized,
    Initialized(ThreadHeapPtr),
    Main(ThreadHeapPtr),
    Deleted,
}

impl ThreadHeapPtr {
    /// # Safety
    /// `self` must point to thread-heap metadata allocated by this allocator.
    #[inline]
    pub(crate) unsafe fn state(self) -> ThreadHeapState {
        let Some(heap) = (unsafe { self.heap() }) else {
            if unsafe { self.tld() }.is_none() {
                return ThreadHeapState::Deleted;
            }
            return ThreadHeapState::Uninitialized;
        };

        if crate::allocator::init::is_heap_main(heap) {
            ThreadHeapState::Main(self)
        } else {
            ThreadHeapState::Initialized(self)
        }
    }

    /// If this thread-heap belongs to `current` (i.e. its `tld.thread_id` matches,
    /// or the tld is the main-thread tld with `thread_id == 0`), return it as a
    /// `ThreadHeapLocal` witness; otherwise return `Err(self)`.
    ///
    /// # Safety
    /// `self` must point to a valid `ThreadHeap`, and its TLD must not be
    /// concurrently torn down.
    #[inline]
    pub(crate) unsafe fn try_local(
        self,
        current: crate::types::ThreadId,
    ) -> Result<ThreadHeapLocal, ThreadHeapPtr> {
        if unsafe { self.heap() }.is_none() {
            return Err(self);
        }
        let Some(tld) = (unsafe { self.tld() }) else {
            return Err(self);
        };
        let tld_thread_id = unsafe { (*tld.as_ptr()).thread_id };
        if tld_thread_id == 0 || tld_thread_id == current.get() {
            Ok(unsafe { ThreadHeapLocal::new_unchecked(self) })
        } else {
            Err(self)
        }
    }
}

#[cfg(test)]
mod tests;
