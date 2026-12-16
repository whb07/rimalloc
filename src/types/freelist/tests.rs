use super::*;
use core::ptr;

#[test]
fn thread_free_word_round_trips_owner_without_head() {
    let owned = ThreadFreeWord::from_parts(None, ThreadFreeOwner::Owned);
    assert_eq!(owned.raw_addr(), ThreadFreeWord::OWNED_BIT);
    assert!(owned.is_owned());
    assert!(owned.head().is_none());
    assert!(owned.head_raw().is_null());

    let unowned = ThreadFreeWord::from_parts(None, ThreadFreeOwner::Unowned);
    assert_eq!(unowned.raw_addr(), 0);
    assert!(!unowned.is_owned());
    assert!(unowned.head().is_none());
    assert!(unowned.head_raw().is_null());
}

#[test]
fn thread_free_word_preserves_aligned_head_pointer() {
    let mut block = crate::types::Block::default();
    let head = unsafe { BlockPtr::new_unchecked(core::ptr::addr_of_mut!(block)) };

    let word = ThreadFreeWord::from_parts(Some(head), ThreadFreeOwner::Owned);
    assert!(word.is_owned());
    assert_eq!(word.head().map(BlockPtr::as_ptr), Some(head.as_ptr()));
    assert_eq!(word.head_raw(), head.as_ptr());
    assert_eq!(
        word.raw_addr() & !ThreadFreeWord::OWNED_BIT,
        head.as_ptr().addr()
    );
}

#[test]
fn thread_free_word_updates_owner_without_decoding_head() {
    let mut block = crate::types::Block::default();
    let head = unsafe { BlockPtr::new_unchecked(core::ptr::addr_of_mut!(block)) };
    let word = ThreadFreeWord::from_parts(Some(head), ThreadFreeOwner::Owned);

    let unowned = word.with_owner(ThreadFreeOwner::Unowned);
    assert!(!unowned.is_owned());
    assert_eq!(unowned.head().map(BlockPtr::as_ptr), Some(head.as_ptr()));

    let owned = unowned.with_owner(ThreadFreeOwner::Owned);
    assert_eq!(owned.raw(), word.raw());
}

#[test]
fn default_freelist_links_are_raw_pointers() {
    if crate::types::ENCODE_FREELIST {
        return;
    }

    let mut page = core::mem::MaybeUninit::<crate::types::Page>::zeroed();
    let page_ptr = unsafe { crate::types::PagePtr::new_unchecked(page.as_mut_ptr()) };
    let first_target = crate::types::Block::default();
    let raw_next = ptr::addr_of!(first_target).cast_mut();
    let mut block = crate::types::Block {
        next: raw_next as usize,
    };
    let block_ptr = unsafe { crate::types::BlockPtr::new_unchecked(&raw mut block) };

    let decoded = unsafe { crate::types::freelist_wrappers::block_next(page_ptr, block_ptr) };
    assert_eq!(decoded, raw_next);

    let second_target = crate::types::Block::default();
    let replacement =
        unsafe { crate::types::BlockPtr::new_unchecked(ptr::addr_of!(second_target).cast_mut()) };
    unsafe { block_ptr.set_next(page_ptr, Some(replacement)) };
    assert_eq!(block.next, replacement.as_ptr() as usize);
}
