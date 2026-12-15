use super::*;
use crate::types::{
    LocalFreeList, OwnedAbandonedPage, PageFlags, PageOwnerId, PagePtr, PageThreadId,
    ThreadFreeOwner, ThreadFreeWord,
};
use crate::types::{Block, Page};
use core::{mem::MaybeUninit, ptr};

#[test]
fn atomic_page_thread_id_updates_owner_and_flags() {
    let initial =
        PageThreadId::from_parts(PageOwnerId::Abandoned, PageFlags::HAS_INTERIOR_POINTERS);
    let field = AtomicPageThreadId::new(initial.raw());

    assert!(
        field
            .load()
            .flags()
            .contains(PageFlags::HAS_INTERIOR_POINTERS)
    );

    let old = field.set_flags(PageFlags::IN_FULL_QUEUE, true);
    assert!(!old.flags().contains(PageFlags::IN_FULL_QUEUE));
    assert!(field.load().flags().contains(PageFlags::IN_FULL_QUEUE));

    field.store_owner(PageOwnerId::AbandonedMapped);
    let stored = field.load();
    assert!(stored.is_abandoned_mapped());
    assert!(stored.flags().contains(PageFlags::HAS_INTERIOR_POINTERS));
    assert!(stored.flags().contains(PageFlags::IN_FULL_QUEUE));

    let desired = PageThreadId::from_parts(PageOwnerId::Abandoned, stored.flags());
    let mut expected = PageThreadId::new(0);
    assert!(!field.compare_exchange_owner(&mut expected, desired));
    assert_eq!(expected.raw(), stored.raw());

    while !field.compare_exchange_owner(&mut expected, desired) {
        assert_eq!(expected.raw(), stored.raw());
    }
    assert!(field.load().is_abandoned());
}

#[test]
fn atomic_thread_free_claims_and_releases_ownership_bit() {
    let field = AtomicThreadFree::empty();

    assert!(!field.load_relaxed().is_owned());
    assert!(field.claim_acq_rel());
    assert!(field.load_relaxed().is_owned());
    assert!(!field.claim_acq_rel());
    let mut expected = field.load_relaxed();
    while !field.release_acq_rel(&mut expected) {
        assert!(expected.is_owned());
    }
    assert!(!field.load_relaxed().is_owned());
    let mut expected = field.load_relaxed();
    assert!(!field.release_acq_rel(&mut expected));
}

#[test]
fn atomic_thread_free_take_head_preserves_owner_bit() {
    let mut block = crate::types::Block::default();
    let head = unsafe { BlockPtr::new_unchecked(core::ptr::addr_of_mut!(block)) };
    let word = ThreadFreeWord::from_parts(Some(head), ThreadFreeOwner::Owned);
    let field = AtomicThreadFree::new(word);

    let list = field.detach_head();
    assert_eq!(list.head().map(BlockPtr::as_ptr), Some(head.as_ptr()));

    let remaining = field.load_relaxed();
    assert!(remaining.is_owned());
    assert!(remaining.head().is_none());
}

#[test]
fn remote_push_publishes_head_and_atomic_detach_owns_it() {
    let mut block = Block::default();
    let block = unsafe { BlockPtr::new_unchecked(ptr::addr_of_mut!(block)) };
    let initial = ThreadFreeWord::from_parts(None, ThreadFreeOwner::Owned);
    let mut page = MaybeUninit::<Page>::uninit();
    let raw_page = page.as_mut_ptr();
    unsafe { ptr::addr_of_mut!((*raw_page).xthread_free).write(AtomicThreadFree::new(initial)) };
    let page = unsafe { PagePtr::new_unchecked(raw_page) };
    let field = unsafe { page.thread_free_cell() };

    let published = loop {
        match field.try_push(initial, block) {
            RemotePushResult::Published { previous, head } => {
                assert_eq!(previous.raw(), initial.raw());
                assert_eq!(head.head().as_ptr(), block.as_ptr());
                break head;
            }
            RemotePushResult::Retry { observed } => {
                assert_eq!(
                    observed.raw(),
                    initial.raw(),
                    "only a weak-CAS retry is valid"
                )
            }
        }
    };
    published.leave_published();

    let detached = field.detach_head();
    assert_eq!(detached.head().map(BlockPtr::as_ptr), Some(block.as_ptr()));
    assert!(field.load_relaxed().head().is_none());
}

