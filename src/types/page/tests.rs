use super::*;
use core::mem::MaybeUninit;

#[test]
fn page_thread_id_splits_owner_and_flags() {
    let owner = ThreadId::new(0x1000).expect("valid thread id");
    let tagged = PageThreadId::from_parts(PageOwnerId::Thread(owner), PageFlags::IN_FULL_QUEUE);

    assert!(tagged.flags().contains(PageFlags::IN_FULL_QUEUE));
    assert!(!tagged.is_abandoned());
    assert!(!tagged.is_abandoned_mapped());
}

#[test]
fn page_thread_id_from_parts_round_trips_owner_and_flags() {
    let owner = ThreadId::new(0x3000).expect("valid thread id");
    let flags = PageFlags::new(MI_PAGE_FLAG_MASK).expect("valid flags");
    let tagged = PageThreadId::from_parts(PageOwnerId::Thread(owner), flags);

    assert_eq!(tagged.raw(), owner.get() | MI_PAGE_FLAG_MASK);
    assert_eq!(tagged.flags().bits(), flags.bits());

    let abandoned = PageThreadId::from_parts(PageOwnerId::Abandoned, flags);
    assert!(abandoned.is_abandoned());
    assert_eq!(abandoned.flags().bits(), flags.bits());

    let mapped = PageThreadId::from_parts(PageOwnerId::AbandonedMapped, flags);
    assert!(mapped.is_abandoned_mapped());
    assert_eq!(mapped.flags().bits(), flags.bits());
}

#[test]
fn page_thread_id_preserves_flags_when_owner_changes() {
    let tagged = PageThreadId::new(PageFlags::HAS_INTERIOR_POINTERS.bits())
        .with_owner(PageOwnerId::AbandonedMapped);

    assert!(tagged.is_abandoned_mapped());
    assert!(tagged.flags().contains(PageFlags::HAS_INTERIOR_POINTERS));

    let abandoned = tagged.with_owner(PageOwnerId::Abandoned);
    assert!(abandoned.is_abandoned());
    assert!(abandoned.flags().contains(PageFlags::HAS_INTERIOR_POINTERS));
}

#[test]
fn xthread_delta_classifies_fast_and_slow_paths() {
    let tid = ThreadId::new(0x2000).expect("valid thread id");
    let local = PageThreadId::new(tid.get());
    assert!(local.xor_current(tid).is_local_fast());
    assert_eq!(local.classify_free_path(tid), FreePathKind::LocalFast);

    let flagged = PageThreadId::new(tid.get() | PageFlags::IN_FULL_QUEUE.bits());
    assert!(flagged.xor_current(tid).needs_local_slow());
    assert_eq!(
        flagged.classify_free_path(tid),
        FreePathKind::LocalSlowFlags
    );

    let remote = PageThreadId::new(0x4000);
    assert!(remote.xor_current(tid).is_remote_plain());
    assert_eq!(remote.classify_free_path(tid), FreePathKind::RemotePlain);

    let remote_flagged = PageThreadId::new(0x4000 | PageFlags::IN_FULL_QUEUE.bits());
    assert_eq!(
        remote_flagged.classify_free_path(tid),
        FreePathKind::RemoteSlowFlags
    );
}

#[test]
fn free_path_classifier_matches_raw_xor_branch_rules() {
    let current = ThreadId::new(0x2000).expect("valid thread id");
    let cases = [
        PageThreadId::new(current.get()),
        PageThreadId::new(current.get() | PageFlags::IN_FULL_QUEUE.bits()),
        PageThreadId::new(0x4000),
        PageThreadId::new(0x4000 | PageFlags::HAS_INTERIOR_POINTERS.bits()),
    ];

    for tagged in cases {
        let raw_delta = current.get() ^ tagged.raw();
        let expected = if raw_delta == 0 {
            FreePathKind::LocalFast
        } else if raw_delta <= MI_PAGE_FLAG_MASK {
            FreePathKind::LocalSlowFlags
        } else if (raw_delta & MI_PAGE_FLAG_MASK) == 0 {
            FreePathKind::RemotePlain
        } else {
            FreePathKind::RemoteSlowFlags
        };

        assert_eq!(tagged.classify_free_path(current), expected);
    }
}

