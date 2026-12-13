//! Checks the selected backend against the contract (PAL_SPEC.md section 7.1).

#[cfg(all(target_os = "macos", not(miri), not(mi_pal = "hooks")))]
mod apple;
#[cfg(mi_pal = "hooks")]
mod hooks_host;
#[cfg(all(target_os = "macos", not(miri), not(mi_pal = "hooks")))]
mod sys_apple;
#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    not(miri),
    not(mi_pal = "hooks")
))]
mod sys_linux;
#[cfg(all(target_os = "freebsd", not(miri), not(mi_pal = "hooks")))]
mod sys_freebsd;
#[cfg(all(windows, not(miri), not(mi_pal = "hooks")))]
mod sys_windows;

use core::ffi::c_void;
use core::ptr;

use super::{_mi_prim_thread_id, ThreadSlot, tls_get, tls_set};
use crate::types::{MI_PAGE_FLAG_MASK, MI_THREADID_ABANDONED_MAPPED};

fn slots() -> [*mut c_void; ThreadSlot::COUNT] {
    [
        tls_get::<{ ThreadSlot::THEAP_DEFAULT }>(),
        tls_get::<{ ThreadSlot::THEAP_CACHED }>(),
        tls_get::<{ ThreadSlot::THEAP_MAIN }>(),
        tls_get::<{ ThreadSlot::THREAD_LOCALS }>(),
        tls_get::<{ ThreadSlot::RECURSE }>(),
    ]
}

fn set(slot: usize, value: *mut c_void) {
    match slot {
        ThreadSlot::THEAP_DEFAULT => tls_set::<{ ThreadSlot::THEAP_DEFAULT }>(value),
        ThreadSlot::THEAP_CACHED => tls_set::<{ ThreadSlot::THEAP_CACHED }>(value),
        ThreadSlot::THEAP_MAIN => tls_set::<{ ThreadSlot::THEAP_MAIN }>(value),
        ThreadSlot::THREAD_LOCALS => tls_set::<{ ThreadSlot::THREAD_LOCALS }>(value),
        _ => tls_set::<{ ThreadSlot::RECURSE }>(value),
    }
}

fn run_in_new_thread<T: Send + 'static>(body: impl FnOnce() -> T + Send + 'static) -> T {
    match std::thread::spawn(body).join() {
        Ok(value) => value,
        Err(_) => panic!("test thread panicked"),
    }
}

#[test]
fn thread_id_meets_the_contract() {
    let tid = _mi_prim_thread_id();
    assert_eq!(tid, _mi_prim_thread_id());
    assert_eq!(tid, crate::allocator::init::_mi_thread_id());
    assert!(tid > 1);
    assert_eq!(tid & MI_PAGE_FLAG_MASK, 0);
    assert_ne!(tid, MI_THREADID_ABANDONED_MAPPED);

    let child = run_in_new_thread(_mi_prim_thread_id);
    assert!(child > 1);
    assert_eq!(child & MI_PAGE_FLAG_MASK, 0);
    assert_ne!(child, MI_THREADID_ABANDONED_MAPPED);
    assert_ne!(tid, child);
}

/// A raw `pthread` start routine reads the slots before the new thread has
/// allocated; `std::thread` allocates first, which initializes the thread's
/// heap on targets where this test binary's `malloc` is the allocator under
/// test.
#[cfg(unix)]
#[test]
fn slots_start_at_their_initial_values_on_a_new_thread() {
    extern "C" fn read_slots(out: *mut c_void) -> *mut c_void {
        // SAFETY: `out` is the spawning thread's array, which outlives the join.
        unsafe { out.cast::<[usize; ThreadSlot::COUNT]>().write(slots().map(|slot| slot as usize)) };
        ptr::null_mut()
    }

    let mut initial = [usize::MAX; ThreadSlot::COUNT];
    // SAFETY: the thread is joined before `initial` is read or dropped.
    unsafe {
        let mut thread = core::mem::zeroed::<libc::pthread_t>();
        let out = ptr::from_mut(&mut initial).cast::<c_void>();
        assert_eq!(libc::pthread_create(&raw mut thread, ptr::null(), read_slots, out), 0);
        assert_eq!(libc::pthread_join(thread, ptr::null_mut()), 0);
    }

    let theap_empty = crate::allocator::init::__mi_theap_empty() as usize;
    let locals_empty = ptr::from_ref(&crate::allocator::threadlocal::mi_thread_locals_empty) as usize;
    let expected = if super::TLS_INIT_AS_NULL {
        [0; ThreadSlot::COUNT]
    } else {
        [theap_empty, theap_empty, 0, locals_empty, 0]
    };
    assert_eq!(initial, expected);
}

