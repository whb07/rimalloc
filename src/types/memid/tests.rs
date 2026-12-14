use super::*;
use core::ffi::c_void;
use core::mem::MaybeUninit;

#[test]
fn memid_layout_and_zeroed_representation() {
    assert_eq!(core::mem::size_of::<MemId>(), 24);
    assert_eq!(core::mem::align_of::<MemId>(), 8);
    // SAFETY: `MemId` is `#[repr(u8)]` with `None = 0`, so all-zero bytes
    // form a valid `MemId::None`.
    let zeroed: MemId = unsafe { MaybeUninit::zeroed().assume_init() };
    assert_eq!(zeroed, MemId::None);
    assert!(!zeroed.is_pinned());
    assert!(!zeroed.initially_committed());
    assert!(!zeroed.initially_zero());
}

#[test]
fn os_memid_round_trips_flags_and_fields() {
    let mut byte = 0u8;
    let base = unsafe { OsMemPtr::new_unchecked((&mut byte as *mut u8).cast::<c_void>()) };
    let normal = MemId::os(
        Some(base),
        ReservedBytes::new(2048),
        InitiallyCommitted(false),
        InitiallyZero(true),
        Pinned(false),
    );

    let view = normal.as_os().expect("expected OS memid");
    assert_eq!(view.base.map(OsMemPtr::as_ptr), Some(base.as_ptr()));
    assert_eq!(view.size.get(), 2048);
    assert!(!view.initially_committed.0);
    assert!(view.initially_zero.0);
    assert!(!view.pinned.0);
    assert!(!normal.initially_committed());
    assert!(normal.initially_zero());
    assert!(!normal.is_pinned());
}

#[test]
fn external_and_meta_memids_round_trip() {
    let mut byte = 0u8;
    let base = unsafe { OsMemPtr::new_unchecked((&mut byte as *mut u8).cast::<c_void>()) };
    let external = MemId::external(
        Some(base),
        ReservedBytes::new(8192),
        InitiallyCommitted(false),
        InitiallyZero(true),
        Pinned(false),
    );

    let MemId::External {
        base: ext_base,
        size,
        ..
    } = external
    else {
        panic!("expected external memid");
    };
    assert_eq!(ext_base.map(OsMemPtr::as_ptr), Some(base.as_ptr()));
    assert_eq!(size.get(), 8192);

    let mut meta_byte = 0u8;
    let meta_page = NonNull::new((&mut meta_byte as *mut u8).cast::<c_void>()).unwrap();
    let meta = MemId::meta(meta_page, BlockIndex(7), NonZeroU32::new(3).unwrap());

    let MemId::Meta {
        meta_page: got_page,
        block_index,
        block_count,
        ..
    } = meta
    else {
        panic!("expected meta memid");
    };
    assert_eq!(got_page, meta_page);
    assert_eq!(block_index.0, 7);
    assert_eq!(block_count.get(), 3);
    assert!(meta.is_pinned());
    assert!(meta.initially_committed());
    assert!(meta.initially_zero());
}

#[test]
fn arena_memid_round_trips_slice_metadata() {
    let mut arena = MaybeUninit::<crate::types::mi_arena_t>::zeroed();
    let arena_ptr = unsafe { ArenaPtr::new_unchecked(arena.as_mut_ptr()) };
    unsafe { (*arena_ptr.as_ptr()).slice_count = 32 }
    let range = SliceRange::new(11, 5, unsafe { arena_ptr.slice_count() }).unwrap();
    let memid = MemId::arena(
        arena_ptr,
        range,
        InitiallyCommitted(true),
        InitiallyZero(false),
        Pinned(true),
    );

    let view = memid.as_arena().expect("expected arena memid");
    assert_eq!(view.arena().as_ptr(), arena_ptr.as_ptr());
    assert_eq!(view.range().start_usize(), 11);
    assert_eq!(view.range().count_usize(), 5);
    assert!(memid.is_pinned());
    assert!(memid.initially_committed());
    assert!(!memid.initially_zero());
}
