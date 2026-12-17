#[cfg(feature = "bench-diagnostics")]
use crate::allocator::bench_diagnostics;
use crate::allocator::block::block_next;
use crate::allocator::block::{DetachedRemoteList, LocalFreeList, PublishedRemoteHead};
use crate::allocator::model_trace::model_event;
use crate::allocator::options::error_message;
use crate::allocator::page::detach_local_free_batch;
use crate::allocator::page::{
    BatchValidationError, FullPage, LocalPage, OwnedAbandonedPage, PageFreeListOwner, PagePtr,
};
use crate::allocator::scalar::DiagnosticError;
use crate::internal::alloc_debug_assert;

#[cfg(test)]
use crate::allocator::block::Block;
#[cfg(test)]
use crate::allocator::block::BlockPtr;
#[cfg(test)]
use core::ptr;

#[inline]
fn report_list_corruption(list_name: &str, error: BatchValidationError) {
    match error {
        BatchValidationError::ExceedsUsed { .. } => {
            error_message(
                DiagnosticError::Corruption,
                format_args!("corrupted meta-data in {list_name}\n"),
            );
        }
        _ => {
            error_message(
                DiagnosticError::Corruption,
                format_args!("corrupted {list_name}\n"),
            );
        }
    }
}

/// A chain that fails validation is reported as corruption (fatal in debug
/// and secure builds) and left uncollected.
///
/// # Safety
/// `detached` must be a uniquely detached chain for `page`.
#[inline]
pub(super) unsafe fn collect_remote_for_page<O: PageFreeListOwner>(
    page: &O,
    detached: DetachedRemoteList,
    local: LocalFreeList,
) {
    match unsafe { detached.into_batch(page) } {
        Ok(None) => {}
        Ok(Some(batch)) => unsafe { batch.collect_into(page, local) },
        Err(error) => report_list_corruption("thread-free list", error),
    }
}

#[inline]
unsafe fn collect_page_free_lists<O: PageFreeListOwner>(owner: &O, force: bool) {
    let page_ptr = owner.page();
    let remote = unsafe { page_ptr.thread_free_cell().detach_head() };
    if !remote.is_empty() {
        #[cfg(rimalloc_model_trace)]
        let collect = crate::allocator::model_trace::CollectStamp::new(page_ptr);
        let local = unsafe { page_ptr.as_held().local_free() };
        unsafe { owner.collect_remote(remote, local) };
        #[cfg(rimalloc_model_trace)]
        collect.finish();
    }

    let local = unsafe { page_ptr.as_held().local_free() };
    if !local.is_empty() {
        let available = unsafe { page_ptr.as_held().free() };
        if available.is_empty() {
            unsafe { owner.transfer_local_to_available(local) };
            #[cfg(feature = "bench-diagnostics")]
            bench_diagnostics::page_free_collect_moved_to_free(false);
        } else if force {
            match unsafe { detach_local_free_batch(owner) } {
                Ok(Some(batch)) => {
                    let new_available = unsafe { batch.prepend_to_available(owner, available) };
                    // SAFETY: the splice result is now the owner's unique
                    // recycled available-list head.
                    unsafe { owner.publish_recycled_available(new_available) };
                    model_event!(MoveLocal, page_ptr.as_ptr().addr());
                    #[cfg(feature = "bench-diagnostics")]
                    bench_diagnostics::page_free_collect_moved_to_free(true);
                }
                Ok(None) => {}
                Err(error) => {
                    report_list_corruption("local free list", error);
                }
            }
        } else {
            #[cfg(feature = "bench-diagnostics")]
            bench_diagnostics::page_free_collect_noop_local_blocked();
        }
    } else {
        #[cfg(feature = "bench-diagnostics")]
        bench_diagnostics::page_free_collect_local_empty();
    }

    alloc_debug_assert!(!force || unsafe { page_ptr.as_held().local_free() }.is_empty());
}

impl<'h> LocalPage<'h> {
    /// Collect free lists for a page owned by the current thread heap
    /// (`Model/Page.lean`: `collectFrom`, then `moveLocal`).
    #[inline]
    pub(crate) fn collect_free_lists(&self, force: bool) {
        #[cfg(feature = "bench-diagnostics")]
        bench_diagnostics::page_free_collect_local_call(force);
        // SAFETY: the capability holds its page for the current thread, so
        // this thread is its only collector.
        unsafe { collect_page_free_lists(self, force) };
    }
}

impl<'h> FullPage<'h> {
    /// Collect free lists for this full page of the current thread heap.
    #[inline]
    pub(crate) fn collect_free_lists(&self, force: bool) {
        // SAFETY: a full page is held by the current thread's heap.
        unsafe { LocalPage::new_unchecked(self.page()) }.collect_free_lists(force);
    }
}

impl PagePtr {
    /// # Safety
    /// `self` must point to page metadata owned by the current thread heap. Owned
    /// abandoned pages must use `OwnedAbandonedPage::collect_free_lists` instead.
    #[inline(never)]
    pub(crate) unsafe fn collect_free_lists(self, force: bool) {
        unsafe {
            let local_page = LocalPage::new_unchecked(self);
            local_page.collect_free_lists(force);
        }
    }
}

