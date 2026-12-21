//! Global / thread initialization

mod subproc;
mod thread;
mod tls;
use core::any::TypeId;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::allocator::config::{BIN_COUNT, BIN_FULL, BIN_HUGE};
use crate::allocator::heap::{HeapMeta, HeapPtr, Subproc};
use crate::allocator::options::{self, warning_message};
use crate::allocator::os;
use crate::allocator::page::{PageQueue, PageQueueKind, bins::bin_block_size_const, empty_page};
use crate::allocator::page_map;
use crate::allocator::scalar::PageFullRetain;
#[cfg(rimalloc_os_process)]
use crate::allocator::stats;
use crate::allocator::thread_heap::{StaticThreadHeap, ThreadHeap, ThreadHeapPtr, Tld};
#[cfg(rimalloc_os_process)]
use crate::allocator::thread_local;
use crate::internal::atomic::{ReentrantOnce, SyncCell, SyncSentinel};
use crate::internal::random::RandomCtx;
use crate::pal::{Memory as _, Pal, Services as _, Threads as _, Tls as _};
pub(crate) use subproc::{
    current as current_subproc, heap_main, heap_main_ptr, heap_main_stats, subproc_stats,
    visit_heaps,
};
pub(crate) use thread::{
    default_safe as default_theap_safe, done as thread_done, init as thread_init,
    main_safe as main_theap_safe,
};
pub(crate) use tls::{
    default_theap, empty_theap, main_theap_tls_peek, main_theap_tls_set, theap_cached_set,
    thread_id, thread_is_initialized,
};

static PROCESS_INIT: ReentrantOnce = ReentrantOnce::new();
static OPTIONS_POST_INIT: ReentrantOnce = ReentrantOnce::new();
static MAIN_THREAD_ID: AtomicUsize = AtomicUsize::new(0);
#[cfg(rimalloc_os_process)]
static PROCESS_DONE: AtomicBool = AtomicBool::new(false);
static OS_PRELOADING: AtomicBool = AtomicBool::new(true);
crate::pal::elf_hidden_static! {
    pub(crate) static SUBPROC_MAIN: SyncCell<Subproc> = SyncCell::new(Subproc::new_main());
}

/// Addresses of the statics that point at each other.
const fn static_addr<T>(cell: *mut T) -> NonNull<T> {
    // SAFETY: the address of a static is never null.
    unsafe { NonNull::new_unchecked(cell) }
}

static TLD_EMPTY: SyncSentinel<Tld> = SyncSentinel::new(Tld::new_static(
    static_addr(ptr::addr_of!(SUBPROC_MAIN).cast::<Subproc>().cast_mut()),
    None,
));

static TLD_MAIN: SyncCell<Tld> = SyncCell::new(Tld::new_static(
    static_addr(ptr::addr_of!(SUBPROC_MAIN).cast::<Subproc>().cast_mut()),
    Some(static_addr(
        ptr::addr_of!(THEAP_MAIN).cast::<ThreadHeap>().cast_mut(),
    )),
));

pub(crate) const fn page_queues_empty() -> [PageQueue; BIN_COUNT] {
    let mut queues = [const { PageQueue::empty(PageQueueKind::Full) }; BIN_COUNT];
    let mut i = 0;
    while i < BIN_HUGE {
        let block_size = bin_block_size_const(i);
        let kind = match PageQueueKind::normal(block_size) {
            Some(kind) => kind,
            None => unreachable!(),
        };
        queues[i] = PageQueue::empty(kind);
        i += 1;
    }
    queues[BIN_HUGE] = PageQueue::empty(PageQueueKind::Huge);
    queues[BIN_FULL] = PageQueue::empty(PageQueueKind::Full);
    queues
}

crate::pal::elf_hidden_static! {
    pub(crate) static THEAP_EMPTY: SyncSentinel<ThreadHeap> = SyncSentinel::new(ThreadHeap::new_static(
        StaticThreadHeap {
            tld: static_addr(TLD_EMPTY.as_ptr()),
            heap: None,
            random: RandomCtx::EMPTY,
            page_full_retain: PageFullRetain::NONE,
        },
        empty_page().as_non_null(),
    ));
}

