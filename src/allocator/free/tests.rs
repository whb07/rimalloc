use super::*;
use crate::allocator::init::_mi_thread_id;
use crate::types::{
    AvailableFreeList, Block, BlockPtr, FreePathKind, FreeRouteSnapshot, LocalFreeList, Page,
    PageFlags, PageOwnerId, PagePtr, PageThreadId, PointerLocation, PointerLookup, ThreadFreeOwner,
    ThreadFreeWord, ThreadId, UserPtr,
};
use core::{mem::MaybeUninit, ptr};

#[cfg(feature = "guarded")]
use crate::types::WasGuarded;

struct FreeFixture {
    page: MaybeUninit<Page>,
    blocks: [Block; 4],
}

impl FreeFixture {
    fn new(owner: PageOwnerId, flags: PageFlags) -> Self {
        let mut fixture = Self {
            page: MaybeUninit::zeroed(),
            blocks: [
                Block::default(),
                Block::default(),
                Block::default(),
                Block::default(),
            ],
        };
        unsafe {
            let page = fixture.page.as_mut_ptr();
            let page_ptr = PagePtr::new_unchecked(page);
            ptr::addr_of_mut!((*page).xthread_id).write(crate::types::AtomicPageThreadId::new(
                PageThreadId::from_parts(owner, flags).raw(),
            ));
            page_ptr.set_free(AvailableFreeList::from_raw(ptr::null_mut()));
            ptr::addr_of_mut!((*page).used).write(2);
            ptr::addr_of_mut!((*page).capacity).write(2);
            ptr::addr_of_mut!((*page).reserved).write(2);
            ptr::addr_of_mut!((*page).retire_expire).write(1);
            ptr::addr_of_mut!((*page).free_is_zero).write(false);
            page_ptr.set_local_free(LocalFreeList::empty());
            ptr::addr_of_mut!((*page).xthread_free).write(crate::types::AtomicThreadFree::new(
                ThreadFreeWord::from_parts(None, ThreadFreeOwner::Owned),
            ));
            ptr::addr_of_mut!((*page).block_size).write(2 * core::mem::size_of::<Block>());
            ptr::addr_of_mut!((*page).start)
                .write(ptr::addr_of_mut!(fixture.blocks[0]).cast::<u8>());
            #[cfg(any(
                feature = "secure",
                debug_assertions,
                feature = "track-valgrind",
                feature = "track-asan"
            ))]
            ptr::addr_of_mut!((*page).keys).write([0, 0]);
        }
        fixture
    }

    fn page(&mut self) -> PagePtr {
        unsafe {
            ptr::addr_of_mut!((*self.page.as_mut_ptr()).start)
                .write(ptr::addr_of_mut!(self.blocks[0]).cast::<u8>());
            PagePtr::new_unchecked(self.page.as_mut_ptr())
        }
    }

    fn user(&mut self, index: usize) -> UserPtr {
        unsafe { UserPtr::new_unchecked(ptr::addr_of_mut!(self.blocks[index * 2]).cast()) }
    }

    fn block(&mut self, index: usize) -> BlockPtr {
        unsafe { BlockPtr::new_unchecked(ptr::addr_of_mut!(self.blocks[index * 2])) }
    }
}

fn current_thread_owner() -> PageOwnerId {
    PageOwnerId::Thread(ThreadId::new(_mi_thread_id()).expect("current thread id is valid"))
}

struct ShowErrorsGuard {
    previous: i64,
}

impl ShowErrorsGuard {
    fn disabled() -> Self {
        let option = crate::allocator::options::OptionId::ShowErrors;
        let previous = crate::allocator::options::option_get(option);
        crate::allocator::options::option_set(option, 0);
        Self { previous }
    }
}

impl Drop for ShowErrorsGuard {
    fn drop(&mut self) {
        crate::allocator::options::option_set(
            crate::allocator::options::OptionId::ShowErrors,
            self.previous,
        );
    }
}

#[test]
fn free_validation_covers_null_invalid_and_bad_alignment() {
    let _quiet_expected_errors = ShowErrorsGuard::disabled();
    unsafe {
        assert!(matches!(
            mi_validate_pointer(ptr::null_mut(), "free-test"),
            PointerLookup::Null
        ));

        // Addresses outside the heap are only accepted where the page
        // lookup is checked. Other release builds require an allocator
        // pointer, as C does, and fault on anything else.
        if MI_DEBUG || cfg!(feature = "secure") || pal::HAS_FOREIGN_POINTERS {
            let mut aligned_non_heap = 0usize;
            assert!(matches!(
                mi_validate_pointer(ptr::addr_of_mut!(aligned_non_heap).cast(), "free-test"),
                PointerLookup::Invalid
            ));

            assert!(matches!(
                mi_validate_pointer(ptr::dangling_mut::<u8>().cast(), "free-test"),
                PointerLookup::Invalid
            ));
        }
    }
}

