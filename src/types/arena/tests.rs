use super::*;

fn slice_count(count: u32) -> SliceCount {
    SliceCount::from_usize(count as usize).expect("test slice count must be non-zero")
}

#[test]
fn slice_range_new_accepts_range_ending_at_arena_slice_count() {
    let range = SliceRange::new(12, 4, slice_count(16)).unwrap();

    assert_eq!(range.start_usize(), 12);
    assert_eq!(range.start().get(), 12);
    assert_eq!(range.count_usize(), 4);
    assert_eq!(range.count().get(), 4);
    assert_eq!(range.end_usize(), 16);
}

#[test]
fn slice_range_new_rejects_range_past_arena_slice_count() {
    let err = SliceRange::new(13, 4, slice_count(16)).unwrap_err();

    assert_eq!(err, SliceError::OutOfBounds);
}

#[test]
fn slice_range_new_rejects_overflowing_range_end() {
    let err = SliceRange::new(u32::MAX as usize, 1, slice_count(u32::MAX)).unwrap_err();

    assert_eq!(err, SliceError::Overflow);
}

#[test]
fn slice_range_checked_offset_rejects_overflowing_addition() {
    let range = SliceRange::new(u32::MAX as usize - 1, 1, slice_count(u32::MAX)).unwrap();

    let err = range.checked_add_offset(2).unwrap_err();

    assert_eq!(err, SliceError::Overflow);
}

#[test]
fn slice_range_single_at_offset_uses_checked_range_bounds() {
    let range = SliceRange::new(12, 4, slice_count(16)).unwrap();

    let single = range.single_at_offset(3).unwrap();
    let err = range.single_at_offset(4).unwrap_err();

    assert_eq!(single.start_usize(), 15);
    assert_eq!(single.count_usize(), 1);
    assert_eq!(err, SliceError::OutOfBounds);
}