static THEAP_MAIN: SyncCell<ThreadHeap> = SyncCell::new(ThreadHeap::new_static(
    StaticThreadHeap {
        tld: static_addr(ptr::addr_of!(TLD_MAIN).cast::<Tld>().cast_mut()),
        heap: Some(static_addr(
            ptr::addr_of!(HEAP_MAIN).cast::<HeapMeta>().cast_mut(),
        )),
        random: RandomCtx::MAIN_INIT,
        page_full_retain: PageFullRetain::NONE,
    },
    empty_page().as_non_null(),
));

static HEAP_MAIN: SyncCell<HeapMeta> = SyncCell::new(HeapMeta::new_main(static_addr(
    ptr::addr_of!(SUBPROC_MAIN).cast::<Subproc>().cast_mut(),
)));

static PROCESS_INITIALIZED: AtomicBool = AtomicBool::new(false);
static BOUND_PAL_READY: AtomicBool = AtomicBool::new(false);
static BOUND_PAL: SyncCell<Option<TypeId>> = SyncCell::new(None);

/// Enforces `Pal` obligation 11: at most one `Pal` type is used in a process.
#[inline]
pub(crate) fn check_bound_pal<P: Pal>() {
    if BOUND_PAL_READY.load(Ordering::Acquire) {
        // SAFETY: `BOUND_PAL` is written once inside `PROCESS_INIT` before
        // `BOUND_PAL_READY` is published with `Release`, and never mutated after.
        if unsafe { *BOUND_PAL.as_ptr() } != Some(TypeId::of::<P>()) {
            P::Services::abort();
        }
    }
}

fn bind_pal<P: Pal>() {
    // SAFETY: called strictly once inside `PROCESS_INIT.call_once::<P>` before
    // `BOUND_PAL_READY` is stored with `Release`.
    unsafe {
        *BOUND_PAL.as_ptr() = Some(TypeId::of::<P>());
    }
    BOUND_PAL_READY.store(true, Ordering::Release);
}

#[inline]
pub(crate) fn is_process_initialized() -> bool {
    PROCESS_INITIALIZED.load(Ordering::Acquire)
}

#[inline(never)]
pub(crate) fn current_thread_id<P: Pal>() -> usize {
    tls::current_thread_id::<P>()
}

#[inline(always)]
pub(crate) fn is_main_thread_tid(tid: usize) -> bool {
    let main_tid = MAIN_THREAD_ID.load(Ordering::Acquire);
    main_tid == 0 || main_tid == tid
}

#[inline(always)]
fn is_main_thread_fast<P: Pal>() -> bool {
    is_main_thread_tid(tls::current_thread_id::<P>())
}

#[inline(never)]
pub(crate) fn is_preloading() -> bool {
    OS_PRELOADING.load(Ordering::Relaxed)
}

fn init_main_heap<P: Pal>() {
    static HEAP_MAIN_INIT: ReentrantOnce = ReentrantOnce::new();
    HEAP_MAIN_INIT.call_once::<P>(|| {
        // SAFETY: serialized one-time initialization of the static main heap
        // before any concurrent caller observes `HEAP_MAIN_INIT` as complete.
        unsafe {
            let heap = HeapPtr::new_unchecked(HEAP_MAIN.as_ptr());
            let _ = heap
                .as_ref()
                .thread_heaps_list()
                .lock::<P>()
                .push_front(ThreadHeapPtr::new_unchecked(THEAP_MAIN.as_ptr()).as_non_null());
            thread::theap_main_init::<P>();
            subproc::main_init::<P>();
            thread::tld_main_init::<P>();
        }
    });
}