#[test]
fn thread_id_new_rejects_zero_and_flag_bits() {
    assert!(ThreadId::new(0).is_none());
    assert!(ThreadId::new(MI_PAGE_FLAG_MASK).is_none());
    assert!(ThreadId::new(MI_THREADID_ABANDONED_MAPPED).is_none());
    assert_eq!(ThreadId::new(0x1000).map(ThreadId::get), Some(0x1000));
}

#[test]
fn page_flags_new_rejects_bits_outside_flag_mask() {
    assert_eq!(PageFlags::new(0).map(PageFlags::bits), Some(0));
    assert_eq!(
        PageFlags::new(MI_PAGE_FLAG_MASK).map(PageFlags::bits),
        Some(MI_PAGE_FLAG_MASK)
    );
    assert!(PageFlags::new(MI_PAGE_FLAG_MASK + 1).is_none());
}

#[test]
fn registered_page_range_preserves_registration_domain() {
    let mut raw = MaybeUninit::<crate::types::mi_page_t>::zeroed();
    let page = unsafe { PagePtr::new_unchecked(raw.as_mut_ptr()) };
    let index = PageMapPrimaryIndex::new(7).expect("valid page-map index");
    #[cfg(target_pointer_width = "32")]
    let sub_index = PageMapSubIndex::new(0).expect("flat page maps use sub-index zero");
    #[cfg(not(target_pointer_width = "32"))]
    let sub_index = PageMapSubIndex::new(3).expect("valid page-map sub-index");
    let slice_count = SliceCount::from_usize(5).expect("valid slice count");

    let range = unsafe { RegisteredPageRange::new_unchecked(page, index, sub_index, slice_count) };

    assert_eq!(range.page().as_ptr(), page.as_ptr());
    assert_eq!(range.index(), index);
    assert_eq!(range.sub_index(), sub_index);
    assert_eq!(range.slice_count(), slice_count);
}

#[test]
fn page_map_location_maps_null_and_slice_edges() {
    let slice_size = 1usize << crate::internal::MI_ARENA_SLICE_SHIFT;
    #[cfg(target_pointer_width = "32")]
    let zero = PageMapLocation::from_ptr(core::ptr::null());
    #[cfg(not(target_pointer_width = "32"))]
    let zero = PageMapLocation::from_ptr(core::ptr::null()).expect("null slot is representable");
    assert_eq!(zero.index().get(), 0);
    #[cfg(not(target_pointer_width = "32"))]
    assert_eq!(zero.sub_index().get(), 0);

    #[cfg(target_pointer_width = "32")]
    let before_edge = PageMapLocation::from_ptr(core::ptr::without_provenance(slice_size - 1));
    #[cfg(not(target_pointer_width = "32"))]
    let before_edge = PageMapLocation::from_ptr(core::ptr::without_provenance(slice_size - 1))
        .expect("last byte of zero slice is representable");
    assert_eq!(before_edge.index().get(), 0);
    #[cfg(not(target_pointer_width = "32"))]
    assert_eq!(before_edge.sub_index().get(), 0);

    #[cfg(target_pointer_width = "32")]
    let at_edge = PageMapLocation::from_ptr(core::ptr::without_provenance(slice_size));
    #[cfg(not(target_pointer_width = "32"))]
    let at_edge = PageMapLocation::from_ptr(core::ptr::without_provenance(slice_size))
        .expect("first byte of next slice is representable");
    #[cfg(target_pointer_width = "32")]
    {
        assert_eq!(at_edge.index().get(), 1);
    }
    #[cfg(not(target_pointer_width = "32"))]
    {
        assert_eq!(at_edge.index().get(), 0);
        assert_eq!(at_edge.sub_index().get(), 1);
    }
}

