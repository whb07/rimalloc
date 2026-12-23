#[cfg(any(all(unix, not(miri)), target_os = "linux"))]
use crate::pal::ActivePal as P;

#[cfg(all(target_os = "linux", not(miri)))]
#[test]
fn process_init_initializes_large_page_config() {
    unsafe { rimalloc_core::__raw::init::process_init::<P>() };
    assert!(rimalloc_core::__raw::testing::os::can_use_large_page(
        1 << 30,
        2 << 20
    ));
}

#[cfg(all(unix, not(miri)))]
#[test]
fn interposed_allocation_uses_only_the_bootstrap_after_a_destroying_teardown() {
    use rimalloc_core::__raw::init::{InterposedAlloc, interposed_alloc};

    super::run_in_child(
        "RIMALLOC_TEST_AFTER_DESTROY_CHILD",
        "host_tests::init::interposed_allocation_uses_only_the_bootstrap_after_a_destroying_teardown",
        || unsafe {
            rimalloc_core::__raw::init::process_init::<P>();
            let mut options = rimalloc_core::__raw::testing::OptionOverrides::<P>::lock();
            options.set_enabled(rimalloc_core::__raw::testing::OptionId::DestroyOnExit, true);
            rimalloc_core::__raw::init::process_done::<P>();
            let state = interposed_alloc();
            libc::_exit(if state == InterposedAlloc::AfterDestroy {
                0
            } else {
                1
            });
        },
    );
}

#[cfg(target_os = "linux")]
#[test]
fn linux_theap_main_tls_is_thread_local() {
    use rimalloc_core::__raw::testing::{empty_theap, main_theap_tls_peek, main_theap_tls_set};
    use rimalloc_core::__raw::thread_heap::{ThreadHeap, ThreadHeapPtr};

    let previous = main_theap_tls_peek::<P>();
    let marker = empty_theap();
    let marker_addr = marker.as_ptr() as usize;

    main_theap_tls_set::<P>(Some(marker));
    assert_eq!(main_theap_tls_peek::<P>(), Some(marker));

    let child = std::thread::spawn(move || {
        let marker = ThreadHeapPtr::new(marker_addr as *mut ThreadHeap);
        let before = main_theap_tls_peek::<P>().map_or(0, |theap| theap.as_ptr() as usize);
        main_theap_tls_set::<P>(marker);
        let after = main_theap_tls_peek::<P>().map_or(0, |theap| theap.as_ptr() as usize);
        main_theap_tls_set::<P>(None);
        (before, after)
    })
    .join()
    .unwrap_or((usize::MAX, usize::MAX));

    assert_ne!(child.0, marker_addr);
    assert_eq!(child.1, marker_addr);
    assert_eq!(main_theap_tls_peek::<P>(), Some(marker));

    main_theap_tls_set::<P>(previous);
}
