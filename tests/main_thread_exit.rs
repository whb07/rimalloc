//! The main thread exits with `pthread_exit` while the process lives on, and
//! another library's thread-specific destructor allocates on it after the
//! allocator has released the thread.
//!
//! Built without the test harness and without Rust's `main` wrapper: glibc
//! exits a thread by unwinding its stack, which must not pass through the
//! wrapper's panic catch.

#![cfg_attr(unix, no_main)]

#[cfg(not(unix))]
fn main() {}

#[cfg(unix)]
mod unix {
    use core::alloc::Layout;
    use core::ffi::{c_char, c_int, c_void};
    use core::ptr::NonNull;
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use rimalloc::Rimalloc;

    unsafe extern "C-unwind" {
        fn pthread_exit(value: *mut c_void) -> !;
    }

    /// Rounds of destructor calls the "other library" asks for. The second
    /// one runs after the allocator's own destructor whatever the order of
    /// the two keys.
    const ROUNDS: usize = 2;

    static KEY: AtomicUsize = AtomicUsize::new(0);
    static ROUNDS_RUN: AtomicUsize = AtomicUsize::new(0);
    static ALLOCATION_FAILED: AtomicBool = AtomicBool::new(false);

    /// Allocates, as a library releasing its per-thread state may.
    unsafe extern "C" fn other_library_destructor(value: *mut c_void) {
        let layout = Layout::from_size_align(128, 8).unwrap();
        match Rimalloc.allocate(layout) {
            Ok(slice) => {
                // SAFETY: the block is written within its size and freed once.
                unsafe {
                    let p = slice.as_ptr().cast::<u8>();
                    p.write_bytes(0x5a, 128);
                    Rimalloc.deallocate(slice.cast(), layout);
                }
            }
            Err(_) => {
                ALLOCATION_FAILED.store(true, Ordering::Relaxed);
            }
        }
        if ROUNDS_RUN.fetch_add(1, Ordering::Release) + 1 < ROUNDS {
            // A value left in the key has the destructor called again.
            // SAFETY: the key is the live one this destructor belongs to.
            unsafe {
                libc::pthread_setspecific(KEY.load(Ordering::Relaxed) as libc::pthread_key_t, value)
            };
        }
    }

    /// Runs on after the main thread has gone, and ends the process.
    fn worker(from_main: usize) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while ROUNDS_RUN.load(Ordering::Acquire) < ROUNDS {
            if Instant::now() > deadline {
                eprintln!("the destructor on the exiting main thread did not finish");
                std::process::exit(1);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        if ALLOCATION_FAILED.load(Ordering::Relaxed) {
            eprintln!("an allocation on the exiting main thread failed");
            std::process::exit(1);
        }
        // A block the main thread made outlives it and is freed here.
        let layout = Layout::from_size_align(4096, 8).unwrap();
        let from_main = NonNull::new(from_main as *mut u8).unwrap();
        // SAFETY: the block is live, 4096 bytes, and freed once.
        unsafe {
            let intact = core::slice::from_raw_parts(from_main.as_ptr(), 4096)
                .iter()
                .all(|byte| *byte == 0x11);
            if !intact {
                eprintln!("a block of the exited main thread was overwritten");
                std::process::exit(1);
            }
            Rimalloc.deallocate(from_main, layout);
        }
        println!("ok: the main thread exited and its destructors allocated {ROUNDS} times");
        std::process::exit(0);
    }

    #[unsafe(no_mangle)]
    extern "C-unwind" fn main(_argc: c_int, _argv: *const *const c_char) -> c_int {
        // Static aarch64 musl links libc before the compiler runtime, whose
        // atomics setup needs `getauxval`. Rust's `main` wrapper normally
        // refers to it first; without the wrapper this call does.
        #[cfg(all(target_arch = "aarch64", target_env = "musl"))]
        // SAFETY: `getauxval` takes a scalar key.
        assert_ne!(unsafe { libc::getauxval(libc::AT_PAGESZ) }, 0);

        let layout = Layout::from_size_align(4096, 8).unwrap();
        let slice = Rimalloc.allocate(layout).expect("main allocation");
        // SAFETY: the block is written within its size; the worker frees it.
        let from_main = unsafe {
            let p = slice.as_ptr().cast::<u8>();
            p.write_bytes(0x11, 4096);
            p as usize
        };

        let mut key: libc::pthread_key_t = 0;
        // SAFETY: `key` is writable and the destructor has the required ABI;
        // any nonnull value arms it for this thread.
        unsafe {
            assert_eq!(
                libc::pthread_key_create(&raw mut key, Some(other_library_destructor)),
                0
            );
            KEY.store(key as usize, Ordering::Relaxed);
            assert_eq!(
                libc::pthread_setspecific(key, core::ptr::dangling::<c_void>()),
                0
            );
        }

        // Detached: nothing with a destructor is left on this stack.
        drop(std::thread::spawn(move || worker(from_main)));

        // SAFETY: no frame below this call has anything to drop.
        unsafe { pthread_exit(core::ptr::null_mut()) }
    }
}
