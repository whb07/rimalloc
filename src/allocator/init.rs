//! Global / thread initialization

mod subproc;
mod thread;
mod tls;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};

#[cfg(feature = "guarded")]
use crate::allocator::alloc::GuardedSampler;
use crate::allocator::arena::ARENA_SLICE_SIZE;
use crate::allocator::block::AtomicThreadFree;
use crate::allocator::config::{BIN_COUNT, BIN_FULL, BIN_HUGE, MAX_ARENAS, PAGES_DIRECT};
use crate::allocator::heap::{HeapMeta, HeapPtr, Subproc};
use crate::allocator::memid::MemId;
use crate::allocator::options::{self, OptionId, warning_message};
use crate::allocator::os;
use crate::allocator::page::{
    AtomicPageThreadId, Page, PageKeysSlot, PagePtr, PageQueue, PageQueueKind,
    bins::bin_block_size_const,
};
use crate::allocator::page_map;
use crate::allocator::scalar::{AtomicPurgeExpire, NumaNode, PageFullRetain};
#[cfg(rimalloc_os_process)]
use crate::allocator::stats;
use crate::allocator::stats::{AtomicStats, LocalStats};
use crate::allocator::thread_heap::{ThreadHeap, ThreadHeapPtr, Tld};
#[cfg(rimalloc_os_process)]
use crate::allocator::thread_local;
use crate::internal::atomic::{AllocLock, ReentrantOnce, SyncCell, SyncSentinel};
use crate::internal::random::RandomCtx;
pub(crate) use subproc::{
    current_ptr as current_subproc, heap_main, heap_main_stats, subproc_stats, visit_heaps,
};
pub(crate) use thread::{
    default_safe as default_theap_safe, done as thread_done, init as thread_init,
    main_safe as main_theap_safe,
};
pub(crate) use tls::{
    default_theap, empty_theap, main_theap_tls_peek, main_theap_tls_set, theap_cached_set,
    thread_is_initialized,
};

const fn empty_queue(kind: PageQueueKind) -> PageQueue {
    PageQueue {
        first: ptr::null_mut(),
        last: ptr::null_mut(),
        count: 0,
        kind,
    }
}

static PROCESS_INIT: ReentrantOnce = ReentrantOnce::new();
static OPTIONS_POST_INIT: ReentrantOnce = ReentrantOnce::new();
static MAIN_THREAD_ID: AtomicUsize = AtomicUsize::new(0);
#[cfg(rimalloc_os_process)]
static PROCESS_DONE: AtomicBool = AtomicBool::new(false);
static OS_PRELOADING: AtomicBool = AtomicBool::new(true);
crate::pal::elf_hidden_static! {
    static SUBPROC_MAIN: SyncCell<Subproc> = SyncCell::new(Subproc {
        arena_count: AtomicUsize::new(0),
        arenas: [const { AtomicPtr::new(ptr::null_mut()) }; MAX_ARENAS],
        arena_reserve_lock: AllocLock::new(),
        purge_expire: AtomicPurgeExpire::unscheduled(),
        heaps: ptr::null_mut(),
        heaps_lock: AllocLock::new(),
        thread_total_count: AtomicUsize::new(1),
        heap_count: AtomicUsize::new(0),
        heap_total_count: AtomicUsize::new(0),
        stats: AtomicStats::new(),
    });
}

static TLD_EMPTY: SyncSentinel<Tld> = SyncSentinel::new(Tld {
    thread_id: 0,
    thread_seq: 0,
    numa_node: NumaNode::Node(0),
    subproc: ptr::addr_of!(SUBPROC_MAIN).cast::<Subproc>().cast_mut(),
    theaps: ptr::null_mut(),
    theaps_lock: AllocLock::new(),
    is_in_threadpool: false,
    memid: MemId::static_mem(),
});

static TLD_MAIN: SyncCell<Tld> = SyncCell::new(Tld {
    thread_id: 0,
    thread_seq: 0,
    numa_node: NumaNode::Node(0),
    subproc: ptr::addr_of!(SUBPROC_MAIN).cast::<Subproc>().cast_mut(),
    theaps: ptr::addr_of!(THEAP_MAIN).cast::<ThreadHeap>().cast_mut(),
    theaps_lock: AllocLock::new(),
    is_in_threadpool: false,
    memid: MemId::static_mem(),
});

