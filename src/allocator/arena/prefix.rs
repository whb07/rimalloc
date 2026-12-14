use super::*;

pub(super) unsafe fn mi_heap_abandoned_count(
    heap: *mut mi_heap_t,
    bin: crate::core_types::Bin,
) -> crate::core_types::AtomicAbandonedCount {
    unsafe {
        crate::core_types::AtomicAbandonedCount::from_cell(ptr::addr_of!(
            (*heap).abandoned_count[bin.as_usize()]
        ))
    }
}

pub(super) unsafe fn mi_arena_index(arena: *mut mi_arena_t) -> crate::core_types::ArenaIndex {
    let arena_idx = unsafe { (*arena).arena_idx };
    crate::internal::mi_assert!(arena_idx < MI_MAX_ARENAS);
    unsafe { crate::core_types::ArenaIndex::new_unchecked(arena_idx as u16) }
}

pub(super) unsafe fn mi_heap_arena_page_cell(
    heap: BorrowedHeap,
    arena_idx: crate::core_types::ArenaIndex,
) -> crate::core_types::AtomicArenaPage {
    let heap = heap.ptr().as_ptr();
    unsafe {
        crate::core_types::AtomicArenaPage::from_cell(ptr::addr_of!(
            (*heap).arena_pages[arena_idx.get() as usize]
        ))
    }
}

pub(super) unsafe fn mi_subproc_arena_cell(
    subproc: *mut mi_subproc_t,
    arena_idx: ArenaIndex,
) -> crate::core_types::AtomicPtrField<mi_arena_t> {
    unsafe {
        crate::core_types::AtomicPtrField::from_raw(ptr::addr_of_mut!(
            (*subproc).arenas[arena_idx.get() as usize]
        ))
    }
}

/// Load one published arena registry slot with acquire ordering.
///
/// # Safety
/// `subproc` must remain live and initialized with stable arena table storage,
/// and `arena_idx` must be below its published arena count. Concurrent registry
/// growth may use its publication protocol, but teardown or relinking existing
/// entries must not race this load.
pub(super) unsafe fn mi_arena_from_index_typed(
    subproc: SubprocPtr,
    arena_idx: ArenaIndex,
) -> *mut mi_arena_t {
    // SAFETY: the caller keeps this bounded registry cell live; acquire matches
    // the publication protocol before exposing the arena pointer.
    unsafe {
        mi_subproc_arena_cell(subproc.as_ptr(), arena_idx)
            .load(crate::core_types::MemoryOrder::Acquire)
    }
}
