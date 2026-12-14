//! Arena id and memid compatibility helpers.
//!
//! This module keeps the raw arena-id shims and typed `MemIdView` routing out
//! of the main arena allocation flow without changing the C-shaped helper
//! boundaries they preserve.

use super::*;

pub(super) unsafe fn mi_memid_create_arena(
    arena: *mut mi_arena_t,
    range: crate::core_types::SliceRange,
) -> mi_memid_t {
    let slice_index = range.start_usize();
    let slice_count = range.count_usize();
    crate::internal::mi_assert_internal!(slice_count > 0);
    crate::internal::mi_assert_internal!(
        slice_index < unsafe { (*arena).slice_count }
    );
    crate::core_types::MemId::<crate::core_types::ArenaMem>::arena(
        unsafe { crate::core_types::ArenaPtr::new_unchecked(arena) },
        range,
        crate::core_types::InitiallyCommitted(false),
        crate::core_types::InitiallyZero(false),
        crate::core_types::Pinned(unsafe { (*arena).memid.is_pinned }),
    )
    .into_raw()
}

#[inline]
pub(super) unsafe fn mi_page_memid_is_arena(page: *const mi_page_t) -> bool {
    matches!(
        crate::core_types::MemId::view(unsafe { (*page).memid }),
        crate::core_types::MemIdView::Arena(_)
    )
}

fn page_full_size_from_base(
    page_raw: *const mi_page_t,
    base: Option<crate::core_types::OsMemPtr>,
    os_size: usize,
) -> crate::core_types::ReservedBytes {
    let Some(base) = base else {
        return crate::core_types::ReservedBytes::new(0);
    };
    let base_addr = base.as_ptr().addr();
    let page_addr = page_raw.addr();
    crate::internal::mi_assert_internal!(base_addr <= page_addr);
    let Some(presize) = page_addr.checked_sub(base_addr) else {
        return crate::core_types::ReservedBytes::new(0);
    };
    crate::internal::mi_assert_internal!(os_size >= presize);
    crate::core_types::ReservedBytes::new(os_size.saturating_sub(presize))
}

pub(super) unsafe fn mi_page_full_size(page: PagePtr) -> crate::core_types::ReservedBytes {
    let page_raw = page.as_ptr();
    let memid = unsafe { (*page_raw).memid };
    match crate::core_types::MemId::view(memid) {
        crate::core_types::MemIdView::Arena(arena_memid) => {
            let range = arena_memid.range();
            crate::core_types::ReservedBytes::new(range.count_usize() * MI_ARENA_SLICE_SIZE)
        }
        crate::core_types::MemIdView::Os(os) => {
            page_full_size_from_base(page_raw, os.base, os.size.get())
        }
        crate::core_types::MemIdView::External(external) => {
            page_full_size_from_base(page_raw, external.base, external.size.get())
        }
        _ => crate::core_types::ReservedBytes::new(0),
    }
}