impl<S> OwnedAbandonedPage<S> {
    /// Collect free lists for a page whose abandoned ownership bit is claimed.
    #[inline]
    pub(crate) fn collect_free_lists(&self, force: bool) {
        #[cfg(feature = "bench-diagnostics")]
        bench_diagnostics::page_free_collect_abandoned_call(force);
        // SAFETY: the claim holds its page, so this thread is its only collector.
        unsafe { collect_page_free_lists(self, force) };
    }

    /// # Safety
    /// `self` must retain the unique claim on a live abandoned page for this
    /// operation. `remote_head` must be the exact non-null head still published in
    /// that page's atomic thread-free word. The page backing, encoded-link keys,
    /// used count, and available/local free-list fields must remain live and
    /// structurally valid; the claimed ownership must exclude another collector,
    /// owner transition, relink, or backing release while remote frees may publish
    /// only through the atomic thread-free protocol. Any diagnostic callback and
    /// opaque argument must remain valid, must not incompatibly reenter page/list
    /// mutation, and must not unwind across its C ABI invocation.
    ///
    /// The operation first detaches and collects only the published head's tail,
    /// leaves the head published, and only then observes `used == 1` to decide
    /// whether to collect the final one-block remote list.
    #[inline]
    pub(crate) unsafe fn collect_remote_tail(&self, remote_head: PublishedRemoteHead) {
        #[cfg(feature = "bench-diagnostics")]
        bench_diagnostics::page_free_collect_partly_call(false);
        let page_ptr = self.held();
        let head = remote_head.head();

        // SAFETY: the claimed abandoned owner and exact published head exclude a
        // competing collector. Detaching severs only the head's tail; the detached
        // chain and all page-local list fields remain exclusively mutable here.
        // List snapshots are intentionally repeated to preserve publication order.
        let remote_head = unsafe {
            let (remote_head, remote_tail) = remote_head.detach_tail(self);
            if let Some(remote_tail) = remote_tail {
                #[cfg(feature = "bench-diagnostics")]
                bench_diagnostics::page_free_collect_partly_detached();
                let local = page_ptr.local_free();
                self.collect_remote(remote_tail, local);
                let local = page_ptr.local_free();
                if !local.is_empty() && page_ptr.free().is_empty() {
                    self.transfer_local_to_available(local);
                }
            }
            remote_head
        };
        model_event!(
            Partly,
            page_ptr.ptr().as_ptr().addr(),
            crate::allocator::model_trace::used(page_ptr.ptr())
        );

        remote_head.leave_published();

        // SAFETY: the page and its claimed ownership remain live after leaving the
        // publication witness. The used-count check intentionally follows that
        // transition; when one block remains, the atomic head and its null link
        // prove the final one-block list before the terminal full collection.
        unsafe {
            if page_ptr.used().get() == 1 {
                alloc_debug_assert!(page_ptr.thread_free_head() == Some(head));
                alloc_debug_assert!(block_next(page_ptr.ptr(), head).is_null());
                #[cfg(feature = "bench-diagnostics")]
                bench_diagnostics::page_free_collect_partly_final_collect();
                self.collect_free_lists(false);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn published_head_detaches_only_its_tail() {
        let mut blocks = [ptr::null_mut::<Block>(); 16];
        unsafe {
            for block in &mut blocks {
                *block = crate::allocator::alloc::malloc(core::mem::size_of::<Block>()).cast();
                assert!(!block.is_null());
            }
            let mut chosen = None;
            'outer: for i in 0..blocks.len() {
                let Some(page) = crate::allocator::page_map::lookup(blocks[i]) else {
                    continue;
                };
                for j in (i + 1)..blocks.len() {
                    if crate::allocator::page_map::lookup(blocks[j]) == Some(page) {
                        chosen = Some((page, blocks[i], blocks[j]));
                        break 'outer;
                    }
                }
            }
            let (page_ptr, head, tail) = chosen.expect("expected two same-page allocations");
            let head_ptr = BlockPtr::new_unchecked(head);
            let tail_ptr = BlockPtr::new_unchecked(tail);
            head_ptr.set_next(page_ptr, Some(tail_ptr));
            tail_ptr.set_next(page_ptr, None);

            let owned = OwnedAbandonedPage::new_unchecked(page_ptr);
            let published = PublishedRemoteHead::from_raw_compat(head_ptr);
            let (published, detached) = published.detach_tail(&owned);
            assert_eq!(published.head(), head_ptr);
            assert!(block_next(page_ptr, head_ptr).is_null());
            assert_eq!(
                detached.expect("tail").head().map(BlockPtr::as_ptr),
                Some(tail_ptr.as_ptr())
            );
            published.leave_published();
            for block in blocks {
                crate::allocator::free::free(block.cast());
            }
        }
    }
}