static PAGE_EMPTY: SyncSentinel<Page> = SyncSentinel::new(Page {
    xthread_id: AtomicPageThreadId::new(0),
    free: ptr::null_mut(),
    used: 0,
    capacity: 0,
    reserved: 0,
    retire_expire: 0,
    free_is_zero: false,
    local_free: ptr::null_mut(),
    xthread_free: AtomicThreadFree::empty(),
    block_size: 0,
    start: ptr::null_mut(),
    keys: PageKeysSlot::ZERO,
    theap: ptr::null_mut(),
    heap: ptr::null_mut(),
    next: ptr::null_mut(),
    prev: ptr::null_mut(),
    slice_committed: ARENA_SLICE_SIZE,
    memid: MemId::static_mem(),
});

const fn empty_page_ptr() -> *mut Page {
    PAGE_EMPTY.as_ptr()
}

/// Returns the stable address of the statically initialized empty-page sentinel.
#[inline(always)]
pub(crate) fn empty_page() -> PagePtr {
    // SAFETY: `PAGE_EMPTY` has static storage, a stable nonnull address, and the
    // initialized empty-page sentinel representation required by direct-cache slots.
    unsafe { PagePtr::new_unchecked(PAGE_EMPTY.as_ptr()) }
}

pub(crate) const fn small_pages_empty() -> [*mut Page; PAGES_DIRECT] {
    [empty_page_ptr(); PAGES_DIRECT]
}

pub(crate) const fn page_queues_empty() -> [PageQueue; BIN_COUNT] {
    let mut queues = [empty_queue(PageQueueKind::Full); BIN_COUNT];
    let mut i = 0;
    while i < BIN_HUGE {
        let block_size = bin_block_size_const(i);
        let kind = match PageQueueKind::normal(block_size) {
            Some(kind) => kind,
            None => unreachable!(),
        };
        queues[i] = empty_queue(kind);
        i += 1;
    }
    queues[BIN_HUGE] = empty_queue(PageQueueKind::Huge);
    queues[BIN_FULL] = empty_queue(PageQueueKind::Full);
    queues
}

crate::pal::elf_hidden_static! {
    pub(crate) static THEAP_EMPTY: SyncSentinel<ThreadHeap> = SyncSentinel::new(ThreadHeap {
        tld: AtomicPtr::new(TLD_EMPTY.as_ptr()),
        heap: AtomicPtr::new(ptr::null_mut()),
        refcount: AtomicUsize::new(1),
        random: RandomCtx::EMPTY,
        page_count: 0,
        page_retired_min: BIN_FULL,
        page_retired_max: 0,
        generic_count: 0,
        generic_collect_count: 0,
        tnext: ptr::null_mut(),
        tprev: ptr::null_mut(),
        hnext: ptr::null_mut(),
        hprev: ptr::null_mut(),
        page_full_retain: PageFullRetain::NONE,
        allow_page_reclaim: false,
        allow_page_abandon: true,
        #[cfg(feature = "guarded")]
        guarded: GuardedSampler::DISABLED,
        pages_free_direct: small_pages_empty(),
        pages: page_queues_empty(),
        memid: MemId::static_mem(),
        stats: LocalStats::new(),
    });
}

static THEAP_MAIN: SyncCell<ThreadHeap> = SyncCell::new(ThreadHeap {
    tld: AtomicPtr::new(ptr::addr_of!(TLD_MAIN).cast::<Tld>().cast_mut()),
    heap: AtomicPtr::new(ptr::addr_of!(HEAP_MAIN).cast::<HeapMeta>().cast_mut()),
    refcount: AtomicUsize::new(1),
    random: RandomCtx::MAIN_INIT,
    page_count: 0,
    page_retired_min: BIN_FULL,
    page_retired_max: 0,
    generic_count: 0,
    generic_collect_count: 0,
    tnext: ptr::null_mut(),
    tprev: ptr::null_mut(),
    hnext: ptr::null_mut(),
    hprev: ptr::null_mut(),
    page_full_retain: PageFullRetain::DEFAULT_MAIN,
    allow_page_reclaim: true,
    allow_page_abandon: true,
    #[cfg(feature = "guarded")]
    guarded: GuardedSampler::DISABLED,
    pages_free_direct: small_pages_empty(),
    pages: page_queues_empty(),
    memid: MemId::static_mem(),
    stats: LocalStats::new(),
});

