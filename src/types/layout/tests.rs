use super::*;

#[test]
fn internal_layout_error_is_distinct_from_public_safe_error() {
    assert_ne!(
        core::any::TypeId::of::<LayoutError>(),
        core::any::TypeId::of::<crate::safe::AllocError>()
    );
}

#[test]
fn malloc_layout_preserves_requested_and_normalizes_effective_size() {
    let zero = LayoutRequest::malloc(0).expect("zero-size malloc layout");
    assert_eq!(zero.requested().get(), 0);
    assert_eq!(zero.effective().get(), RequestedSize::MIN_ZERO_SIZE);
    assert_eq!(
        zero.padded().get(),
        crate::types::PADDING_SIZE + RequestedSize::MIN_ZERO_SIZE
    );
    assert_eq!(zero.zeroed(), Zeroed::No);

    let nonzero = LayoutRequest::malloc(17).expect("malloc layout");
    assert_eq!(nonzero.requested().get(), 17);
    assert_eq!(nonzero.effective().get(), 17);
    assert!(nonzero.padded().get() >= 17);
}

#[test]
fn zeroing_and_alignment_flags_are_explicit() {
    assert_eq!(core::mem::size_of::<Zeroed>(), core::mem::size_of::<bool>());
    assert_eq!(Zeroed::from_bool(false), Zeroed::No);
    assert_eq!(Zeroed::from_bool(true), Zeroed::Yes);
    assert!(!Zeroed::No.as_bool());
    assert!(Zeroed::Yes.as_bool());

    let zalloc = LayoutRequest::zalloc(8).expect("zalloc layout");
    assert_eq!(zalloc.zeroed(), Zeroed::Yes);

    let aligned = LayoutRequest::aligned_at(8, 64, 0, Zeroed::No).expect("aligned layout");
    assert_eq!(aligned.alignment().map(Alignment::get), Some(64));

    assert_eq!(
        LayoutRequest::aligned_at(8, 24, 0, Zeroed::No).err(),
        Some(LayoutError::AlignmentInvalid)
    );
}
