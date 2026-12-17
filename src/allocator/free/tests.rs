use super::*;
use crate::allocator::block::{
    AvailableFreeList, Block, BlockPtr, LocalFreeList, ThreadFreeOwner, ThreadFreeWord,
};
use crate::allocator::free::{PointerLocation, PointerLookup};
use crate::allocator::init::current_thread_id;
use crate::allocator::page::{
    FreePathKind, FreeRouteSnapshot, Page, PageFlags, PageOwnerId, PagePtr, PageThreadId, ThreadId,
};
use crate::allocator::ptr::UserPtr;
use core::{mem::MaybeUninit, ptr};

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
            page_ptr.init_thread_id(crate::allocator::page::AtomicPageThreadId::new(
                PageThreadId::from_parts(owner, flags).raw(),
            ));
            page_ptr
                .as_held()
                .set_free(AvailableFreeList::from_raw(ptr::null_mut()));
            page_ptr.set_reserved(crate::allocator::scalar::ReservedBlockCount::new(2));
            page_ptr.as_held().set_capacity_raw(2);
            page_ptr
                .as_held()
                .set_used(crate::allocator::scalar::UsedBlockCount::new(2));
            page_ptr
                .as_held()
                .set_retire_expire(core::num::NonZeroU8::new(1));
            page_ptr.as_held().set_free_is_zero(false);
            page_ptr.as_held().set_local_free(LocalFreeList::empty());
            page_ptr.init_thread_free(crate::allocator::block::AtomicThreadFree::new(
                ThreadFreeWord::from_parts(None, ThreadFreeOwner::Owned),
            ));
            page_ptr.set_block_size_raw(2 * core::mem::size_of::<Block>());
            page_ptr.set_start_raw(ptr::addr_of_mut!(fixture.blocks[0]).cast::<u8>());
            page_ptr.set_keys(crate::allocator::block::PageKeys::from_raw([0, 0]));
        }
        fixture
    }

    fn page(&mut self) -> PagePtr {
        unsafe {
            let page = PagePtr::new_unchecked(self.page.as_mut_ptr());
            page.set_start_raw(ptr::addr_of_mut!(self.blocks[0]).cast::<u8>());
            page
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
    PageOwnerId::Thread(ThreadId::new(current_thread_id()).expect("current thread id is valid"))
}

/// Silences the diagnostics a test provokes on purpose.
fn quiet_expected_errors() -> crate::allocator::options::OptionOverrides {
    let mut options = crate::allocator::options::OptionOverrides::lock();
    options.set_enabled(crate::allocator::options::OptionId::ShowErrors, false);
    options
}

#[test]
fn free_validation_covers_null_invalid_and_bad_alignment() {
    let _quiet_expected_errors = quiet_expected_errors();
    unsafe {
        assert!(matches!(
            validate_pointer(ptr::null_mut(), "free-test"),
            PointerLookup::Null
        ));

        // Addresses outside the heap are only accepted where the page
        // lookup is checked. Other release builds require an allocator
        // pointer, as C does, and fault on anything else.
        if DEBUG_MODE || cfg!(feature = "secure") || pal::HAS_FOREIGN_POINTERS {
            let mut aligned_non_heap = 0usize;
            assert!(matches!(
                validate_pointer(ptr::addr_of_mut!(aligned_non_heap).cast(), "free-test"),
                PointerLookup::Invalid
            ));

            assert!(matches!(
                validate_pointer(ptr::dangling_mut::<u8>().cast(), "free-test"),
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
        let lookup = page.as_live().validate_block(user);

        match lookup {
            PointerLookup::Valid { location, .. } => match location {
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
        crate::allocator::block::BlockTag::write_guarded_to(fixture.block(0));
        let page = fixture.page();
        let user =
            UserPtr::new_unchecked(fixture.user(0).as_ptr().add(core::mem::size_of::<Block>()));

        let lookup = page.as_live().validate_block(user);
        match lookup {
            PointerLookup::Valid { location, .. } => {
                assert!(location.is_guarded());
                assert_eq!(location.block().as_ptr(), fixture.block(0).as_ptr());
                assert_eq!(location.offset().0, core::mem::size_of::<Block>());
                match location {
                    PointerLocation::Guarded { block, offset } => {
                        assert_eq!(block.block().as_ptr(), fixture.block(0).as_ptr());
                        assert_eq!(offset.0, core::mem::size_of::<Block>());
                    }
                    PointerLocation::Interior { .. } => {
                        panic!("guarded pointer did not produce a guarded location")
                    }
                }
            }
            _ => panic!("guarded pointer lookup was not valid"),
        }
        assert!(crate::allocator::block::BlockTag::is_guarded(
            fixture.block(0)
        ));
    }
}

/// A guarded pointer reaches the free path with its block marked guarded, which is what keeps
/// the padding check and the debug fill away from it.
#[cfg(all(feature = "guarded", not(miri)))]
#[test]
fn validated_free_of_a_guarded_allocation_marks_its_block_guarded() {
    std::thread::spawn(|| unsafe {
        crate::allocator::init::thread_init();
        *crate::allocator::init::default_theap()
            .as_ref()
            .guarded_ptr() =
            crate::allocator::alloc::GuardedSampler::from_clamped(1, 131_072, 1, 1);
        let p = crate::allocator::alloc::malloc(3000);
        assert!(!p.is_null());

        let validated = validate_pointer(p, "free")
            .prepare_free()
            .expect("live guarded allocation");
        assert!(validated.block.is_guarded());
        validated.free();
    })
    .join()
    .unwrap();
}

#[test]
fn free_route_covers_local_remote_and_abandoned_owners() {
    let current = ThreadId::new(current_thread_id()).expect("current thread id is valid");

    let mut local = FreeFixture::new(current_thread_owner(), PageFlags::new(0).unwrap());
    unsafe {
        let validated = local
            .page()
            .as_live()
            .validate_block(local.user(0))
            .prepare_free()
            .expect("local free validates");
        assert_eq!(validated.block().block().as_ptr(), local.block(0).as_ptr());
        assert!(matches!(
            local
                .page()
                .thread_id_cell()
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
        let validated = remote
            .page()
            .as_live()
            .validate_block(remote.user(0))
            .prepare_free()
            .expect("remote free validates");
        assert_eq!(validated.block().block().as_ptr(), remote.block(0).as_ptr());
        assert!(matches!(
            remote
                .page()
                .thread_id_cell()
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
        let validated = abandoned
            .page()
            .as_live()
            .validate_block(abandoned.user(0))
            .prepare_free()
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
    use crate::allocator::alloc::aligned::alloc_aligned;
    use crate::allocator::alloc::malloc;
    unsafe {
        // Interior pointers: an over-aligned small allocation lands inside its block.
        let mut aligned = std::vec::Vec::new();
        let interior = loop {
            let p = alloc_aligned(40, 128);
            assert!(!p.is_null());
            let page = page_map::lookup(p).expect("allocated page");
            if page.as_live().has_interior_pointers() {
                break p;
            }
            aligned.push(p);
            assert!(aligned.len() < 64, "no interior-pointer page produced");
        };
        let page = page_map::lookup(interior).expect("interior page");
        let used = page.as_held().used().get();
        free(interior);
        assert_eq!(page.as_held().used().get(), used - 1);
        for p in aligned {
            free(p);
        }

        // A filled page goes to the full queue, or is abandoned once other threads exist.
        let blocks: std::vec::Vec<_> = (0..512).map(|_| malloc(1024)).collect();
        let page_ptr = page_map::lookup(blocks[0]).expect("allocated page");
        if page_ptr.as_live().is_in_full() {
            let used = page_ptr.as_held().used().get();
            free(blocks[0]);
            assert_eq!(page_ptr.as_held().used().get(), used - 1);
            assert!(!page_ptr.as_live().is_in_full());
        } else {
            assert!(page_ptr.as_live().is_abandoned());
            free(blocks[0]);
        }
        for p in blocks.into_iter().skip(1) {
            free(p);
        }

        // Abandoned: the owner thread exits before the free.
        let p = std::thread::spawn(|| malloc(64) as usize).join().unwrap() as *mut c_void;
        free(p);
    }
}

#[test]
fn free_checks_cover_double_free_detection() {
    let mut fixture = FreeFixture::new(current_thread_owner(), PageFlags::new(0).unwrap());
    let _quiet_expected_errors = quiet_expected_errors();
    unsafe {
        let page = fixture.page();
        let block = fixture.block(0);
        page.as_held().set_free(AvailableFreeList::from_head(block));
        assert!(page.as_live().scan_lists_for_double_free(block));
    }
}

/// Property regression: `macos_classify_allocation` must accept live block starts,
/// reject non-zero interior offsets on non-interior pages, and reject null/foreign
/// pointers across randomized allocation sizes.
#[test]
#[cfg(not(miri))]
fn prop_macos_classify_allocation_rejects_interior_and_foreign_ptrs() {
    use crate::allocator::alloc::malloc;
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    let mut rng = StdRng::seed_from_u64(0xA110_0001);
    let stack_buf = [0u8; 64];

    // Null and stack/foreign pointers must always be rejected.
    unsafe {
        assert_eq!(macos_classify_allocation(ptr::null()), None);
        assert_eq!(macos_classify_allocation(stack_buf.as_ptr().cast()), None);
        assert_eq!(
            macos_classify_allocation(stack_buf.as_ptr().add(17).cast()),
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
            let p = malloc(size);
            assert!(!p.is_null());
            let page = page_map::lookup(p).expect("allocated page");
            let classified = macos_classify_allocation(p);
            let expected_usable = usable_size(p);
            assert_eq!(classified, Some(expected_usable));

            if !page.as_live().has_interior_pointers() && expected_usable > 1 {
                let interior_off = rng.gen_range(1..expected_usable);
                let interior = p.cast::<u8>().add(interior_off).cast::<c_void>();
                assert_eq!(
                    macos_classify_allocation(interior),
                    None,
                    "interior offset {interior_off} in size={size} block was falsely accepted"
                );
            }
            free(p);
        }
    }
}

/// Regression: `validate_pointer` must accept non-word-aligned pointers
/// returned by offset-aligned allocations (whose page sets
/// `HAS_INTERIOR_POINTERS`) instead of rejecting them before page lookup.
#[test]
#[cfg(not(miri))]
fn validate_pointer_accepts_odd_offset_aligned_allocation() {
    use crate::allocator::alloc::aligned::alloc_aligned_at;

    unsafe {
        let p = alloc_aligned_at(64, 64, 3);
        assert!(!p.is_null());
        assert_eq!((p as usize + 3) % 64, 0);
        assert_ne!((p as usize) % core::mem::size_of::<usize>(), 0);
        assert!(usable_size(p) >= 64);
        let lookup = validate_pointer(p, "test_offset_aligned");
        assert!(matches!(
            lookup,
            crate::allocator::free::PointerLookup::Valid { .. }
        ));
        free(p);
    }
}
