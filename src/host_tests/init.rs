#[cfg(any(all(unix, not(miri)), target_os = "linux"))]
use crate::pal::ActivePal as P;

#[cfg(all(target_os = "linux", not(miri)))]
#[test]
fn process_init_initializes_large_page_config() {
    rimalloc_core::Allocator::<P>::new().init();
    assert!(rimalloc_core::__raw::testing::os::can_use_large_page(
        1 << 30,
        2 << 20
    ));
}

#[cfg(all(unix, not(miri)))]
#[test]
fn interposed_allocation_uses_only_the_bootstrap_after_a_destroying_teardown() {
    use rimalloc_core::__raw::init::{InterposedAlloc, interposed_alloc};
    use rimalloc_core::{Pal, ThreadSlot, Tls as _};

    super::run_in_child(
        "RIMALLOC_TEST_AFTER_DESTROY_CHILD",
        "host_tests::init::interposed_allocation_uses_only_the_bootstrap_after_a_destroying_teardown",
        || unsafe {
            let alloc = rimalloc_core::Allocator::<P>::new();
            alloc.init();
            // Exercise a custom `Heap` so `ThreadSlot::THREAD_LOCALS` is populated
            // before destructive teardown.
            let layout = core::alloc::Layout::from_size_align(64, 8).unwrap();
            let heap = rimalloc_core::Heap::<P>::new().expect("heap before teardown");
            let ptr = heap.allocate(layout).expect("heap alloc before teardown");
            heap.deallocate(ptr.cast(), layout);
            drop(heap);

            let mut options = rimalloc_core::__raw::testing::OptionOverrides::<P>::lock();
            options.set_enabled(rimalloc_core::__raw::testing::OptionId::DestroyOnExit, true);
            alloc.process_exit();
            let state = interposed_alloc();

            let expected_locals = if <P as Pal>::Tls::INIT_AS_NULL {
                core::ptr::null_mut()
            } else {
                core::ptr::from_ref(&rimalloc_core::__raw::thread_local::THREAD_LOCALS_EMPTY)
                    .cast_mut()
                    .cast::<u8>()
            };
            let locals_cleared =
                <P as Pal>::Tls::get::<{ ThreadSlot::THREAD_LOCALS }>() == expected_locals;

            // Post-destroy core allocation and heap creation attempts must fail
            // closed without clearing `AfterDestroy` or re-populating `THEAP_CACHED`.
            let post_alloc = alloc.allocate(layout);
            let post_heap = rimalloc_core::Heap::<P>::new();
            let expected_cached = if <P as Pal>::Tls::INIT_AS_NULL {
                core::ptr::null_mut()
            } else {
                rimalloc_core::__raw::testing::empty_theap()
                    .as_ptr()
                    .cast::<u8>()
            };
            let cached_cleared =
                <P as Pal>::Tls::get::<{ ThreadSlot::THEAP_CACHED }>() == expected_cached;
            let state_after = interposed_alloc();
            libc::_exit(
                if state == InterposedAlloc::AfterDestroy
                    && locals_cleared
                    && post_alloc.is_err()
                    && post_heap.is_err()
                    && cached_cleared
                    && state_after == InterposedAlloc::AfterDestroy
                {
                    0
                } else {
                    1
                },
            );
        },
    );
}

#[cfg(target_os = "linux")]
#[test]
fn linux_theap_default_tls_is_thread_local() {
    use rimalloc_core::{Pal, ThreadSlot, Tls as _};

    let previous = <P as Pal>::Tls::get::<{ ThreadSlot::THEAP_DEFAULT }>();
    let mut parent_dummy = 0u8;
    let marker = core::ptr::from_mut(&mut parent_dummy);
    let marker_addr = marker as usize;

    <P as Pal>::Tls::set::<{ ThreadSlot::THEAP_DEFAULT }>(marker);
    assert_eq!(
        <P as Pal>::Tls::get::<{ ThreadSlot::THEAP_DEFAULT }>() as usize,
        marker_addr
    );

    let (child_before, child_after, child_marker_addr) = std::thread::spawn(move || {
        let mut child_dummy = 0u8;
        let child_marker = core::ptr::from_mut(&mut child_dummy);
        let child_marker_addr = child_marker as usize;
        let before = <P as Pal>::Tls::get::<{ ThreadSlot::THEAP_DEFAULT }>();
        <P as Pal>::Tls::set::<{ ThreadSlot::THEAP_DEFAULT }>(child_marker);
        let after = <P as Pal>::Tls::get::<{ ThreadSlot::THEAP_DEFAULT }>() as usize;
        <P as Pal>::Tls::set::<{ ThreadSlot::THEAP_DEFAULT }>(before);
        (before as usize, after, child_marker_addr)
    })
    .join()
    .expect("worker thread");

    assert_ne!(child_before, marker_addr);
    assert_eq!(child_after, child_marker_addr);
    assert_eq!(
        <P as Pal>::Tls::get::<{ ThreadSlot::THEAP_DEFAULT }>() as usize,
        marker_addr
    );

    <P as Pal>::Tls::set::<{ ThreadSlot::THEAP_DEFAULT }>(previous);
}