static HEAP_MAIN: SyncCell<HeapMeta> = SyncCell::new(HeapMeta {
    subproc: ptr::null_mut(),
    heap_seq: 0,
    next: ptr::null_mut(),
    prev: ptr::null_mut(),
    theap: None,
    theaps: ptr::null_mut(),
    theaps_lock: AllocLock::new(),
    abandoned_count: [const { AtomicUsize::new(0) }; BIN_COUNT],
    os_abandoned_pages: ptr::null_mut(),
    os_abandoned_pages_lock: AllocLock::new(),
    arena_pages: [const { AtomicPtr::new(ptr::null_mut()) }; MAX_ARENAS],
    arena_pages_lock: AllocLock::new(),
    stats: AtomicStats::new(),
});

static PROCESS_INITIALIZED: AtomicBool = AtomicBool::new(false);

#[inline(never)]
pub(crate) fn current_thread_id() -> usize {
    tls::current_thread_id()
}

#[inline(always)]
fn is_main_thread_fast() -> bool {
    let main_tid = MAIN_THREAD_ID.load(Ordering::Acquire);
    main_tid == 0 || main_tid == tls::current_thread_id()
}

#[inline(never)]
pub(crate) fn is_main_thread() -> bool {
    is_main_thread_fast()
}

#[inline(never)]
pub(crate) fn is_preloading() -> bool {
    OS_PRELOADING.load(Ordering::Relaxed)
}

fn init_main_heap() {
    static HEAP_MAIN_INIT: ReentrantOnce = ReentrantOnce::new();
    HEAP_MAIN_INIT.call_once(|| {
        // SAFETY: serialized one-time initialization of the static main heap
        // before any concurrent caller observes `HEAP_MAIN_INIT` as complete.
        unsafe {
            let heap = HeapPtr::new_unchecked(HEAP_MAIN.as_ptr());
            heap.set_theaps_head(THEAP_MAIN.as_ptr());
            thread::theap_main_init();
            subproc::main_init();
            thread::tld_main_init();

            heap.set_subproc(subproc::main_addr());
        }
    });
}

unsafe fn process_init_inner() {
    PROCESS_INIT.call_once(|| {
        unsafe {
            PROCESS_INITIALIZED.store(true, Ordering::Release);
            subproc::main_init();
            #[cfg(rimalloc_os_process)]
            stats::init();
            os::init();
            if !crate::pal::os_alloc_available() {
                // Nothing to ask for memory: serve only from what was donated.
                OptionId::DisallowOsAlloc.enable();
            }
            init_main_heap();
            // With no page allocator the page map is carved from the first
            // donated region, when one arrives.
            if crate::pal::os_alloc_available() {
                let _ = page_map::init();
            }
            crate::pal::tls_process_init();
            crate::pal::thread_exit_hook_install();
            // `thread::init_default()` assigns the static `theap_main` when this
            // thread owns `tld_main`, or allocates an ordinary TLD/theap if
            // another thread claimed `init_main_heap()` first.
            if !thread_is_initialized() && thread::init_default().is_some() {
                heap_main_stats().threads.increase(1);
            }
        }
    });
}

static MAIN_RANDOM_REINIT: ReentrantOnce = ReentrantOnce::new();

/// Reseeds `theap_main.random` once using the platform's cryptographic entropy
/// source after process initialization finishes (needed on platforms where
/// `RANDOM_BUF_DURING_HEAP_INIT` is false).
///
/// Only the main thread reseeds, since it alone uses `theap_main.random`.
///
/// # Safety
///
/// Must be called after `process_init_inner()` has initialized `theap_main`.
unsafe fn reinit_main_random_if_weak() {
    // SAFETY: `THEAP_MAIN` is a live `'static` `SyncCell`.
    let theap = unsafe { ThreadHeapPtr::new_unchecked(THEAP_MAIN.as_ptr()) };
    if MAIN_RANDOM_REINIT.is_done() || !is_main_thread_fast() || !unsafe { theap.is_initialized() }
    {
        return;
    }
    MAIN_RANDOM_REINIT.call_once(|| {
        // SAFETY: only the main thread reaches this once-block, after
        // `THEAP_MAIN` is initialized, so mutating `THEAP_MAIN.random` cannot
        // race with concurrent worker threads.
        unsafe {
            if !(*theap.random_ptr()).reinit_if_weak() {
                warning_message(format_args!("unable to use secure randomness\n"));
            }
        }
    });
}

