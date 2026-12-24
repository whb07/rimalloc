use super::*;
use crate::allocator::block::{
    AvailableFreeList, Block, BlockPtr, LocalFreeList, ThreadFreeOwner, ThreadFreeWord,
};
use crate::allocator::free::{LivePtr, PointerLookup};
use crate::allocator::init::current_thread_id;
use crate::allocator::page::{
    FreePathKind, FreeRouteSnapshot, Page, PageFlags, PageOwnerId, PagePtr, PageThreadId, ThreadId,
};
use crate::allocator::ptr::UserPtr;
use crate::pal::{Memory as _, Pal};
use crate::test_pal::TestPal as P;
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
    PageOwnerId::Thread(
        ThreadId::new(current_thread_id::<P>()).expect("current thread id is valid"),
    )
}

/// Silences the diagnostics a test provokes on purpose.
fn quiet_expected_errors() -> crate::allocator::options::OptionOverrides<P> {
    let mut options = crate::allocator::options::OptionOverrides::<P>::lock();
    options.set_enabled(crate::allocator::options::OptionId::ShowErrors, false);
    options
}

#[test]
fn free_validation_covers_null_invalid_and_bad_alignment() {
    let _quiet_expected_errors = quiet_expected_errors();
    unsafe {
        assert!(matches!(
            validate_pointer::<P>(ptr::null_mut(), "free-test"),
            PointerLookup::Null
        ));
        // With no null test of its own, `free(NULL)` goes through the page
        // lookup and the validated path, which both let it go.
        route_free::<P>(ptr::null_mut());
        route_free_inline::<P>(ptr::null_mut());

        // Addresses outside the heap are only accepted where the page
        // lookup is checked. Other release builds require an allocator
        // pointer, as C does, and fault on anything else.
        if DEBUG_MODE || cfg!(feature = "secure") || <P as Pal>::Memory::FOREIGN_POINTERS {
            let mut aligned_non_heap = 0usize;
            assert!(matches!(
                validate_pointer::<P>(ptr::addr_of_mut!(aligned_non_heap).cast(), "free-test"),
                PointerLookup::Invalid
            ));

            assert!(matches!(
                validate_pointer::<P>(ptr::dangling_mut::<u8>().cast(), "free-test"),
                PointerLookup::Invalid
            ));
        }
    }
}

#[cfg(not(feature = "guarded"))]
#[test]
fn guarded_precise_does_not_bypass_alignment_check_outside_guarded_builds() {
    if !(DEBUG_MODE || cfg!(feature = "secure")) {
        return;
    }
    let _options = quiet_expected_errors();
    assert!(!crate::allocator::options::guarded_precise());
    let layout = core::alloc::Layout::from_size_align(64, 8).unwrap();
    let ptr = crate::Allocator::<P>::new().allocate(layout).unwrap();
    // SAFETY: `ptr` is a live 64-byte block; `byte_add(1)` stays within the block
    // so page-map lookup succeeds and reaches the alignment check.
    unsafe {
        let unaligned = ptr.as_ptr().cast::<u8>().byte_add(1).cast();
        assert!(matches!(
            validate_pointer::<P>(unaligned, "free-test"),
            PointerLookup::Invalid
        ));
        crate::Allocator::<P>::new().deallocate(ptr.cast(), layout);
    }
}

#[test]
fn free_validation_covers_interior_pointer_lookup() {
    let mut fixture = FreeFixture::new(current_thread_owner(), PageFlags::HAS_INTERIOR_POINTERS);
    unsafe {
        let page = fixture.page();
        let user = UserPtr::new_unchecked(fixture.user(0).as_ptr().cast::<u8>().add(1).cast());
        let located = LivePtr::new_unchecked(page, user).locate_for_free();
        assert!(
            !located.is_guarded(),
            "interior pointer was located as guarded"
        );
        assert_eq!(located.block().as_ptr(), fixture.block(0).as_ptr());
        assert_eq!(located.offset().0, 1);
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

        let located = LivePtr::new_unchecked(page, user).locate_for_free();
        assert!(
            located.is_guarded(),
            "guarded pointer was not located as guarded"
        );
        assert_eq!(located.block().as_ptr(), fixture.block(0).as_ptr());
        assert_eq!(located.offset().0, core::mem::size_of::<Block>());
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
        crate::allocator::init::thread_init::<P>();
        *crate::allocator::init::default_theap::<P>()
            .as_ref()
            .guarded_ptr() =
            crate::allocator::alloc::GuardedSampler::from_clamped(1, 131_072, 1, 1);
        let p = crate::allocator::alloc::malloc::<P>(3000);
        assert!(!p.is_null());

        let validated = validate_pointer::<P>(p, "free")
            .prepare_free::<P>()
            .expect("live guarded allocation");
        assert!(validated.block().is_guarded());
        validated.free::<P>();
    })
    .join()
    .unwrap();
}