#[cfg(not(target_pointer_width = "32"))]
#[test]
fn page_map_location_handles_submap_rollover_and_domain_end() {
    let slice_shift = crate::internal::MI_ARENA_SLICE_SHIFT;
    let last_sub_slice = crate::internal::MI_PAGE_MAP_SUB_COUNT - 1;
    let before_rollover =
        PageMapLocation::from_ptr(core::ptr::without_provenance(last_sub_slice << slice_shift))
            .expect("last submap slot is representable");
    assert_eq!(before_rollover.index().get(), 0);
    assert_eq!(before_rollover.sub_index().get(), last_sub_slice);

    let rollover = PageMapLocation::from_ptr(core::ptr::without_provenance(
        crate::internal::MI_PAGE_MAP_SUB_COUNT << slice_shift,
    ))
    .expect("first slot in the next submap is representable");
    assert_eq!(rollover.index().get(), 1);
    assert_eq!(rollover.sub_index().get(), 0);

    let total_slices = crate::internal::MI_PAGE_MAP_COUNT * crate::internal::MI_PAGE_MAP_SUB_COUNT;
    let max_valid = PageMapLocation::from_ptr(core::ptr::without_provenance(
        (total_slices - 1) << slice_shift,
    ))
    .expect("final page-map slot is representable");
    assert_eq!(
        max_valid.index().get(),
        crate::internal::MI_PAGE_MAP_COUNT - 1
    );
    assert_eq!(
        max_valid.sub_index().get(),
        crate::internal::MI_PAGE_MAP_SUB_COUNT - 1
    );
    assert!(
        PageMapLocation::from_ptr(core::ptr::without_provenance(total_slices << slice_shift))
            .is_none()
    );
    assert!(PageMapLocation::from_ptr(core::ptr::without_provenance(usize::MAX)).is_none());
}

#[cfg(target_pointer_width = "32")]
#[test]
fn page_map_location_spans_the_complete_flat_map() {
    assert!(super::super::scalar::PageMapFlatIndex::new(16).is_some());
    assert!(
        super::super::scalar::PageMapFlatIndex::new(
            super::super::scalar::PageMapFlatIndex::COUNT - 1
        )
        .is_some()
    );
    assert!(
        super::super::scalar::PageMapFlatIndex::new(super::super::scalar::PageMapFlatIndex::COUNT)
            .is_none()
    );

    let max = PageMapLocation::from_ptr(core::ptr::without_provenance(usize::MAX));
    assert_eq!(
        max.index().get(),
        super::super::scalar::PageMapFlatIndex::COUNT - 1
    );
}

/// A map based in the higher half covers exactly its span: canonical kernel
/// addresses index from zero, and the null pointer, user addresses and
/// everything past the span have no location.
#[cfg(not(target_pointer_width = "32"))]
#[test]
fn page_map_location_rebases_higher_half_addresses() {
    const BASE: usize = 0xffff_8000_0000_0000;
    const SPAN: usize = 1 << 30;
    let slice = 1usize << crate::internal::MI_ARENA_SLICE_SHIFT;
    let sub_count = crate::internal::MI_PAGE_MAP_SUB_COUNT;
    let at = |addr: usize| {
        PageMapLocation::from_based_addr(addr, BASE, SPAN)
            .map(|location| (location.index().get(), location.sub_index().get()))
    };

    assert_eq!(at(BASE), Some((0, 0)));
    assert_eq!(at(BASE + slice - 1), Some((0, 0)));
    assert_eq!(at(BASE + slice), Some((0, 1)));
    assert_eq!(at(BASE + sub_count * slice), Some((1, 0)));
    assert_eq!(at(BASE + SPAN - 1), Some((1, sub_count - 1)));

    assert_eq!(at(BASE + SPAN), None);
    assert_eq!(at(usize::MAX), None);
    assert_eq!(at(BASE - 1), None);
    assert_eq!(at(0x7fff_ffff_f000), None);
    assert_eq!(at(0), None);
}

/// A base in the lower half, as for firmware that manages physical memory
/// above its own image.
#[cfg(not(target_pointer_width = "32"))]
#[test]
fn page_map_location_rebases_lower_half_addresses() {
    const BASE: usize = 0x4000_0000;
    const SPAN: usize = 1 << 29;
    let at = |addr: usize| {
        PageMapLocation::from_based_addr(addr, BASE, SPAN)
            .map(|location| (location.index().get(), location.sub_index().get()))
    };

    assert_eq!(at(BASE), Some((0, 0)));
    assert_eq!(
        at(BASE + SPAN - 1),
        Some((0, crate::internal::MI_PAGE_MAP_SUB_COUNT - 1))
    );
    assert_eq!(at(BASE + SPAN), None);
    assert_eq!(at(BASE - 1), None);
    assert_eq!(at(0), None);
}