/// # Safety
/// Process-global initialization entry point (also invoked by the loader attach hook).
#[inline(never)]
pub(crate) unsafe fn process_init() {
    OS_PRELOADING.store(false, Ordering::Relaxed);
    unsafe { process_init_inner() };
    init_main_heap();
    OPTIONS_POST_INIT.call_once(options::post_init);
    // SAFETY: `process_init_inner()` initialized `theap_main` above.
    unsafe { reinit_main_random_if_weak() };
    // Registered after initialization: registration may allocate.
    // On macOS interposition builds, libmalloc drives fork quiescence in
    // subsystem order through the zone introspection hooks (`force_lock`, `force_unlock`, `reinit_lock`)
    // instead of `pthread_atfork` (which would run ahead of `libobjc`/`dyld`).
    if cfg!(not(rimalloc_osx_interpose)) {
        static FORK_HANDLERS_REGISTERED: AtomicBool = AtomicBool::new(false);
        if !FORK_HANDLERS_REGISTERED.swap(true, Ordering::AcqRel) {
            crate::pal::register_fork_handlers(
                crate::internal::atomic::fork_prepare,
                crate::internal::atomic::fork_reopen,
                crate::internal::atomic::fork_reopen,
            );
        }
    }
}

#[cfg(rimalloc_os_process)]
#[inline(never)]
pub(crate) unsafe fn auto_process_done() {
    if OptionId::DestroyOnExit.get() > 1 {
        return;
    }
    unsafe { process_done() };
}

/// How an interposed C allocation entry point is served.
#[cfg(all(
    rimalloc_os_process,
    any(test, all(rimalloc_export_libc_aliases, not(rimalloc_c_malloc_fast)))
))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InterposedAlloc {
    /// By the allocator. This includes the time after an ordinary process
    /// teardown, which leaves it working for the threads and destructors that
    /// outlive it.
    Allocator,
    /// The loader has not attached the process yet: by the bootstrap
    /// allocator, which needs no thread-local storage, and by the allocator
    /// only once that is full.
    BeforeAttach,
    /// A teardown destroyed the heaps (`destroy_on_exit`): by the bootstrap
    /// allocator only.
    AfterDestroy,
}

#[cfg(all(
    rimalloc_os_process,
    any(test, all(rimalloc_export_libc_aliases, not(rimalloc_c_malloc_fast)))
))]
pub(crate) fn interposed_alloc() -> InterposedAlloc {
    if !OS_PRELOADING.load(Ordering::Relaxed) {
        InterposedAlloc::Allocator
    } else {
        // Pairs with `OS_PRELOADING.store(true, Ordering::Release)` in `process_done`
        // so `PROCESS_DONE` and `SUBPROC_MAIN_DESTROYED` written earlier are visible.
        let _ = OS_PRELOADING.load(Ordering::Acquire);
        if !PROCESS_DONE.load(Ordering::Acquire) {
            InterposedAlloc::BeforeAttach
        } else if subproc::main_destroyed() {
            InterposedAlloc::AfterDestroy
        } else {
            InterposedAlloc::Allocator
        }
    }
}

