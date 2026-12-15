//! Heap ownership witnesses and thread-heap lifecycle classification.

use super::page_states::ThreadHeapLocal;
use super::ptr::{HeapPtr, ThreadHeapPtr, TldPtr};

#[cfg(any(test, mi_os_process))]
#[repr(transparent)]
#[derive(Clone, Copy)]
pub(crate) struct MainHeap(HeapPtr);

#[cfg(any(test, mi_os_process))]
impl MainHeap {
    /// # Safety
    /// `heap` must point to initialized heap metadata.
    #[inline(always)]
    pub(crate) unsafe fn new(heap: HeapPtr) -> Option<Self> {
        if crate::allocator::init::_mi_is_heap_main(heap.as_ptr()) {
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
        if crate::allocator::init::_mi_is_heap_main(heap.as_ptr()) {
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

        if crate::allocator::init::_mi_is_heap_main(heap.as_ptr()) {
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
        match unsafe { self.state() } {
            ThreadHeapState::Initialized(_) | ThreadHeapState::Main(_) => {}
            ThreadHeapState::Uninitialized | ThreadHeapState::Deleted => return Err(self),
        }

        let theap = self.as_ptr();
        let tld = unsafe { crate::types::ThreadHeap::tld_acquire(theap) };
        if tld.is_null() {
            return Err(self);
        }
        let tld_thread_id = unsafe { (*tld).thread_id };
        if tld_thread_id == 0 || tld_thread_id == current.get() {
            Ok(unsafe { ThreadHeapLocal::new_unchecked(self) })
        } else {
            Err(self)
        }
    }

    /// The owning heap of this thread-heap, loaded with acquire ordering.
    ///
    /// # Safety
    /// `self` must point to a valid `ThreadHeap`.
    #[inline]
    pub(crate) unsafe fn heap(self) -> Option<HeapPtr> {
        HeapPtr::new(unsafe { crate::allocator::thread_heap::_mi_theap_heap(self.as_ptr()) })
    }

    /// The thread-local data (`tld`) of this thread-heap, loaded with acquire
    /// ordering so concurrent teardown (`set_tld(None)`) is race-free.
    ///
    /// # Safety
    /// `self` must point to a valid `ThreadHeap`.
    #[inline]
    pub(crate) unsafe fn tld(self) -> Option<TldPtr> {
        TldPtr::new(unsafe { crate::types::ThreadHeap::tld_acquire(self.as_ptr()) })
    }
}

#[cfg(test)]
mod tests;
