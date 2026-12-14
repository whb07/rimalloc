//! A fork must not hand the child an allocator lock held by a thread that does
//! not exist in the child.
#![cfg(all(unix, not(miri)))]

use core::alloc::Layout;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use rimalloc::{Heap, Rimalloc};

/// Creates and abandons a heap with a live block, taking the heap-list and page
/// locks that the child below needs as well.
fn churn_heap() {
    let heap = Heap::new().expect("heap");
    let layout = Layout::from_size_align(64, 8).unwrap();
    let block = heap.allocate(layout).expect("heap alloc");
    // SAFETY: `block` belongs to `heap` and is freed once.
    unsafe { heap.deallocate(block.cast(), layout) };
    heap.abandon();
}

fn wait_with_timeout(pid: libc::pid_t, timeout: Duration) -> Option<libc::c_int> {
    let start = Instant::now();
    loop {
        let mut status = 0;
        // SAFETY: `pid` is a child of this process and `status` is writable.
        let waited = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if waited == pid {
            return Some(status);
        }
        assert_eq!(waited, 0, "waitpid failed");
        if start.elapsed() > timeout {
            return None;
        }
        thread::sleep(Duration::from_millis(1));
    }
}

/// Forks, runs `child_work` followed by `_exit(0)` in the child, and returns
/// `true` if the child exited cleanly before `timeout` (killing it otherwise).
fn fork_and_wait(timeout: Duration, child_work: fn()) -> bool {
    // SAFETY: the child calls only `child_work` (allocator primitives) and `_exit`.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork failed");
    if pid == 0 {
        child_work();
        // SAFETY: terminates the child without running the parent's exit handlers.
        unsafe { libc::_exit(0) };
    }
    match wait_with_timeout(pid, timeout) {
        Some(status) => {
            assert!(
                libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
                "child failed with status {status:#x}"
            );
            true
        }
        None => {
            // SAFETY: `pid` is a child of this process.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, std::ptr::null_mut(), 0);
            }
            false
        }
    }
}

#[test]
fn forked_child_can_allocate_while_parent_threads_hold_locks() {
    let stop = Arc::new(AtomicBool::new(false));
    let workers: Vec<_> = (0..4)
        .map(|_| {
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    churn_heap();
                }
            })
        })
        .collect();

    let mut hung = 0;
    for _ in 0..200 {
        if !fork_and_wait(Duration::from_secs(5), churn_heap) {
            hung += 1;
        }
    }

    stop.store(true, Ordering::Relaxed);
    for worker in workers {
        worker.join().unwrap();
    }
    assert_eq!(
        hung, 0,
        "{hung} forked children blocked on an inherited allocator lock"
    );
}

/// Property regression for concurrent `_mi_fork_prepare` serialization and
/// `PURGE_GUARD` quiescence across `fork()` while threads allocate and purge.
#[test]
fn prop_concurrent_fork_and_purge_never_deadlocks() {
    fn child_alloc_and_collect() {
        let layout = Layout::from_size_align(256, 8).unwrap();
        let slice = Rimalloc.allocate(layout).expect("child alloc");
        // SAFETY: allocation is owned by the child and freed once before collecting.
        unsafe { Rimalloc.deallocate(slice.cast(), layout) };
        // Must not block on a stuck `PURGE_GUARD` inherited from parent.
        Rimalloc.collect(true);
    }

    let stop = Arc::new(AtomicBool::new(false));
    let workers: Vec<_> = (0..4u64)
        .map(|seed| {
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                let mut rng = StdRng::seed_from_u64(0xF02C_0001 ^ seed);
                while !stop.load(Ordering::Relaxed) {
                    let size = 1usize << rng.gen_range(5..=14);
                    let layout = Layout::from_size_align(size, 8).unwrap();
                    let slice = Rimalloc.allocate(layout).expect("worker alloc");
                    // SAFETY: allocation is owned by this worker and freed once.
                    unsafe { Rimalloc.deallocate(slice.cast(), layout) };
                    if rng.gen_bool(0.25) {
                        // Repeatedly enters `mi_arenas_try_purge` / `PURGE_GUARD`.
                        Rimalloc.collect(true);
                    }
                }
            })
        })
        .collect();

    // Two threads fork concurrently to stress `FORK_OWNER` serialization in `_mi_fork_prepare`.
    let forker_handles: [_; 2] = core::array::from_fn(|_| {
        thread::spawn(|| {
            let mut hung = 0usize;
            for _ in 0..24 {
                if !fork_and_wait(Duration::from_secs(5), child_alloc_and_collect) {
                    hung += 1;
                }
            }
            hung
        })
    });

    let total_hung: usize = forker_handles.into_iter().map(|h| h.join().unwrap()).sum();
    stop.store(true, Ordering::Relaxed);
    for worker in workers {
        worker.join().unwrap();
    }
    assert_eq!(
        total_hung, 0,
        "{total_hung} forked children deadlocked under concurrent fork+purge"
    );
}