/// # Safety
/// Public C ABI wrapper for process-global teardown.
#[cfg(rimalloc_os_process)]
pub(crate) unsafe fn process_done() {
    if !PROCESS_INITIALIZED.load(Ordering::Acquire) {
        return;
    }
    if PROCESS_DONE.swap(true, Ordering::AcqRel) {
        return;
    }

    unsafe {
        let destroy_on_exit = OptionId::DestroyOnExit.is_enabled();
        if destroy_on_exit {
            thread_local::done();
            crate::pal::thread_exit_hook_remove();
            subproc::unsafe_destroy_all();
        }
        // Destroying the heaps folds their counters into the static main
        // heap's, which outlives them; fold those into the subprocess either
        // way, so that the exit statistics include them.
        heap_main().merge_stats_to_subproc();
        if OptionId::ShowStats.is_enabled() || OptionId::Verbose.is_enabled() {
            stats::print_subproc();
        }
        // Only release process-wide TLS keys/indices when the caller opted into
        // destructive teardown; during normal exit detached threads and later
        // destructors may still invoke the allocator.
        if destroy_on_exit {
            crate::pal::tls_process_done();
        }
        OS_PRELOADING.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    #[cfg(all(target_os = "linux", not(rimalloc_pal = "hooks")))]
    #[test]
    fn process_init_initializes_large_page_config() {
        unsafe { super::process_init() };
        assert!(crate::allocator::os::can_use_large_page(1 << 30, 2 << 20));
    }

    /// Reruns the named test of this module in a process of its own, with
    /// `marker` set in its environment, and returns whether this is that process.
    #[cfg(rimalloc_os_process)]
    fn is_child_running(marker: &str, test: &str) -> bool {
        if std::env::var_os(marker).is_some() {
            return true;
        }
        let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .env(marker, "1")
            .args(["--exact", &std::format!("allocator::init::tests::{test}")])
            .status()
            .expect("spawn test child");
        assert!(status.success(), "{test} child failed: {status}");
        false
    }

    #[cfg(rimalloc_os_process)]
    #[test]
    fn interposed_allocation_uses_the_allocator_after_an_ordinary_teardown() {
        use super::{InterposedAlloc, interposed_alloc};
        const TEST: &str = "interposed_allocation_uses_the_allocator_after_an_ordinary_teardown";
        if !is_child_running("RIMALLOC_TEST_AFTER_DONE_CHILD", TEST) {
            return;
        }
        unsafe {
            super::process_init();
            assert_eq!(interposed_alloc(), InterposedAlloc::Allocator);
            let before = crate::allocator::alloc::malloc(64);
            assert!(!before.is_null());
            super::process_done();
            assert_eq!(interposed_alloc(), InterposedAlloc::Allocator);
            // Far more blocks than the bootstrap allocator has slots.
            let mut blocks = [core::ptr::null_mut(); 1024];
            for block in &mut blocks {
                *block = crate::allocator::alloc::malloc(256);
                assert!(!block.is_null());
            }
            for block in blocks {
                crate::allocator::free::free(block);
            }
            crate::allocator::free::free(before);
        }
    }

    #[cfg(all(unix, rimalloc_os_process))]
    #[test]
    fn interposed_allocation_uses_only_the_bootstrap_after_a_destroying_teardown() {
        use super::{InterposedAlloc, interposed_alloc};
        const TEST: &str =
            "interposed_allocation_uses_only_the_bootstrap_after_a_destroying_teardown";
        if !is_child_running("RIMALLOC_TEST_AFTER_DESTROY_CHILD", TEST) {
            return;
        }
        unsafe {
            super::process_init();
            let mut options = crate::allocator::options::OptionOverrides::lock();
            options.set_enabled(crate::allocator::options::OptionId::DestroyOnExit, true);
            super::process_done();
            let state = interposed_alloc();
            // The heaps are gone, and with them anything this process had
            // allocated from them: leave without running any more of it.
            libc::_exit(if state == InterposedAlloc::AfterDestroy {
                0
            } else {
                1
            });
        }
    }

    /// The main theap's one-time initialization runs: options apply to it and its
    /// random generator is seeded.
    #[test]
    fn main_theap_initialization_applies_options_and_random() {
        unsafe { super::process_init() };
        // SAFETY: process initialization has completed; these reads observe settled fields.
        unsafe {
            let theap = super::THEAP_MAIN.as_ptr();
            assert!((*theap).memid.is_static());
            assert!((*theap).random.is_initialized());
            let retain =
                crate::allocator::policy::CompatPolicy::thread_heap_policy().page_full_retain();
            assert_eq!((*theap).page_full_retain, retain);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_theap_main_tls_is_thread_local() {
        let previous = super::main_theap_tls_peek();
        let marker = super::empty_theap();
        let marker_addr = marker.as_ptr() as usize;

        super::main_theap_tls_set(Some(marker));
        assert_eq!(super::main_theap_tls_peek(), Some(marker));

        let child = std::thread::spawn(move || {
            let marker = crate::allocator::thread_heap::ThreadHeapPtr::new(
                marker_addr as *mut crate::allocator::thread_heap::ThreadHeap,
            );
            let before = super::main_theap_tls_peek().map_or(0, |theap| theap.as_ptr() as usize);
            super::main_theap_tls_set(marker);
            let after = super::main_theap_tls_peek().map_or(0, |theap| theap.as_ptr() as usize);
            super::main_theap_tls_set(None);
            (before, after)
        })
        .join()
        .unwrap_or((usize::MAX, usize::MAX));

        assert_ne!(child.0, marker_addr);
        assert_eq!(child.1, marker_addr);
        assert_eq!(super::main_theap_tls_peek(), Some(marker));

        super::main_theap_tls_set(previous);
    }
}
