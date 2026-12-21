use super::*;
use crate::test_pal::TestPal as P;

#[test]
fn calloc_layout_multiplies_zeroes_and_rejects_overflow() {
    let layout = calloc_layout_or_report::<P>(4, 32).expect("calloc layout");
    assert_eq!(layout.requested().get(), 128);
    assert_eq!(layout.zeroed(), crate::allocator::layout::Zeroed::Yes);

    assert!(calloc_layout_or_report::<P>(usize::MAX, 2).is_none());
}

#[test]
fn good_size_is_monotonic_and_huge_sizes_align_to_os_page() {
    unsafe { crate::allocator::init::process_init::<P>() };
    let os_page = crate::allocator::os::page_size::<P>();
    assert!(os_page >= 4096 && os_page.is_power_of_two());
    let mut prev = 0usize;
    for req in [
        0usize,
        1,
        7,
        8,
        9,
        16,
        24,
        64,
        1024,
        8192,
        65_536,
        524_288,
        524_289,
        4 * 1024 * 1024,
    ] {
        let g = crate::allocator::page::bins::rounded_alloc_size::<P>(req);
        assert!(g >= req, "rounded_alloc_size({req}) = {g} < {req}");
        assert!(g >= prev, "rounded_alloc_size({req}) = {g} < prev {prev}");
        prev = g;
    }
    let huge_req = crate::allocator::page::LARGE_MAX_OBJ_SIZE + 1;
    let huge_good = crate::allocator::page::bins::rounded_alloc_size::<P>(huge_req);
    assert!(huge_good >= huge_req);
    assert_eq!(huge_good % os_page, 0);
}
