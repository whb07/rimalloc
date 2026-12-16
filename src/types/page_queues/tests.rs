use super::*;
use crate::types::{
    BIN_FULL, Page, PageFlags, PageOwnerId, PageQueue, PageThreadId, ThreadHeap, ThreadId,
};
use core::{mem::MaybeUninit, ptr};

fn fixture_page_thread_id(flags: PageFlags) -> usize {
    let owner = ThreadId::new(0x1000).expect("valid fixture thread id");
    PageThreadId::from_parts(PageOwnerId::Thread(owner), flags).raw()
}

fn with_queue(kind: PageQueueKind, f: impl FnOnce(PageQueuePtr)) {
    let mut queue = PageQueue {
        first: ptr::null_mut(),
        last: ptr::null_mut(),
        count: 0,
        kind,
    };
    unsafe {
        f(PageQueuePtr::new_unchecked(ptr::addr_of_mut!(queue)));
    }
}

fn with_page_in_queue(
    queue_kind: PageQueueKind,
    page_block_size: usize,
    linked: bool,
    f: impl FnOnce(PagePtr, PageQueuePtr),
) {
    let mut page = MaybeUninit::<Page>::zeroed();
    let page_raw = page.as_mut_ptr();
    let mut queue = PageQueue {
        first: if linked { page_raw } else { ptr::null_mut() },
        last: if linked { page_raw } else { ptr::null_mut() },
        count: usize::from(linked),
        kind: queue_kind,
    };
    let queue_raw = ptr::addr_of_mut!(queue);
    unsafe {
        (*page_raw).block_size = page_block_size;
        Page::thread_id_cell(page_raw)
            .store_raw(fixture_page_thread_id(PageFlags::new(0).unwrap()));
        f(
            PagePtr::new_unchecked(page_raw),
            PageQueuePtr::new_unchecked(queue_raw),
        );
    }
}

#[test]
fn normal_queue_constructor_accepts_initialized_non_special_queues() {
    with_queue(PageQueueKind::normal(64).unwrap(), |queue| {
        let normal = unsafe { NormalPageQueue::new(queue) }
            .expect("ordinary block-size queue should be normal");
        assert_eq!(normal.ptr().as_ptr(), queue.as_ptr());
        assert!(unsafe { HugePageQueue::new(queue) }.is_none());
        assert!(unsafe { FullPageQueue::new(queue) }.is_none());
    });
}

#[test]
fn special_queue_constructors_accept_only_matching_queue_kinds() {
    with_queue(PageQueueKind::Huge, |queue| {
        assert!(unsafe { NormalPageQueue::new(queue) }.is_none());
        assert!(unsafe { NormalPageQueue::new_non_full(queue) }.is_some());
        let huge = unsafe { HugePageQueue::new(queue) }.expect("huge queue should be huge");
        assert_eq!(huge.ptr().as_ptr(), queue.as_ptr());
        assert!(unsafe { FullPageQueue::new(queue) }.is_none());
    });

    with_queue(PageQueueKind::Full, |queue| {
        assert!(unsafe { NormalPageQueue::new(queue) }.is_none());
        assert!(unsafe { NormalPageQueue::new_non_full(queue) }.is_none());
        assert!(unsafe { HugePageQueue::new(queue) }.is_none());
        let full = unsafe { FullPageQueue::new(queue) }.expect("full queue should be full");
        assert_eq!(full.ptr().as_ptr(), queue.as_ptr());
    });
}

#[test]
fn page_queue_kind_normal_rejects_zero_and_oversized_block_sizes() {
    assert!(PageQueueKind::normal(0).is_none());
    assert!(PageQueueKind::normal(u32::MAX as usize + 1).is_none());
    assert!(PageQueueKind::normal(crate::types::LARGE_MAX_OBJ_SIZE).is_some());
    with_queue(
        PageQueueKind::normal(crate::types::LARGE_MAX_OBJ_SIZE + 8).unwrap(),
        |queue| {
            assert!(unsafe { NormalPageQueue::new(queue) }.is_none());
        },
    );
}

