use super::*;
use crate::types::{ActivePage, LocalPage, PagePtr};
use crate::types::{Block, Page};
use core::{mem::MaybeUninit, ptr};

#[test]
fn encoded_pointer_round_trips_block_and_null() {
    let mut page = MaybeUninit::<Page>::uninit();
    let mut block = Block::default();
    unsafe {
        let raw_page = page.as_mut_ptr();
        #[cfg(any(
            feature = "secure",
            debug_assertions,
            feature = "track-valgrind",
            feature = "track-asan"
        ))]
        ptr::addr_of_mut!((*raw_page).keys).write([0x1234_5678, 0x8765_4321]);
        let page_ptr = PagePtr::new_unchecked(raw_page);
        let block_ptr = BlockPtr::new_unchecked(ptr::addr_of_mut!(block));

        let keys = page_ptr.keys();
        let encoded = EncodedWord::encode_block(Some(block_ptr), page_ptr, keys);
        assert_eq!(
            encoded
                .decode_block(block_ptr.as_ptr(), page_ptr, keys)
                .map(BlockPtr::as_ptr),
            Some(block_ptr.as_ptr())
        );

        let encoded_null = EncodedWord::encode_block(None, page_ptr, keys);
        assert!(
            encoded_null
                .decode_block(block_ptr.as_ptr(), page_ptr, keys)
                .is_none()
        );
    }
}

#[test]
fn block_tag_explicit_aligned_write_is_not_guarded() {
    let mut block = Block::default();
    unsafe {
        let block_ptr = BlockPtr::new_unchecked(ptr::addr_of_mut!(block));
        BlockTag::write_guarded_to(block_ptr);
        assert!(BlockTag::is_guarded_raw(ptr::addr_of!(block)));

        BlockTag::write_aligned_to(block_ptr);
        assert!(!BlockTag::is_guarded_raw(ptr::addr_of!(block)));
    }
}

#[test]
fn available_pop_consumes_available_page_witness() {
    let mut page = MaybeUninit::<Page>::uninit();
    let mut block = Block::default();
    unsafe {
        let raw_page = page.as_mut_ptr();
        #[cfg(any(
            feature = "secure",
            debug_assertions,
            feature = "track-valgrind",
            feature = "track-asan"
        ))]
        ptr::addr_of_mut!((*raw_page).keys).write([0x1234_5678, 0x8765_4321]);
        ptr::addr_of_mut!((*raw_page).start).write(ptr::addr_of_mut!(block).cast());
        ptr::addr_of_mut!((*raw_page).free).write(ptr::addr_of_mut!(block));
        ptr::addr_of_mut!((*raw_page).used).write(0);
        mi_block_set_next(raw_page, ptr::addr_of_mut!(block), ptr::null());

        let active = ActivePage::new_unchecked(PagePtr::new_unchecked(raw_page));
        let available = active
            .try_available()
            .expect("free head creates available page");
        let (allocated, next) = AvailableFreeList::pop_one(available);

        assert_eq!(allocated.as_ptr().as_ptr(), ptr::addr_of_mut!(block));
        assert!(next.is_empty());
    }
}

#[test]
fn owner_push_requires_free_block_witness() {
    let mut page = MaybeUninit::<Page>::uninit();
    let mut block = Block::default();
    unsafe {
        let raw_page = page.as_mut_ptr();
        #[cfg(any(
            feature = "secure",
            debug_assertions,
            feature = "track-valgrind",
            feature = "track-asan"
        ))]
        ptr::addr_of_mut!((*raw_page).keys).write([0x1234_5678, 0x8765_4321]);
        ptr::addr_of_mut!((*raw_page).start).write(ptr::addr_of_mut!(block).cast());
        ptr::addr_of_mut!((*raw_page).free).write(ptr::null_mut());

        let page_ptr = PagePtr::new_unchecked(raw_page);
        let local_page = LocalPage::new_unchecked(page_ptr);
        let block_ptr = BlockPtr::new_unchecked(ptr::addr_of_mut!(block));
        let free = FreeBlock::new_unchecked(block_ptr);
        let list = AvailableFreeList::from_raw(ptr::null_mut()).push(&local_page, free);

        assert_eq!(list.as_raw(), block_ptr.as_ptr());
        assert!(mi_block_next(raw_page, block_ptr.as_ptr()).is_null());
    }
}

#[test]
fn block_next_derives_provenance_from_page_start() {
    let mut page = MaybeUninit::<Page>::uninit();
    let mut blocks = [Block::default(), Block::default()];
    unsafe {
        let raw_page = page.as_mut_ptr();
        let blocks_base = blocks.as_mut_ptr();
        #[cfg(any(
            feature = "secure",
            debug_assertions,
            feature = "track-valgrind",
            feature = "track-asan"
        ))]
        ptr::addr_of_mut!((*raw_page).keys).write([0x1234_5678, 0x8765_4321]);
        ptr::addr_of_mut!((*raw_page).start).write(blocks_base.cast());

        let second = blocks_base.add(1);
        mi_block_set_next(raw_page, blocks_base, second);

        // Narrow provenance strictly to `blocks[0]`; decoding the link must
        // derive provenance from `page.start` so accessing `blocks[1]` is valid
        // under Miri's strict-provenance / Stacked Borrows rules.
        let keys = *Page::keys(raw_page).as_raw();
        let narrowed_first: *const Block = &blocks[0];
        let decoded = mi_block_nextx(raw_page, narrowed_first, &keys);
        assert_eq!(decoded.addr(), second.addr());
        (*decoded).next = 0xDEAD_BEEF;
        assert_eq!((*decoded).next, 0xDEAD_BEEF);
    }
}
