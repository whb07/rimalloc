use std::sync::{Arc, Barrier};
use std::thread;

use rimalloc::raw::{
    mi_free, mi_heap_destroy, mi_heap_malloc, mi_heap_new, mi_malloc, mi_process_init,
    mi_thread_done, mi_thread_init,
};
#[cfg(all(unix, not(miri)))]
use rimalloc::raw::{
    mi_subproc_add_current_thread, mi_subproc_destroy, mi_subproc_id_t, mi_subproc_new,
};

#[test]
fn concurrent_thread_heap_creation_and_teardown() {
    unsafe { mi_process_init() };
    const THREADS: usize = 8;
    const CYCLES: usize = 256;
    let start = Arc::new(Barrier::new(THREADS));
    let workers: Vec<_> = (0..THREADS)
        .map(|id| {
            let start = Arc::clone(&start);
            thread::spawn(move || {
                start.wait();
                for cycle in 0..CYCLES {
                    let size = 64 + (id + cycle) % 64;
                    // SAFETY: each allocation remains owned by this worker,
                    // is accessed within its requested size, and is freed once.
                    // Initialization and teardown affect only this worker.
                    unsafe {
                        mi_thread_init();
                        let p = mi_malloc(size).cast::<u8>();
                        assert!(!p.is_null());
                        p.write_bytes(0xa5, size);
                        assert_eq!(*p.add(size - 1), 0xa5);
                        mi_free(p.cast());
                        mi_thread_done();
                    }
                }
                // Mix explicit teardown at exit with automatic teardown after
                // reinitialization while other workers reuse heap metadata.
                if id % 2 == 0 {
                    unsafe { mi_thread_init() };
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
}

#[test]
fn concurrent_heap_destroy_and_thread_exit_no_deadlock() {
    unsafe { mi_process_init() };
    for _ in 0..32 {
        // SAFETY: `heap` is created by `mi_heap_new`, shared as an opaque pointer
        // across workers that finish before teardown synchronization, and destroyed
        // concurrently while workers tear down their thread heaps.
        let heap = unsafe { mi_heap_new() };
        assert!(!heap.is_null());
        let heap_addr = heap as usize;
        let ready = Arc::new(Barrier::new(5));
        let workers: Vec<_> = (0..4)
            .map(|_| {
                let ready = Arc::clone(&ready);
                thread::spawn(move || {
                    let heap = heap_addr as *mut rimalloc::raw::mi_heap_t;
                    // SAFETY: `heap` stays valid until after `ready.wait()`.
                    unsafe {
                        let p = mi_heap_malloc(heap, 64);
                        assert!(!p.is_null());
                        mi_free(p);
                    }
                    ready.wait();
                    // Thread exits immediately here, racing `theaps_done` with `mi_heap_destroy`.
                })
            })
            .collect();
        ready.wait();
        unsafe { mi_heap_destroy(heap) };
        for worker in workers {
            worker.join().unwrap();
        }
    }
}

/// A thread that joined a subprocess created by `mi_subproc_new` must be able
/// to exit: such a subprocess has no main heap for thread teardown to charge.
/// The workers are raw pthreads so that no Rust runtime teardown frees memory
/// of the main subprocess on a thread that has left it.
#[cfg(all(unix, not(miri)))]
#[test]
fn thread_in_custom_subprocess_exits_cleanly() {
    extern "C" fn worker(arg: *mut libc::c_void) -> *mut libc::c_void {
        // SAFETY: `arg` points to the spawner's subprocess id, which outlives
        // this thread; the allocation is owned here and freed once.
        unsafe {
            mi_subproc_add_current_thread(*arg.cast::<mi_subproc_id_t>());
            let p = mi_malloc(64).cast::<u8>();
            if p.is_null() {
                return std::ptr::null_mut();
            }
            p.write_bytes(0x5a, 64);
            mi_free(p.cast());
        }
        arg
    }

    unsafe { mi_process_init() };
    let mut subproc = unsafe { mi_subproc_new() };
    let arg = (&raw mut subproc).cast::<libc::c_void>();
    for _ in 0..8 {
        // SAFETY: `worker` matches the pthread start signature, `subproc` stays
        // live until the join returns, and the zeroed handle is written by
        // `pthread_create` before it is read.
        unsafe {
            let mut thread: libc::pthread_t = std::mem::zeroed();
            assert_eq!(
                libc::pthread_create(&mut thread, std::ptr::null(), worker, arg),
                0
            );
            let mut result = std::ptr::null_mut();
            assert_eq!(libc::pthread_join(thread, &mut result), 0);
            assert_eq!(result, arg, "worker failed to allocate");
        }
    }
    // SAFETY: every thread that joined `subproc` has exited.
    unsafe { mi_subproc_destroy(subproc) };
}