unsafe fn process_init_inner<P: Pal>() {
    PROCESS_INIT.call_once::<P>(|| {
        unsafe {
            bind_pal::<P>();
            PROCESS_INITIALIZED.store(true, Ordering::Release);
            subproc::main_init::<P>();
            #[cfg(rimalloc_os_process)]
            stats::init::<P>();
            os::init::<P>();
            init_main_heap::<P>();
            // With no page allocator the page map is carved from the first
            // donated region, when one arrives.
            if P::Memory::os_alloc_available_runtime() {
                let _ = page_map::init::<P>();
            }
            P::Tls::process_init();
            unsafe extern "C" fn thread_done_cb<P: Pal>(token: *mut core::ffi::c_void) {
                if !token.is_null() {
                    // SAFETY: `token` was armed by `ThreadHeapPtr::set_as_default`.
                    unsafe { thread_done::<P>(token.cast::<ThreadHeap>()) };
                }
            }
            P::Threads::exit_hook_install(thread_done_cb::<P>);
            // `thread::init_default()` assigns the static `theap_main` when this
            // thread owns `tld_main`, or allocates an ordinary TLD/theap if
            // another thread claimed `init_main_heap()` first.
            if !thread_is_initialized::<P>() && thread::init_default::<P>().is_some() {
                heap_main_stats::<P>().threads.increase(1);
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
unsafe fn reinit_main_random_if_weak<P: Pal>() {
    // SAFETY: `THEAP_MAIN` is a live `'static` `SyncCell`.
    let theap = unsafe { ThreadHeapPtr::new_unchecked(THEAP_MAIN.as_ptr()) };
    if MAIN_RANDOM_REINIT.is_done()
        || !is_main_thread_fast::<P>()
        || !unsafe { theap.as_ref().is_initialized() }
    {
        return;
    }
    MAIN_RANDOM_REINIT.call_once::<P>(|| {
        // SAFETY: only the main thread reaches this once-block, after
        // `THEAP_MAIN` is initialized, so mutating `THEAP_MAIN.random` cannot
        // race with concurrent worker threads.
        unsafe {
            if !(*theap.as_ref().random_ptr()).reinit_if_weak::<P>() {
                warning_message::<P>(format_args!("unable to use secure randomness\n"));
            }
        }
    });
}

/// # Safety
/// Process-global initialization entry point (also invoked by the loader attach hook).
#[inline(never)]
pub(crate) unsafe fn process_init<P: Pal>() {
    check_bound_pal::<P>();
    #[cfg(debug_assertions)]
    crate::internal::install_debug_fail_handler(options::debug_assert_fail_handler::<P>);
    #[cfg(rimalloc_model_trace)]
    crate::internal::install_trace_thread_id(current_thread_id::<P>);
    // Before the first atomic read-modify-write: a build that uses an
    // instruction this CPU lacks stops here with a message, not on a fault.
    if let Some(message) = P::Services::missing_cpu_feature() {
        P::Services::write_stderr(message.as_bytes());
        P::Services::abort();
    }
    OS_PRELOADING.store(false, Ordering::Relaxed);
    unsafe { process_init_inner::<P>() };
    check_bound_pal::<P>();
    init_main_heap::<P>();
    OPTIONS_POST_INIT.call_once::<P>(options::post_init::<P>);
    // SAFETY: `process_init_inner()` initialized `theap_main` above.
    unsafe { reinit_main_random_if_weak::<P>() };
    // Registered after initialization: registration may allocate.
    // On macOS interposition builds, libmalloc drives fork quiescence in
    // subsystem order through the zone introspection hooks (`force_lock`, `force_unlock`, `reinit_lock`)
    // instead of `pthread_atfork` (which would run ahead of `libobjc`/`dyld`).
    if cfg!(all(not(miri), not(rimalloc_osx_interpose))) {
        static FORK_HANDLERS_REGISTERED: AtomicBool = AtomicBool::new(false);
        if !FORK_HANDLERS_REGISTERED.swap(true, Ordering::AcqRel) {
            P::Services::register_fork_handlers(
                crate::internal::atomic::fork_prepare::<P>,
                crate::internal::atomic::fork_reopen,
                crate::internal::atomic::fork_reopen,
            );
        }
    }
}

/// How an interposed C allocation entry point is served.
#[cfg(all(
    rimalloc_os_process,
    any(test, all(rimalloc_export_libc_aliases, not(rimalloc_no_bootstrap)))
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
    any(test, all(rimalloc_export_libc_aliases, not(rimalloc_no_bootstrap)))
))]
pub(crate) fn interposed_alloc() -> InterposedAlloc {
    if !OS_PRELOADING.load(Ordering::Relaxed) {
        InterposedAlloc::Allocator
    } else {
        // Pairs with `OS_PRELOADING.store(true, Ordering::Release)` in `process_done`
        // so `PROCESS_DONE` and `SUBPROC_MAIN_DESTROYED` written earlier are visible.
        core::sync::atomic::fence(Ordering::Acquire);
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
pub(crate) unsafe fn process_done<P: Pal>() {
    if !PROCESS_INITIALIZED.load(Ordering::Acquire) {
        return;
    }
    if PROCESS_DONE.swap(true, Ordering::AcqRel) {
        return;
    }

    unsafe {
        let destroy_on_exit = options::destroy_on_exit::<P>();
        if destroy_on_exit {
            thread_local::done::<P>();
            P::Threads::exit_hook_remove();
            subproc::unsafe_destroy_all::<P>();
        }
        // Destroying the heaps folds their counters into the static main
        // heap's, which outlives them; fold those into the subprocess either
        // way, so that the exit statistics include them.
        heap_main::<P>().merge_stats_to_subproc();
        if options::show_stats::<P>() || options::verbose::<P>() {
            stats::print_subproc::<P>();
        }
        // Only release process-wide TLS keys/indices when the caller opted into
        // destructive teardown; during normal exit detached threads and later
        // destructors may still invoke the allocator.
        if destroy_on_exit {
            P::Tls::process_done();
        }
        OS_PRELOADING.store(true, Ordering::Release);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use crate::allocator::thread_heap::ThreadHeapPtr;
    use crate::pal::ActivePal as P;

    #[cfg(all(target_os = "linux", not(rimalloc_pal = "hooks")))]
    #[test]
    fn process_init_initializes_large_page_config() {
        unsafe { super::process_init::<P>() };
        assert!(crate::allocator::os::can_use_large_page::<P>(
            1 << 30,
            2 << 20
        ));
    }

    /// Reruns the test with this full path in a process of its own, with `marker`
    /// and `envs` set in its environment, and returns whether this is that process.
    #[cfg(rimalloc_os_process)]
    pub(crate) fn is_child_running(marker: &str, test: &str, envs: &[(&str, &str)]) -> bool {
        if std::env::var_os(marker).is_some() {
            return true;
        }
        let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .env(marker, "1")
            .envs(envs.iter().copied())
            .args(["--exact", test])
            .status()
            .expect("spawn test child");
        assert!(status.success(), "{test} child failed: {status}");
        false
    }

    #[cfg(rimalloc_os_process)]
    #[test]
    fn interposed_allocation_uses_the_allocator_after_an_ordinary_teardown() {
        use super::{InterposedAlloc, interposed_alloc};
        const TEST: &str = "allocator::init::tests::interposed_allocation_uses_the_allocator_after_an_ordinary_teardown";
        if !is_child_running("RIMALLOC_TEST_AFTER_DONE_CHILD", TEST, &[]) {
            return;
        }
        unsafe {
            super::process_init::<P>();
            assert_eq!(interposed_alloc(), InterposedAlloc::Allocator);
            let before = crate::allocator::alloc::malloc::<P>(64);
            assert!(!before.is_null());
            super::process_done::<P>();
            assert_eq!(interposed_alloc(), InterposedAlloc::Allocator);
            // Far more blocks than the bootstrap allocator has slots.
            let mut blocks = [core::ptr::null_mut(); 1024];
            for block in &mut blocks {
                *block = crate::allocator::alloc::malloc::<P>(256);
                assert!(!block.is_null());
            }
            for block in blocks {
                crate::allocator::free::free::<P>(block);
            }
            crate::allocator::free::free::<P>(before);
        }
    }

    #[cfg(all(unix, rimalloc_os_process))]
    #[test]
    fn interposed_allocation_uses_only_the_bootstrap_after_a_destroying_teardown() {
        use super::{InterposedAlloc, interposed_alloc};
        const TEST: &str = "allocator::init::tests::interposed_allocation_uses_only_the_bootstrap_after_a_destroying_teardown";
        if !is_child_running("RIMALLOC_TEST_AFTER_DESTROY_CHILD", TEST, &[]) {
            return;
        }
        unsafe {
            super::process_init::<P>();
            let mut options = crate::allocator::options::OptionOverrides::lock::<P>();
            options.set_enabled::<P>(crate::allocator::options::OptionId::DestroyOnExit, true);
            super::process_done::<P>();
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
        unsafe { super::process_init::<P>() };
        // SAFETY: process initialization has completed; these reads observe settled fields.
        unsafe {
            let theap = super::THEAP_MAIN.as_ptr();
            assert!(
                ThreadHeapPtr::new_unchecked(theap)
                    .as_ref()
                    .memid()
                    .is_static()
            );
            assert!((*ThreadHeapPtr::new_unchecked(theap).as_ref().random_ptr()).is_initialized());
            let retain = crate::allocator::options::thread_heap_policy::<P>().page_full_retain();
            assert_eq!(
                ThreadHeapPtr::new_unchecked(theap)
                    .as_ref()
                    .page_full_retain(),
                retain
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_theap_main_tls_is_thread_local() {
        let previous = super::main_theap_tls_peek::<P>();
        let marker = super::empty_theap();
        let marker_addr = marker.as_ptr() as usize;

        super::main_theap_tls_set::<P>(Some(marker));
        assert_eq!(super::main_theap_tls_peek::<P>(), Some(marker));

        let child = std::thread::spawn(move || {
            let marker = crate::allocator::thread_heap::ThreadHeapPtr::new(
                marker_addr as *mut crate::allocator::thread_heap::ThreadHeap,
            );
            let before =
                super::main_theap_tls_peek::<P>().map_or(0, |theap| theap.as_ptr() as usize);
            super::main_theap_tls_set::<P>(marker);
            let after =
                super::main_theap_tls_peek::<P>().map_or(0, |theap| theap.as_ptr() as usize);
            super::main_theap_tls_set::<P>(None);
            (before, after)
        })
        .join()
        .unwrap_or((usize::MAX, usize::MAX));

        assert_ne!(child.0, marker_addr);
        assert_eq!(child.1, marker_addr);
        assert_eq!(super::main_theap_tls_peek::<P>(), Some(marker));

        super::main_theap_tls_set::<P>(previous);
    }

    #[cfg(all(unix, not(miri)))]
    #[test]
    fn second_pal_in_same_process_aborts() {
        use crate::pal::Pal;

        struct SecondPal;
        // SAFETY: identical behavior to `P`, distinct `TypeId` to exercise the
        // single-PAL-per-process guard.
        unsafe impl Pal for SecondPal {
            type Tls = <P as Pal>::Tls;
            type Memory = <P as Pal>::Memory;
            type Lock = <P as Pal>::Lock;
            type Threads = <P as Pal>::Threads;
            type Services = <P as Pal>::Services;
            const SIMD_ZERO: bool = <P as Pal>::SIMD_ZERO;
        }

        const CHILD_ENV: &str = "RIMALLOC_TEST_SECOND_PAL_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            unsafe {
                super::process_init::<P>();
                super::process_init::<SecondPal>();
            }
            return;
        }

        let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .env(CHILD_ENV, "1")
            .args([
                "--exact",
                "allocator::init::tests::second_pal_in_same_process_aborts",
            ])
            .status()
            .expect("spawn child");
        assert!(
            !status.success(),
            "binding a second Pal type in the same process must abort, got {status}"
        );
    }
}