#[test]
fn queued_normal_page_requires_page_linked_in_normal_queue() {
    let normal64 = PageQueueKind::normal(64).unwrap();
    with_page_in_queue(normal64, 64, true, |page, queue| {
        let active = unsafe { crate::types::ActivePage::new_unchecked(page) };
        let normal = unsafe { NormalPageQueue::new(queue) }.expect("normal queue");
        let queued =
            unsafe { QueuedPage::<NormalQueue>::try_queue(active, normal) }.expect("linked page");
        assert_eq!(queued.page().as_ptr(), page.as_ptr());
        assert_eq!(queued.queue.as_ptr(), queue.as_ptr());
    });

    with_page_in_queue(normal64, 64, false, |page, queue| {
        let active = unsafe { crate::types::ActivePage::new_unchecked(page) };
        let normal = unsafe { NormalPageQueue::new(queue) }.expect("normal queue");
        let active = unsafe { QueuedPage::<NormalQueue>::try_queue(active, normal) }
            .expect_err("unlinked page is returned");
        assert_eq!(active.page().as_ptr(), page.as_ptr());
    });

    with_page_in_queue(normal64, 128, true, |page, queue| {
        let active = unsafe { crate::types::ActivePage::new_unchecked(page) };
        let normal = unsafe { NormalPageQueue::new(queue) }.expect("normal queue");
        assert!(unsafe { QueuedPage::<NormalQueue>::try_queue(active, normal) }.is_err());
    });

    let page_huge_size = crate::types::LARGE_MAX_OBJ_SIZE + 1;
    with_page_in_queue(PageQueueKind::Huge, page_huge_size, true, |page, queue| {
        unsafe {
            (*page.as_ptr()).capacity = 1;
            (*page.as_ptr()).reserved = 1;
        }
        let active = unsafe { crate::types::ActivePage::new_unchecked(page) };
        let normal = unsafe { NormalPageQueue::new_unchecked(queue) };
        let queued =
            unsafe { QueuedPage::<NormalQueue>::try_queue(active, normal) }.expect("huge page");
        assert_eq!(queued.page().as_ptr(), page.as_ptr());
        assert_eq!(queued.queue.as_ptr(), queue.as_ptr());
    });
}

#[test]
fn queued_full_page_requires_page_linked_in_full_queue() {
    let mut page = MaybeUninit::<Page>::zeroed();
    let mut theap = MaybeUninit::<ThreadHeap>::zeroed();
    unsafe {
        let page_raw = page.as_mut_ptr();
        let theap_raw = theap.as_mut_ptr();
        let queue_raw = ptr::addr_of_mut!((*theap_raw).pages[BIN_FULL]);
        (*page_raw).theap = theap_raw;
        Page::thread_id_cell(page_raw).store_raw(fixture_page_thread_id(PageFlags::IN_FULL_QUEUE));
        (*queue_raw).kind = PageQueueKind::Full;
        (*queue_raw).first = page_raw;
        (*queue_raw).last = page_raw;
        (*queue_raw).count = 1;
        let page_ptr = PagePtr::new_unchecked(page_raw);
        let queue_ptr = PageQueuePtr::new_unchecked(queue_raw);
        let full_page = crate::types::FullPage::new_unchecked(page_ptr);
        let full_queue = FullPageQueue::new(queue_ptr).expect("full queue");
        let queued = QueuedPage::<FullQueue>::new_unchecked(full_page, full_queue);
        assert_eq!(queued.page().as_ptr(), page_raw);
        assert_eq!(queued.queue.as_ptr(), queue_raw);
    }

    with_page_in_queue(PageQueueKind::Full, 64, true, |page, queue| {
        unsafe {
            Page::thread_id_cell(page.as_ptr())
                .store_raw(fixture_page_thread_id(PageFlags::IN_FULL_QUEUE));
        }
        let full_page = unsafe { crate::types::FullPage::new_unchecked(page) };
        let full_queue = unsafe { FullPageQueue::new(queue) }.expect("full queue");
        let queued = unsafe { QueuedPage::<FullQueue>::try_queue_full(full_page, full_queue) }
            .expect("linked page");
        assert_eq!(queued.page().as_ptr(), page.as_ptr());
        assert_eq!(queued.queue.as_ptr(), queue.as_ptr());
    });

    with_page_in_queue(PageQueueKind::Full, 64, true, |page, linked_queue| {
        unsafe {
            Page::thread_id_cell(page.as_ptr())
                .store_raw(fixture_page_thread_id(PageFlags::IN_FULL_QUEUE));
        }
        with_queue(PageQueueKind::Full, |other_queue| {
            let full_page = unsafe { crate::types::FullPage::new_unchecked(page) };
            let other_full = unsafe { FullPageQueue::new(other_queue) }.expect("full queue");
            let full_page =
                unsafe { QueuedPage::<FullQueue>::try_queue_full(full_page, other_full) }
                    .expect_err("page linked in a different full queue is returned");
            assert_eq!(full_page.page().as_ptr(), page.as_ptr());
            assert_ne!(linked_queue.as_ptr(), other_queue.as_ptr());
        });
    });
}