#[test]
fn remote_push_retry_returns_observation_without_consuming_block() {
    let mut raw_block = Block::default();
    let block = unsafe { BlockPtr::new_unchecked(ptr::addr_of_mut!(raw_block)) };
    let live = ThreadFreeWord::from_parts(None, ThreadFreeOwner::Owned);
    let stale = ThreadFreeWord::from_parts(None, ThreadFreeOwner::Unowned);
    let mut page = MaybeUninit::<Page>::uninit();
    let raw_page = page.as_mut_ptr();
    unsafe { ptr::addr_of_mut!((*raw_page).xthread_free).write(AtomicThreadFree::new(live)) };
    let page = unsafe { PagePtr::new_unchecked(raw_page) };
    let field = unsafe { page.thread_free_cell() };

    match field.try_push(stale, block) {
        RemotePushResult::Retry { observed } => assert_eq!(observed.raw(), live.raw()),
        RemotePushResult::Published { .. } => panic!("stale CAS must retry"),
    }
    assert_eq!(block.as_ptr(), ptr::addr_of_mut!(raw_block));
    assert_eq!(field.load_relaxed().raw(), live.raw());
}

#[test]
fn empty_remote_free_list_collects_through_detached_atomic_path() {
    let mut page = MaybeUninit::<Page>::uninit();
    let mut local = Block::default();
    unsafe {
        let raw_page = page.as_mut_ptr();
        ptr::addr_of_mut!((*raw_page).xthread_free).write(AtomicThreadFree::new(
            ThreadFreeWord::from_parts(None, ThreadFreeOwner::Owned),
        ));
        ptr::addr_of_mut!((*raw_page).local_free).write(ptr::addr_of_mut!(local));

        let page_ptr = PagePtr::new_unchecked(raw_page);
        let remote = page_ptr.thread_free_cell().detach_head();
        assert!(remote.head().is_none());

        let local_before = LocalFreeList::from_raw((*raw_page).local_free);
        let owned = OwnedAbandonedPage::new_unchecked(page_ptr);
        let local_after = crate::allocator::page::collect_remote_for_page(
            &owned,
            remote,
            local_before,
        )
        .expect("empty detached list is valid");
        assert_eq!(local_after.as_raw(), ptr::addr_of_mut!(local));
    }
}

#[test]
fn atomic_try_lock_acquires_once_and_releases_on_drop() {
    let lock = crate::internal::atomic::AtomicTryLock::new();
    let guard = lock.try_lock().expect("first acquire succeeds");
    assert!(lock.try_lock().is_none());

    drop(guard);
    assert!(lock.try_lock().is_some());
}

#[test]
fn reentrant_once_runs_once_and_permits_same_thread_reentrancy() {
    let once = crate::internal::atomic::ReentrantOnce::new();
    let mut runs = 0usize;
    assert!(!once.is_done());

    once.call_once(|| {
        runs += 1;
        // Same-thread reentrant call must return immediately without deadlocking.
        once.call_once(|| {
            runs += 100;
        });
    });

    assert!(once.is_done());
    assert_eq!(runs, 1);
    once.call_once(|| {
        runs += 10;
    });
    assert_eq!(runs, 1);
}

#[test]
fn alloc_lock_and_mutex_acquire_and_release_on_drop() {
    let lock = crate::internal::atomic::AllocLock::new();
    let guard = lock.lock();
    assert!(lock.try_lock().is_none());
    drop(guard);
    let guard = lock.try_lock().expect("lock released on drop");
    drop(guard);

    let mutex = crate::internal::atomic::AllocMutex::new(41usize);
    {
        let mut value = mutex.lock();
        *value += 1;
    }
    assert_eq!(*mutex.lock(), 42);
}