/// On targets where this test binary's own `malloc` is the allocator under
/// test, a marker in a heap slot must not be live across an allocation. Each
/// slot is therefore written, snapshotted onto the stack and restored before
/// anything is checked.
#[test]
fn slots_are_independent_words() {
    run_in_new_thread(|| {
        let initial = slots();
        let mut markers = [0_usize; ThreadSlot::COUNT];
        let mut seen = [[ptr::null_mut(); ThreadSlot::COUNT]; ThreadSlot::COUNT];
        for slot in 0..ThreadSlot::COUNT {
            set(slot, ptr::from_mut(&mut markers[slot]).cast());
            seen[slot] = slots();
            set(slot, initial[slot]);
        }
        let restored = slots();

        assert_eq!(restored, initial);
        for slot in 0..ThreadSlot::COUNT {
            let mut expected = initial;
            expected[slot] = ptr::from_mut(&mut markers[slot]).cast();
            assert_eq!(seen[slot], expected, "slot {slot}");
        }
    });
}

#[test]
fn a_slot_is_private_to_its_thread() {
    run_in_new_thread(|| {
        // Only diagnostic output reads the recursion flag, so it may stay set
        // while another thread starts.
        let mut marker = 0_usize;
        tls_set::<{ ThreadSlot::RECURSE }>(ptr::from_mut(&mut marker).cast());
        let elsewhere = run_in_new_thread(|| tls_get::<{ ThreadSlot::RECURSE }>() as usize);
        let here = tls_get::<{ ThreadSlot::RECURSE }>() as usize;
        tls_set::<{ ThreadSlot::RECURSE }>(ptr::null_mut());

        assert_eq!(elsewhere, 0);
        assert_eq!(here, ptr::from_mut(&mut marker) as usize);
    });
}

/// An explicit `mi_thread_done` must disarm the exit hook, or the destructor
/// would run on a heap that has already been released.
#[cfg(all(unix, not(miri), not(mi_pal = "hooks")))]
#[test]
fn explicit_thread_done_disarms_the_exit_hook() {
    use crate::allocator::init::{mi_thread_done, mi_thread_init};

    let key = super::backend::thread_exit_key();
    let cleared = run_in_new_thread(move || {
        let mut cleared = true;
        for _ in 0..3 {
            mi_thread_init();
            // SAFETY: initialization registered the process-lifetime key;
            // `pthread_getspecific` only reads this thread's value.
            assert!(!unsafe { libc::pthread_getspecific(key) }.is_null());
            mi_thread_done();
            // SAFETY: the key stays registered after thread teardown. Only the
            // pointer value is inspected, never the released heap.
            cleared &= unsafe { libc::pthread_getspecific(key) }.is_null();
        }
        // Restore a live association even when testing a broken version, so
        // its stale destructor cannot run while the failure is reported.
        mi_thread_init();
        cleared
    });
    assert!(cleared, "explicit teardown left a released thread heap armed");
}

#[cfg(not(any(miri, mi_pal = "hooks")))]
#[test]
fn process_hooks_are_registered_with_the_loader() {
    assert!(!crate::internal::_mi_preloading());
    assert!(super::backend::PROCESS_ATTACH as usize != 0);
}
