use super::*;
use crate::types::{Block, Page};
use core::mem::MaybeUninit;

#[test]
fn guarded_pointer_lookup_preserves_guarded_location_fields() {
    let mut raw_page = MaybeUninit::<Page>::zeroed();
    let mut raw_block = Block::default();
    let mut raw_user = 0usize;

    let page = unsafe { PagePtr::new_unchecked(raw_page.as_mut_ptr()) };
    let block = unsafe { BlockPtr::new_unchecked(core::ptr::addr_of_mut!(raw_block)) };
    let user = unsafe { UserPtr::new_unchecked(core::ptr::addr_of_mut!(raw_user).cast()) };
    let guarded = unsafe { GuardedBlock::after_guarded_detection(block) };

    let lookup = PointerLookup::Valid {
        user,
        page,
        location: PointerLocation::Guarded {
            block: guarded,
            offset: BlockOffset(8),
        },
    };

    let PointerLookup::Valid {
        user: got_user,
        page: got_page,
        location,
    } = lookup
    else {
        panic!("expected valid lookup");
    };

    assert_eq!(got_page.as_ptr(), page.as_ptr());
    assert_eq!(got_user.as_ptr(), user.as_ptr());
    assert_eq!(location.block().as_ptr(), block.as_ptr());
    assert!(location.is_guarded());
    assert_eq!(location.offset(), BlockOffset(8));
}