#[test]
fn free_validation_covers_interior_pointer_lookup() {
    let mut fixture = FreeFixture::new(current_thread_owner(), PageFlags::HAS_INTERIOR_POINTERS);
    unsafe {
        let page = fixture.page();
        let user = UserPtr::new_unchecked(fixture.user(0).as_ptr().cast::<u8>().add(1).cast());
        let lookup = mi_validate_block_from_ptr(page, user);

        match lookup {
            PointerLookup::Valid(valid) => match valid.into_parts().2 {
                PointerLocation::Interior { block, offset } => {
                    assert_eq!(block.as_ptr(), fixture.block(0).as_ptr());
                    assert_eq!(offset.0, 1);
                }
                PointerLocation::Guarded { .. } => {
                    panic!("interior pointer did not produce an interior location")
                }
            },
            _ => panic!("interior pointer lookup was not valid"),
        }
    }
}

#[cfg(feature = "guarded")]
#[test]
fn free_validation_covers_guarded_pointer_lookup() {
    let mut fixture = FreeFixture::new(current_thread_owner(), PageFlags::HAS_INTERIOR_POINTERS);
    unsafe {
        crate::types::BlockTag::write_guarded_to(fixture.block(0));
        let page = fixture.page();
        let user = UserPtr::new_unchecked(
            fixture
                .user(0)
                .as_ptr()
                .cast::<u8>()
                .add(core::mem::size_of::<Block>())
                .cast(),
        );

        let lookup = mi_validate_block_from_ptr(page, user);
        match lookup {
            PointerLookup::Valid(valid) => match valid.into_parts().2 {
                PointerLocation::Guarded { block, offset } => {
                    assert_eq!(block.block().as_ptr(), fixture.block(0).as_ptr());
                    assert_eq!(offset.0, core::mem::size_of::<Block>());
                }
                PointerLocation::Interior { .. } => {
                    panic!("guarded pointer did not produce a guarded location")
                }
            },
            _ => panic!("guarded pointer lookup was not valid"),
        }

        let validated = mi_validate_block_from_ptr(page, user)
            .prepare_free()
            .expect("guarded pointer prepares free witness");

        assert_eq!(
            validated.block().block().as_ptr(),
            fixture.block(0).as_ptr()
        );
        assert_eq!(validated.block().was_guarded(), WasGuarded::Yes);
        assert!(crate::types::BlockTag::is_guarded_raw(
            fixture.block(0).as_ptr()
        ));
    }
}

#[test]
fn free_route_covers_local_remote_and_abandoned_owners() {
    let current = ThreadId::new(_mi_thread_id()).expect("current thread id is valid");

    let mut local = FreeFixture::new(current_thread_owner(), PageFlags::new(0).unwrap());
    unsafe {
        let validated =
            mi_prepare_validated_free(mi_validate_block_from_ptr(local.page(), local.user(0)))
                .expect("local free validates");
        assert_eq!(validated.block().block().as_ptr(), local.block(0).as_ptr());
        assert!(matches!(
            Page::thread_id_cell(local.page().as_ptr())
                .load()
                .classify_free_path(current),
            FreePathKind::LocalFast
        ));
        assert!(matches!(
            validated.page().snapshot_free_route(current),
            FreeRouteSnapshot::LocalFast(_)
        ));
    }

    let remote_raw = if current.get() == 0x1000 {
        0x2000
    } else {
        0x1000
    };
    let remote_owner = PageOwnerId::Thread(ThreadId::new(remote_raw).expect("valid remote id"));
    let mut remote = FreeFixture::new(remote_owner, PageFlags::new(0).unwrap());
    unsafe {
        let validated =
            mi_prepare_validated_free(mi_validate_block_from_ptr(remote.page(), remote.user(0)))
                .expect("remote free validates");
        assert_eq!(validated.block().block().as_ptr(), remote.block(0).as_ptr());
        assert!(matches!(
            Page::thread_id_cell(remote.page().as_ptr())
                .load()
                .classify_free_path(current),
            FreePathKind::RemotePlain
        ));
        assert!(matches!(
            validated.page().snapshot_free_route(current),
            FreeRouteSnapshot::ForeignPlain(_)
        ));
    }

    let mut abandoned = FreeFixture::new(PageOwnerId::Abandoned, PageFlags::new(0).unwrap());
    unsafe {
        let validated = mi_prepare_validated_free(mi_validate_block_from_ptr(
            abandoned.page(),
            abandoned.user(0),
        ))
        .expect("abandoned free validates");
        assert_eq!(
            validated.block().block().as_ptr(),
            abandoned.block(0).as_ptr()
        );
        assert!(matches!(
            validated.page().snapshot_free_route(current),
            FreeRouteSnapshot::Abandoned(_)
        ));
    }
}

