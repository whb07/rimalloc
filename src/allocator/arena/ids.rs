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
        slice_index < unsafe { (*arena.cast::<MiArenaPrefix>()).slice_count }
    );
    crate::core_types::MemId::<crate::core_types::ArenaMem>::arena(
        unsafe { crate::core_types::ArenaPtr::new_unchecked(arena) },
        range,
        crate::core_types::InitiallyCommitted(false),
        crate::core_types::InitiallyZero(false),
        crate::core_types::Pinned(unsafe { (*arena.cast::<MiArenaPrefix>()).memid.is_pinned }),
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

pub(super) unsafe fn mi_page_full_size(page: PagePtr) -> crate::core_types::ReservedBytes {
    let page_raw = page.as_ptr();
    let memid = unsafe { (*page_raw).memid };
    match crate::core_types::MemId::view(memid) {
        crate::core_types::MemIdView::Arena(arena_memid) => {
            let range = arena_memid.range();
            crate::core_types::ReservedBytes::new(range.count_usize() * MI_ARENA_SLICE_SIZE)
        }
        crate::core_types::MemIdView::Os(os) => {
            let base = os
                .base
                .map(|p| p.as_ptr())
                .unwrap_or(core::ptr::null_mut())
                .cast::<u8>();
            let os_size = os.size;

            let page_ptr = page_raw.cast::<u8>();
            crate::internal::mi_assert_internal!(base <= page_ptr);
            let presize = unsafe { page_ptr.offset_from(base) };
            crate::internal::mi_assert_internal!(os_size.get() as isize >= presize);
            if presize > os_size.get() as isize {
                crate::core_types::ReservedBytes::new(0)
            } else {
                crate::core_types::ReservedBytes::new(os_size.get() - presize as usize)
            }
        }
        crate::core_types::MemIdView::External(external) => {
            let base = external
                .base
                .map(|p| p.as_ptr())
                .unwrap_or(core::ptr::null_mut())
                .cast::<u8>();
            let os_size = external.size.get();

            let page_ptr = page_raw.cast::<u8>();
            crate::internal::mi_assert_internal!(base <= page_ptr);
            let presize = unsafe { page_ptr.offset_from(base) };
            crate::internal::mi_assert_internal!(os_size as isize >= presize);
            if presize > os_size as isize {
                crate::core_types::ReservedBytes::new(0)
            } else {
                crate::core_types::ReservedBytes::new(os_size - presize as usize)
            }
        }
        _ => crate::core_types::ReservedBytes::new(0),
    }
}
