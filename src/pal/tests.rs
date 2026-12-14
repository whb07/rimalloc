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
    use crate::allocator::init::{_mi_thread_done, mi_thread_init};

    let key = super::backend::thread_exit_key();
    let cleared = run_in_new_thread(move || {
        let mut cleared = true;
        for _ in 0..3 {
            mi_thread_init();
            // SAFETY: initialization registered the process-lifetime key;
            // `pthread_getspecific` only reads this thread's value.
            assert!(!unsafe { libc::pthread_getspecific(key) }.is_null());
            unsafe { _mi_thread_done(core::ptr::null_mut()) };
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
    // The attach hook is what ends preloading.
    assert!(!crate::internal::_mi_preloading());
}

#[test]
fn memcpy_and_memset_accept_null_and_dangling_for_zero_length() {
    let mut byte = 0x5au8;
    let valid_mut = ptr::from_mut(&mut byte).cast::<c_void>();
    let valid_const = ptr::from_ref(&byte).cast::<c_void>();
    let dangling_mut = ptr::dangling_mut::<u8>().cast::<c_void>();
    let dangling_const = ptr::dangling::<u8>().cast::<c_void>();

    // SAFETY: zero-length `_mi_memcpy` and `_mi_memset` must not dereference
    // either pointer, allowing null or dangling inputs per their contract.
    unsafe {
        assert_eq!(super::_mi_memcpy(ptr::null_mut(), ptr::null(), 0), ptr::null_mut());
        assert_eq!(super::_mi_memcpy(valid_mut, ptr::null(), 0), valid_mut);
        assert_eq!(super::_mi_memcpy(ptr::null_mut(), valid_const, 0), ptr::null_mut());
        assert_eq!(super::_mi_memcpy(dangling_mut, dangling_const, 0), dangling_mut);
        super::_mi_memset(ptr::null_mut(), 0xaa, 0);
        super::_mi_memset(dangling_mut, 0xaa, 0);
    }
    assert_eq!(byte, 0x5a);
}

#[test]
fn prop_memcpy_and_memset_preserve_neighbors_across_sizes_and_alignments() {
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    let mut rng = StdRng::seed_from_u64(0xC091_0001);
    let mut src_buf = [0u8; 320];
    let mut dst_buf = [0u8; 320];

    for case in 0..64u8 {
        let len = match case % 8 {
            0 => 0,
            1 => 1,
            2 => 7,
            3 => 16,
            4 => 63,
            5 => 128,
            _ => rng.gen_range(0..=257),
        };
        let src_off = rng.gen_range(0..32);
        let dst_off = rng.gen_range(0..32);
        let fill = rng.r#gen::<u8>();
        let sentinel = fill.wrapping_add(0x55);

        for (i, b) in src_buf.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(31).wrapping_add(case);
        }
        dst_buf.fill(sentinel);

        // SAFETY: `src_off + len <= 320` and `dst_off + len <= 320`, and the
        // two stack buffers are disjoint.
        unsafe {
            super::_mi_memset(dst_buf.as_mut_ptr().add(dst_off).cast(), fill as i32, len);
        }
        assert!(dst_buf[..dst_off].iter().all(|&b| b == sentinel));
        assert!(dst_buf[dst_off..dst_off + len].iter().all(|&b| b == fill));
        assert!(dst_buf[dst_off + len..].iter().all(|&b| b == sentinel));

        // SAFETY: as above.
        let ret = unsafe {
            super::_mi_memcpy(
                dst_buf.as_mut_ptr().add(dst_off).cast(),
                src_buf.as_ptr().add(src_off).cast(),
                len,
            )
        };
        assert_eq!(ret, unsafe { dst_buf.as_mut_ptr().add(dst_off).cast() });
        assert!(dst_buf[..dst_off].iter().all(|&b| b == sentinel));
        assert_eq!(
            &dst_buf[dst_off..dst_off + len],
            &src_buf[src_off..src_off + len]
        );
        assert!(dst_buf[dst_off + len..].iter().all(|&b| b == sentinel));
    }
}

#[test]
fn prop_table_or_inline_element_selects_table_or_inline_slice() {
    use core::mem::offset_of;
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    #[repr(C, align(64))]
    struct Header {
        tag: usize,
        table: *mut u8,
        pad: [u8; 48],
    }

    const ELEMENT_SIZE: usize = 24;
    const SHIFT: u32 = 6; // 64-byte inline stride

    #[repr(C, align(64))]
    struct Backing([u8; 64 * 16]);

    let mut backing = Backing([0u8; 64 * 16]);
    let mut external = [0u8; ELEMENT_SIZE * 16];
    let base = backing.0.as_mut_ptr();
    let table_ptr = external.as_mut_ptr();
    let mut rng = StdRng::seed_from_u64(0x7AB1_E001);

    // Inline mode: `table` is null.
    // SAFETY: `backing` is aligned and large enough for `Header` at offset 0.
    unsafe {
        base.cast::<Header>().write(Header {
            tag: 1,
            table: ptr::null_mut(),
            pad: [0; 48],
        });
    }
    for _ in 0..32 {
        let index = rng.gen_range(0..16);
        // SAFETY: `index << SHIFT` stays within `backing`.
        let got = unsafe {
            super::table_or_inline_element::<{ offset_of!(Header, table) }, ELEMENT_SIZE, SHIFT>(
                base, index,
            )
        };
        assert_eq!(got, unsafe { base.add(index << SHIFT) });
    }

    // Separate-table mode: `table` points to `external`.
    // SAFETY: `table_ptr` points to `16 * ELEMENT_SIZE` bytes.
    unsafe {
        (*base.cast::<Header>()).table = table_ptr;
    }
    for _ in 0..32 {
        let index = rng.gen_range(0..16);
        // SAFETY: `index * ELEMENT_SIZE` stays within `external`.
        let got = unsafe {
            super::table_or_inline_element::<{ offset_of!(Header, table) }, ELEMENT_SIZE, SHIFT>(
                base, index,
            )
        };
        assert_eq!(got, unsafe { table_ptr.add(index * ELEMENT_SIZE) });
    }
}

#[cfg(all(unix, not(miri), not(mi_pal = "hooks")))]
#[test]
fn out_stderr_preserves_errno_even_when_write_fails() {
    // Isolate FD 2 manipulation in a subprocess so parallel unit tests in the
    // parent process never observe a closed or replaced stderr descriptor.
    const CHILD_ENV: &str = "RIMALLOC_OUT_STDERR_ERRNO_CHILD";
    if std::env::var_os(CHILD_ENV).is_some() {
        // SAFETY: this child process runs only this single-threaded check.
        unsafe {
            assert_eq!(libc::close(2), 0);
            *super::backend::sys::errno_location() = 42;
            super::_mi_prim_out_stderr(c"errno-check".as_ptr());
            let after = *super::backend::sys::errno_location();
            *super::backend::sys::errno_location() = 0;
            assert_eq!(after, 42, "out_stderr clobbered thread errno");
        }
        return;
    }

    let exe = std::env::current_exe().expect("test executable path");
    let status = std::process::Command::new(exe)
        .env(CHILD_ENV, "1")
        .args([
            "--exact",
            "pal::tests::out_stderr_preserves_errno_even_when_write_fails",
            "--nocapture",
        ])
        .status()
        .expect("spawn child test");
    assert!(status.success(), "child process failed: {status}");
}

#[cfg(all(unix, not(miri), not(mi_pal = "hooks")))]
#[test]
fn decommit_failure_does_not_report_needs_recommit() {
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    let mut needs_recommit = true;
    // Unaligned address (1 byte into a page) makes `madvise` fail with EINVAL
    // without touching any valid mapping.
    let invalid = ptr::without_provenance_mut::<c_void>(page + 1);
    // SAFETY: testing error path of `_mi_prim_decommit` on an invalid unaligned
    // address; `needs_recommit` is writable.
    let err = unsafe { super::_mi_prim_decommit(invalid, page, &mut needs_recommit) };
    assert_ne!(err, 0, "unaligned decommit must fail");
    assert!(
        !needs_recommit,
        "failed decommit must not report needs_recommit=true"
    );
}