#[test]
fn free_routes_flagged_pages_through_generic_free() {
    use crate::allocator::aligned::mi_malloc_aligned;
    use crate::allocator::alloc::mi_malloc;
    use crate::allocator::page::mi_page_is_in_full;
    unsafe {
        // Interior pointers: an over-aligned small allocation lands inside its block.
        let mut aligned = std::vec::Vec::new();
        let interior = loop {
            let p = mi_malloc_aligned(40, 128);
            assert!(!p.is_null());
            let page = _mi_ptr_page(p);
            if mi_page_has_interior_pointers(page) {
                break p;
            }
            aligned.push(p);
            assert!(aligned.len() < 64, "no interior-pointer page produced");
        };
        let page = _mi_ptr_page(interior);
        let used = (*page).used;
        mi_free(interior);
        assert_eq!((*page).used, used - 1);
        for p in aligned {
            mi_free(p);
        }

        // A filled page goes to the full queue, or is abandoned once other threads exist.
        let blocks: std::vec::Vec<_> = (0..512).map(|_| mi_malloc(1024)).collect();
        let page = _mi_ptr_page(blocks[0]);
        if mi_page_is_in_full(page) {
            let used = (*page).used;
            mi_free(blocks[0]);
            assert_eq!((*page).used, used - 1);
            assert!(!mi_page_is_in_full(page));
        } else {
            assert!(crate::allocator::page::mi_page_is_abandoned(page));
            mi_free(blocks[0]);
        }
        for p in blocks.into_iter().skip(1) {
            mi_free(p);
        }

        // Abandoned: the owner thread exits before the free.
        let p = std::thread::spawn(|| mi_malloc(64) as usize)
            .join()
            .unwrap() as *mut c_void;
        mi_free(p);
    }
}

#[test]
fn free_checks_cover_double_free_detection() {
    let mut fixture = FreeFixture::new(current_thread_owner(), PageFlags::new(0).unwrap());
    let _quiet_expected_errors = ShowErrorsGuard::disabled();
    unsafe {
        let page = fixture.page().as_ptr();
        let block = fixture.block(0).as_ptr();
        PagePtr::new_unchecked(page).set_free(AvailableFreeList::from_head(fixture.block(0)));
        assert!(mi_check_is_double_freex(page, block));
    }
}

/// Property regression: `mi_macos_classify_allocation` must accept live block starts,
/// reject non-zero interior offsets on non-interior pages, and reject null/foreign
/// pointers across randomized allocation sizes.
#[test]
#[cfg(not(miri))]
fn prop_macos_classify_allocation_rejects_interior_and_foreign_ptrs() {
    use crate::allocator::alloc::mi_malloc;
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    let mut rng = StdRng::seed_from_u64(0xA110_0001);
    let stack_buf = [0u8; 64];

    // Null and stack/foreign pointers must always be rejected.
    unsafe {
        assert_eq!(mi_macos_classify_allocation(ptr::null()), None);
        assert_eq!(
            mi_macos_classify_allocation(stack_buf.as_ptr().cast()),
            None
        );
        assert_eq!(
            mi_macos_classify_allocation(stack_buf.as_ptr().add(17).cast()),
            None
        );
    }

    for _ in 0..96 {
        let size = match rng.gen_range(0..4) {
            0 => 0,
            1 => rng.gen_range(1..=64),
            2 => rng.gen_range(65..=4096),
            _ => rng.gen_range(4097..=32_768),
        };
        unsafe {
            let p = mi_malloc(size);
            assert!(!p.is_null());
            let page = _mi_ptr_page(p);
            let classified = mi_macos_classify_allocation(p);
            let expected_usable = mi_usable_size(p);
            assert_eq!(classified, Some(expected_usable));

            if !mi_page_has_interior_pointers(page) && expected_usable > 1 {
                let interior_off = rng.gen_range(1..expected_usable);
                let interior = p.cast::<u8>().add(interior_off).cast::<c_void>();
                assert_eq!(
                    mi_macos_classify_allocation(interior),
                    None,
                    "interior offset {interior_off} in size={size} block was falsely accepted"
                );
            }
            mi_free(p);
        }
    }
}

/// Regression: `mi_validate_pointer` must accept non-word-aligned pointers
/// returned by offset-aligned allocations (whose page sets
/// `HAS_INTERIOR_POINTERS`) instead of rejecting them before page lookup.
#[test]
#[cfg(not(miri))]
fn validate_pointer_accepts_odd_offset_aligned_allocation() {
    use crate::allocator::aligned::mi_malloc_aligned_at;

    unsafe {
        let p = mi_malloc_aligned_at(64, 64, 3);
        assert!(!p.is_null());
        assert_eq!((p as usize + 3) % 64, 0);
        assert_ne!((p as usize) % core::mem::size_of::<usize>(), 0);
        assert!(mi_usable_size(p) >= 64);
        let lookup = mi_validate_pointer(p, "test_offset_aligned");
        assert!(matches!(lookup, crate::types::PointerLookup::Valid(_)));
        mi_free(p);
    }
}
