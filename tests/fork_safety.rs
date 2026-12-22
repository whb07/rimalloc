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

/// Creates and drops a heap, taking the heap-list and page locks that the child
/// below needs as well.
fn churn_heap() {
    let heap = Heap::new().expect("heap");
    let layout = Layout::from_size_align(64, 8).unwrap();
    let block = heap.allocate(layout).expect("heap alloc");
    // SAFETY: `block` belongs to `heap` and is freed once.
    unsafe { heap.deallocate(block.cast(), layout) };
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

/// Property regression for concurrent `fork_prepare` serialization and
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
                        // Repeatedly enters `SubprocPtr::try_purge_arenas` / `PURGE_GUARD`.
                        Rimalloc.collect(true);
                    }
                }
            })
        })
        .collect();

    // Two threads fork concurrently to stress `FORK_OWNER` serialization in `fork_prepare`.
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

/// Fork while worker threads hold live allocations, then start threads in the
/// child, free the parent's blocks from them, and allocate again.
///
/// The allocator's thread id is the thread's control-block address, and a C
/// library may give a child thread the control block of a parent thread that
/// does not exist in the child. Such a thread finds the vanished thread's
/// pages marked as its own. The child therefore hands each thread that reused
/// an id the blocks of exactly the thread whose id it reused, so that this
/// aliasing is exercised whenever the platform produces it, and reports how
/// many ids were reused. The parent workers are idle at the fork: a worker
/// interrupted in the middle of a local list update is not covered here.
#[test]
fn forked_child_spawning_threads_and_freeing_parent_blocks() {
    use std::sync::mpsc;
    use std::sync::{Barrier, Mutex};

    // In a process of its own: `std` holds a lock while a thread starts or
    // exits, and a child forked while another test's thread does so could
    // never start a thread.
    const ALONE: &str = "FORK_SAFETY_TEST_ALONE";
    if std::env::var_os(ALONE).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture"])
            .arg("forked_child_spawning_threads_and_freeing_parent_blocks")
            .env(ALONE, "1")
            .status()
            .expect("run this test alone");
        assert!(status.success(), "{status}");
        return;
    }

    const WORKERS: usize = 8;
    const BLOCKS_PER_WORKER: usize = 64;
    let layout = Layout::from_size_align(64, 8).unwrap();
    let thread_id = || unsafe { libc::pthread_self() } as usize;

    let ready = Arc::new(Barrier::new(WORKERS + 1));
    let done = Arc::new(AtomicBool::new(false));
    /// A parent worker's thread id and the blocks it holds.
    type WorkerBlocks = (usize, Vec<usize>);
    let by_worker: Arc<Mutex<Vec<WorkerBlocks>>> = Arc::new(Mutex::new(Vec::new()));

    let workers: Vec<_> = (0..WORKERS)
        .map(|w| {
            let ready = Arc::clone(&ready);
            let done = Arc::clone(&done);
            let by_worker = Arc::clone(&by_worker);
            thread::spawn(move || {
                let mut local = Vec::with_capacity(BLOCKS_PER_WORKER);
                for i in 0..BLOCKS_PER_WORKER {
                    let blk = Rimalloc.allocate(layout).expect("parent worker alloc");
                    unsafe {
                        blk.as_ptr()
                            .cast::<u8>()
                            .write_bytes(((w * 17 + i) & 0xff) as u8, 64);
                    }
                    local.push(blk.as_ptr().cast::<u8>() as usize);
                }
                by_worker.lock().unwrap().push((thread_id(), local.clone()));
                ready.wait();
                // Keep thread alive (holding its thread heap and TCB) while parent forks.
                while !done.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(1));
                }
                for addr in local {
                    unsafe {
                        Rimalloc
                            .deallocate(core::ptr::NonNull::new(addr as *mut u8).unwrap(), layout);
                    }
                }
            })
        })
        .collect();

    ready.wait();

    // Snapshot before the fork so the child does not touch the Mutex.
    let parent_blocks: Vec<WorkerBlocks> = by_worker.lock().unwrap().clone();
    assert_eq!(parent_blocks.len(), WORKERS);

    let mut report = [0 as libc::c_int; 2];
    // SAFETY: `report` receives two descriptors.
    assert_eq!(unsafe { libc::pipe(report.as_mut_ptr()) }, 0);

    // SAFETY: child spawns threads, frees parent blocks, allocates, and calls `_exit`.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork failed");
    if pid == 0 {
        // Each child thread reports its id and is given a parent worker's
        // blocks: its namesake's if it reused an id, any other otherwise.
        let (to_main, ids) = mpsc::channel::<(usize, usize)>();
        let mut assignments = Vec::new();
        let mut child_threads = Vec::new();
        for index in 0..WORKERS {
            let to_main = to_main.clone();
            let (assign, assigned) = mpsc::channel::<Vec<usize>>();
            assignments.push(assign);
            child_threads.push(thread::spawn(move || {
                // Allocate first so the child thread initializes its own thread heap.
                let mut mine = Vec::with_capacity(32);
                for i in 0..32u8 {
                    let b = Rimalloc.allocate(layout).expect("child worker alloc");
                    unsafe { b.as_ptr().cast::<u8>().write_bytes(0x5A ^ i, 64) };
                    mine.push(b.cast::<u8>());
                }
                to_main.send((index, thread_id())).unwrap();
                let addrs = assigned.recv().unwrap();
                // Free the vanished parent worker's blocks from the new child thread.
                for addr in &addrs {
                    unsafe {
                        Rimalloc
                            .deallocate(core::ptr::NonNull::new(*addr as *mut u8).unwrap(), layout);
                    }
                }
                // Allocate the same size again: this reuses the pages just
                // emptied, which must not hand out a block twice.
                let mut again = Vec::with_capacity(addrs.len());
                for i in 0..addrs.len() {
                    let b = Rimalloc.allocate(layout).expect("child realloc");
                    unsafe { b.as_ptr().cast::<u8>().write_bytes(0xC3 ^ (i as u8), 64) };
                    again.push(b.cast::<u8>());
                }
                // Verify every block of ours is untouched and free them.
                for (pattern, blocks) in [(0x5Au8, mine), (0xC3u8, again)] {
                    for (i, ptr) in blocks.into_iter().enumerate() {
                        let bytes = unsafe { core::slice::from_raw_parts(ptr.as_ptr(), 64) };
                        if !bytes.iter().all(|&b| b == (pattern ^ (i as u8))) {
                            unsafe { libc::_exit(2) };
                        }
                        unsafe { Rimalloc.deallocate(ptr, layout) };
                    }
                }
            }));
        }
        let mut child_ids = [0usize; WORKERS];
        for _ in 0..WORKERS {
            let (index, id) = ids.recv().unwrap();
            child_ids[index] = id;
        }
        let mut remaining: Vec<Option<WorkerBlocks>> =
            parent_blocks.into_iter().map(Some).collect();
        let mut handed: Vec<Option<Vec<usize>>> = vec![None; WORKERS];
        let mut reused: u8 = 0;
        for (index, id) in child_ids.iter().enumerate() {
            if let Some(slot) = remaining
                .iter_mut()
                .find(|slot| slot.as_ref().is_some_and(|(parent, _)| parent == id))
            {
                handed[index] = slot.take().map(|(_, blocks)| blocks);
                reused += 1;
            }
        }
        let mut rest = remaining.into_iter().flatten().map(|(_, blocks)| blocks);
        for (index, assign) in assignments.into_iter().enumerate() {
            let blocks = handed[index].take().or_else(|| rest.next()).unwrap();
            assign.send(blocks).unwrap();
        }
        for h in child_threads {
            if h.join().is_err() {
                unsafe { libc::_exit(3) };
            }
        }
        Rimalloc.collect(true);
        // SAFETY: one byte from a live buffer to the pipe's write end.
        unsafe {
            libc::write(report[1], core::ptr::addr_of!(reused).cast(), 1);
            libc::_exit(0);
        }
    }

    let status = wait_with_timeout(pid, Duration::from_secs(10));
    done.store(true, Ordering::Release);
    for w in workers {
        w.join().unwrap();
    }
    let Some(status) = status else {
        unsafe {
            libc::kill(pid, libc::SIGKILL);
            libc::waitpid(pid, std::ptr::null_mut(), 0);
        }
        panic!("forked child spawning threads and freeing parent blocks deadlocked");
    };
    assert!(
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
        "child failed with status {status:#x}"
    );
    let mut reused = 0u8;
    // SAFETY: the child wrote one byte before exiting with status 0; closing
    // the write end first makes a missing byte an end-of-file, not a hang.
    unsafe {
        libc::close(report[1]);
        assert_eq!(
            libc::read(report[0], core::ptr::addr_of_mut!(reused).cast(), 1),
            1
        );
        libc::close(report[0]);
    }
    eprintln!("fork: {reused} of {WORKERS} child threads reused a vanished thread's id");
}