#[test]
fn free_route_covers_local_remote_and_abandoned_owners() {
    let current = ThreadId::new(current_thread_id::<P>()).expect("current thread id is valid");

    let mut local = FreeFixture::new(current_thread_owner(), PageFlags::new(0).unwrap());
    unsafe {
        let validated = LivePtr::new_unchecked(local.page(), local.user(0))
            .locate_for_free()
            .prepare_free::<P>()
            .expect("unguarded local block");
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
            validated.page().ptr().snapshot_free_route(current),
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
        let validated = LivePtr::new_unchecked(remote.page(), remote.user(0))
            .locate_for_free()
            .prepare_free::<P>()
            .expect("unguarded remote block");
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
            validated.page().ptr().snapshot_free_route(current),
            FreeRouteSnapshot::ForeignPlain(_)
        ));
    }

    let mut abandoned = FreeFixture::new(PageOwnerId::Abandoned, PageFlags::new(0).unwrap());
    unsafe {
        let validated = LivePtr::new_unchecked(abandoned.page(), abandoned.user(0))
            .locate_for_free()
            .prepare_free::<P>()
            .expect("unguarded abandoned block");
        assert_eq!(
            validated.block().block().as_ptr(),
            abandoned.block(0).as_ptr()
        );
        assert!(matches!(
            validated.page().ptr().snapshot_free_route(current),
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
            let p = alloc_aligned::<P>(40, 128);
            assert!(!p.is_null());
            let page = page_map::lookup::<P, _>(p).expect("allocated page");
            if page.as_live().has_interior_pointers() {
                break p;
            }
            aligned.push(p);
            assert!(aligned.len() < 64, "no interior-pointer page produced");
        };
        let page = page_map::lookup::<P, _>(interior).expect("interior page");
        let used = page.as_held().used().get();
        free::<P>(interior);
        assert_eq!(page.as_held().used().get(), used - 1);
        for p in aligned {
            free::<P>(p);
        }

        // A filled page goes to the full queue, waits at the end of its own
        // queue (`page_full_retain`), or is abandoned once other threads exist.
        let blocks: std::vec::Vec<_> = (0..512).map(|_| malloc::<P>(1024)).collect();
        let page_ptr = page_map::lookup::<P, _>(blocks[0]).expect("allocated page");
        if page_ptr.as_live().is_in_full() {
            let used = page_ptr.as_held().used().get();
            free::<P>(blocks[0]);
            assert_eq!(page_ptr.as_held().used().get(), used - 1);
            assert!(!page_ptr.as_live().is_in_full());
        } else if page_ptr.as_live().is_abandoned() {
            free::<P>(blocks[0]);
        } else {
            // Waiting: still this thread's, so the free is a local one.
            let used = page_ptr.as_held().used().get();
            free::<P>(blocks[0]);
            assert_eq!(page_ptr.as_held().used().get(), used - 1);
        }
        for p in blocks.into_iter().skip(1) {
            free::<P>(p);
        }

        // Abandoned: the owner thread exits before the free.
        let p = std::thread::spawn(|| malloc::<P>(64) as usize)
            .join()
            .unwrap() as *mut c_void;
        free::<P>(p);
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
        assert!(page.as_held().scan_lists_for_double_free::<P>(block));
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
        assert_eq!(macos_classify_allocation::<P>(ptr::null()), None);
        assert_eq!(
            macos_classify_allocation::<P>(stack_buf.as_ptr().cast()),
            None
        );
        assert_eq!(
            macos_classify_allocation::<P>(stack_buf.as_ptr().add(17).cast()),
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
            let p = malloc::<P>(size);
            assert!(!p.is_null());
            let page = page_map::lookup::<P, _>(p).expect("allocated page");
            let classified = macos_classify_allocation::<P>(p);
            let expected_usable = usable_size::<P>(p);
            assert_eq!(classified, Some(expected_usable));

            if !page.as_live().has_interior_pointers() && expected_usable > 1 {
                let interior_off = rng.gen_range(1..expected_usable);
                let interior = p.cast::<u8>().add(interior_off).cast::<c_void>();
                assert_eq!(
                    macos_classify_allocation::<P>(interior),
                    None,
                    "interior offset {interior_off} in size={size} block was falsely accepted"
                );
            }
            free::<P>(p);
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
        let p = alloc_aligned_at::<P>(64, 64, 3);
        assert!(!p.is_null());
        assert_eq!((p as usize + 3) % 64, 0);
        assert_ne!((p as usize) % core::mem::size_of::<usize>(), 0);
        assert!(usable_size::<P>(p) >= 64);
        let lookup = validate_pointer::<P>(p, "test_offset_aligned");
        assert!(matches!(
            lookup,
            crate::allocator::free::PointerLookup::Valid(_)
        ));
        free::<P>(p);
    }
}

/// Under the default reclaim-on-free mode, a free from another thread leaves an
/// abandoned page abandoned even when that thread holds no page of its size;
/// the page's own thread still reclaims it. C 3.3.2 adopts it into the empty
/// queue there.
#[test]
fn cross_thread_free_does_not_adopt_an_abandoned_page_into_an_empty_queue() {
    use crate::allocator::alloc::malloc;
    use crate::allocator::options::reclaim_on_free_mode;
    use crate::allocator::scalar::PageReclaimOnFree;
    use std::sync::mpsc;
    // Keeps the mode as it is while the test runs.
    let _options = crate::allocator::options::OptionOverrides::<P>::lock();
    if reclaim_on_free_mode() != PageReclaimOnFree::SameThreadOnly {
        return;
    }
    let (page_tx, page_rx) = mpsc::channel::<Option<(usize, usize)>>();
    let (freed_tx, freed_rx) = mpsc::channel::<()>();
    let owner = std::thread::spawn(move || unsafe {
        // Fill pages of one size until one is abandoned (none is under a
        // configuration that never abandons: then there is nothing to test).
        let blocks: std::vec::Vec<usize> =
            (0..64 * 16).map(|_| malloc::<P>(1000) as usize).collect();
        let on_abandoned: std::vec::Vec<usize> = blocks
            .iter()
            .copied()
            .filter(|&b| {
                page_map::lookup::<P, _>(b as *mut c_void)
                    .unwrap()
                    .as_live()
                    .is_abandoned()
            })
            .take(2)
            .collect();
        page_tx
            .send((on_abandoned.len() == 2).then(|| (on_abandoned[0], on_abandoned[1])))
            .unwrap();
        freed_rx.recv().unwrap();
        // The page's own thread frees into it: that reclaims it.
        if let [_, second] = on_abandoned[..] {
            let page = page_map::lookup::<P, _>(second as *mut c_void).unwrap();
            free::<P>(second as *mut c_void);
            assert!(!page.as_live().is_abandoned());
            assert_eq!(
                page.as_held().theap(),
                crate::allocator::init::default_theap::<P>()
            );
        }
    });
    let Some((first, _)) = page_rx.recv().unwrap() else {
        freed_tx.send(()).unwrap();
        owner.join().unwrap();
        return;
    };
    std::thread::spawn(move || unsafe {
        // An initialized thread that holds no page of that size.
        let other = malloc::<P>(64);
        let p = first as *mut c_void;
        let page = page_map::lookup::<P, _>(p).unwrap();
        let me = crate::allocator::init::default_theap::<P>();
        let bin = crate::allocator::page::bin_from_block_size(page.as_live().block_size());
        assert_eq!(me.as_ref().page_queue(bin).as_ref().count(), 0);
        free::<P>(p);
        assert!(
            page.as_live().is_abandoned(),
            "another thread's free adopted the page"
        );
        free::<P>(other);
    })
    .join()
    .unwrap();
    freed_tx.send(()).unwrap();
    owner.join().unwrap();
}

/// With cross-thread reclaim on, a free adopts another thread's OS-backed page
/// as it does an arena page, so its free blocks are used again: the search for
/// abandoned pages at allocation covers arenas only.
#[test]
fn cross_thread_reclaim_adopts_an_os_backed_page() {
    use crate::allocator::alloc::malloc;
    use crate::allocator::init::default_theap;
    use crate::allocator::options::{OptionId, OptionOverrides};
    use std::vec::Vec;

    const SIZE: usize = 2048;
    let mut options = OptionOverrides::<P>::lock();
    options.set(OptionId::PageReclaimOnFree, 1);
    options.set_enabled(OptionId::DisallowArenaAlloc, true);
    // A sampled guarded block would not share its page with the other one.
    #[cfg(feature = "guarded")]
    options.set(OptionId::GuardedSampleRate, 0);

    // SAFETY: only called on live blocks, whose page stays registered.
    let page_of = |block: usize| unsafe { page_map::lookup::<P, _>(block as *mut c_void) }.unwrap();
    // Only a thread that has allocated reclaims.
    let mine = malloc::<P>(SIZE);
    // The thread leaves an OS-backed page with most of its blocks free. It may
    // first be given blocks of arena pages that other tests abandoned.
    let blocks = std::thread::spawn(move || {
        let (mut blocks, mut others) = (Vec::new(), Vec::new());
        while blocks.len() < 2 {
            let block = malloc::<P>(SIZE) as usize;
            // SAFETY: the block is live, and its page this thread's.
            if unsafe { page_of(block).as_held() }.memid().is_arena() {
                others.push(block);
            } else {
                blocks.push(block);
            }
        }
        for block in others {
            // SAFETY: a live block, freed once.
            unsafe { free::<P>(block as *mut c_void) };
        }
        blocks
    })
    .join()
    .unwrap();
    // SAFETY: the exited thread left its blocks live; each block is freed once,
    // and the page is only read while it has live blocks.
    unsafe {
        let page = page_of(blocks[0]);
        assert_eq!(page, page_of(blocks[1]));
        assert!(page.as_live().is_abandoned());

        free::<P>(blocks[0] as *mut c_void);
        assert!(!page.as_live().is_abandoned());
        assert_eq!(page.as_held().theap(), default_theap::<P>());

        free::<P>(blocks[1] as *mut c_void);
        free::<P>(mine);
    }
}

/// With encoded free lists, a free block whose link word was overwritten makes
/// `try_alloc_atomic` and `try_free_atomic` fail closed: they must not reach
/// the corruption report, which takes the output lock, and must not act on a
/// list they cannot read. Once the word is intact again both succeed.
#[cfg(any(debug_assertions, feature = "secure"))]
#[test]
fn atomic_paths_fail_closed_on_a_corrupt_free_list_link() {
    use crate::allocator::block::block_next_checked;

    // Guarded sampling would turn a block into one the atomic free refuses for
    // a different reason. The thread heap reads the rate when it initializes.
    #[cfg_attr(not(feature = "guarded"), allow(unused_mut, unused_variables))]
    let mut options = quiet_expected_errors();
    #[cfg(feature = "guarded")]
    options.set(crate::allocator::options::OptionId::GuardedSampleRate, 0);

    let alloc = crate::Allocator::<P>::new();
    let layout = core::alloc::Layout::from_size_align(48, 8).unwrap();
    let block = || alloc.allocate(layout).unwrap().cast::<u8>();
    let (a, b, c) = (block(), block(), block());

    /// Overwrites the link word of the head of `page`'s available list and
    /// returns what to restore.
    unsafe fn corrupt_free_head(page: PagePtr) -> (*mut usize, usize) {
        unsafe {
            let head = page.free_raw();
            assert!(!head.is_null(), "a fresh page has free blocks left");
            let word = head.cast::<usize>();
            let saved = word.read();
            word.write(!saved);
            assert!(
                block_next_checked(page, BlockPtr::new_unchecked(head)).is_err(),
                "the overwritten word still decodes into the page"
            );
            (word, saved)
        }
    }

    // SAFETY: the blocks are live, so the page map holds their page, and this
    // thread owns that page; every overwritten word is restored before the
    // list is used again.
    unsafe {
        let page = page_map::lookup::<P, _>(a.as_ptr()).expect("the block's page");
        assert_eq!(page_map::lookup::<P, _>(c.as_ptr()), Some(page));

        let (word, saved) = corrupt_free_head(page);
        assert!(alloc.try_alloc_atomic(layout).is_none());
        word.write(saved);
        let d = alloc
            .try_alloc_atomic(layout)
            .expect("the intact list serves the request");

        // `c` goes onto a free list, so its first word is a valid link of this
        // page. A live block that happens to hold that value is checked
        // against the lists, one of which is corrupt.
        alloc.deallocate(c, layout);
        b.as_ptr()
            .cast::<usize>()
            .write(c.as_ptr().cast::<usize>().read());
        let (word, saved) = corrupt_free_head(page);
        assert!(!alloc.try_free_atomic(b));
        word.write(saved);
        assert!(alloc.try_free_atomic(b));

        alloc.deallocate(a, layout);
        alloc.deallocate(d, layout);
    }
}

/// Regression (2.1): if `Memory::protect(ReadWrite)` fails while freeing a
/// guarded block or destroying a heap with live guarded blocks, the still-
/// protected block / arena slices must be quarantined rather than recycled
/// onto free lists where the next write would SIGSEGV.
#[cfg(all(unix, not(miri), feature = "guarded"))]
#[test]
fn failed_unprotect_quarantines_guarded_block_and_destroyed_heap_slices() {
    use core::alloc::Layout;
    use core::ptr::NonNull;
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use crate::allocator::init::tests::is_child_running;
    use crate::pal::{
        CommitOutcome, DecommitOutcome, MemConfig, Memory, MemorySource, OptionDefaults, OsAlloc,
        OsAllocRequest, OsError, PageAccess, Pal,
    };
    use crate::test_pal::{StdServices, TestCtx, TestThreads};
    use crate::{Allocator, Heap};

    static FAIL_UNPROTECT: AtomicBool = AtomicBool::new(false);
    static UNPROTECT_FAILURES: AtomicUsize = AtomicUsize::new(0);

    fn host_page_size() -> usize {
        // SAFETY: `sysconf(_SC_PAGESIZE)` has no preconditions.
        unsafe { libc::sysconf(libc::_SC_PAGESIZE) as usize }
    }

    struct RealProtectMemory;
    // SAFETY: uses real `mmap`/`munmap`/`mprotect` so an unguarded failure
    // genuinely leaves a `PROT_NONE` page that would SIGSEGV if recycled.
    unsafe impl Memory for RealProtectMemory {
        const SOURCE: MemorySource = MemorySource::Committed;
        const FOREIGN_POINTERS: bool = true;
        const ADDRESS_BASE: bool = false;
        const OPTION_DEFAULTS: OptionDefaults = OptionDefaults::DEFAULT
            .with_arena_reserve(4 * 1024 * 1024)
            .with_page_map_commit(true);

        fn mem_config() -> MemConfig {
            let page = host_page_size();
            MemConfig::new(page, page, crate::allocator::config::MAX_VA_BITS)
        }

        unsafe fn alloc(req: OsAllocRequest) -> Result<OsAlloc, OsError> {
            let p = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    req.size.get(),
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            if p == libc::MAP_FAILED {
                return Err(OsError::ENOMEM);
            }
            Ok(OsAlloc {
                ptr: NonNull::new(p.cast::<u8>()).ok_or(OsError::ENOMEM)?,
                is_large: false,
                is_zero: true,
            })
        }

        unsafe fn free(addr: NonNull<u8>, size: usize) -> Result<(), OsError> {
            let rc = unsafe { libc::munmap(addr.as_ptr().cast(), size) };
            if rc == 0 {
                Ok(())
            } else {
                Err(OsError::ENOMEM)
            }
        }

        unsafe fn commit(_: NonNull<u8>, _: usize) -> Result<CommitOutcome, OsError> {
            Ok(CommitOutcome { is_zero: false })
        }

        unsafe fn decommit(_: NonNull<u8>, _: usize) -> Result<DecommitOutcome, OsError> {
            Ok(DecommitOutcome {
                needs_recommit: false,
            })
        }

        unsafe fn reset(_: NonNull<u8>, _: usize) -> Result<(), OsError> {
            Ok(())
        }

        unsafe fn protect(
            start: NonNull<u8>,
            size: usize,
            access: PageAccess,
        ) -> Result<(), OsError> {
            if access == PageAccess::ReadWrite && FAIL_UNPROTECT.load(Ordering::Acquire) {
                UNPROTECT_FAILURES.fetch_add(1, Ordering::Relaxed);
                return Err(OsError::ENOMEM);
            }
            let prot = match access {
                PageAccess::NoAccess => libc::PROT_NONE,
                PageAccess::ReadWrite => libc::PROT_READ | libc::PROT_WRITE,
            };
            let rc = unsafe { libc::mprotect(start.as_ptr().cast(), size, prot) };
            if rc == 0 {
                Ok(())
            } else {
                Err(OsError::ENOMEM)
            }
        }
    }

    struct GuardPal;
    // SAFETY: isolated child process testing `Memory::protect` failure recovery.
    unsafe impl Pal for GuardPal {
        type Tls = crate::parts::ContextTls<TestCtx>;
        type Memory = RealProtectMemory;
        type Lock = crate::parts::SpinLock<TestThreads>;
        type Threads = TestThreads;
        type Services = StdServices;
    }

    const TEST: &str = "allocator::free::tests::failed_unprotect_quarantines_guarded_block_and_destroyed_heap_slices";
    if !is_child_running(
        "RIMALLOC_TEST_FAIL_UNPROTECT_CHILD",
        TEST,
        &[
            ("RIMALLOC_GUARDED_SAMPLE_RATE", "1"),
            ("RIMALLOC_SHOW_ERRORS", "0"),
        ],
    ) {
        return;
    }

    let alloc = Allocator::<GuardPal>::new();
    alloc.init();
    let layout = Layout::from_size_align(64, 8).unwrap();

    // 1. Free a guarded block while `protect(ReadWrite)` fails: must quarantine
    //    the block rather than pushing its `PROT_NONE` trailing page onto the free list.
    let guarded = alloc.allocate(layout).expect("guarded alloc");
    let guarded_addr = guarded.as_ptr().cast::<u8>() as usize;
    FAIL_UNPROTECT.store(true, Ordering::Release);
    unsafe { alloc.deallocate(guarded.cast(), layout) };
    FAIL_UNPROTECT.store(false, Ordering::Release);
    assert!(UNPROTECT_FAILURES.load(Ordering::Relaxed) >= 1);

    // Subsequent allocations and full zeroing must not reuse the quarantined block or fault.
    let mut fresh = std::vec::Vec::new();
    for _ in 0..32 {
        let s = alloc.allocate_zeroed(layout).expect("fresh zeroed alloc");
        assert_ne!(s.as_ptr().cast::<u8>() as usize, guarded_addr);
        fresh.push(s);
    }
    for s in fresh {
        unsafe { alloc.deallocate(s.cast(), layout) };
    }

    // 2. Destroy a heap holding a live guarded block while `protect(ReadWrite)` fails:
    //    arena slices must stay quarantined so later allocations never fault on them.
    let failures_before = UNPROTECT_FAILURES.load(Ordering::Relaxed);
    let heap = Heap::<GuardPal>::new().expect("heap");
    let _leaked_guarded = heap.allocate(layout).expect("heap guarded alloc");
    FAIL_UNPROTECT.store(true, Ordering::Release);
    drop(heap);
    FAIL_UNPROTECT.store(false, Ordering::Release);
    assert!(UNPROTECT_FAILURES.load(Ordering::Relaxed) > failures_before);

    let big_layout = Layout::from_size_align(4096, 16).unwrap();
    let mut post = std::vec::Vec::new();
    for _ in 0..16 {
        let s = alloc.allocate_zeroed(big_layout).expect("post-drop alloc");
        unsafe { s.as_ptr().cast::<u8>().write_bytes(0x5A, 4096) };
        post.push(s);
    }
    for s in post {
        unsafe { alloc.deallocate(s.cast(), big_layout) };
    }
}
