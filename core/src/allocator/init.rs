//! Global / thread initialization

mod subproc;
mod thread;
mod tls;
use core::any::TypeId;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};

use crate::allocator::config::{BIN_COUNT, BIN_FULL, BIN_HUGE};
use crate::allocator::heap::{HeapMeta, HeapPtr, Subproc};
use crate::allocator::options::{self, warning_message};
use crate::allocator::os;
use crate::allocator::page::{PageQueue, PageQueueKind, bins::bin_block_size_const, empty_page};
use crate::allocator::page_map;
use crate::allocator::scalar::PageFullRetain;
use crate::allocator::stats;
use crate::allocator::thread_heap::{StaticThreadHeap, ThreadHeap, ThreadHeapPtr, Tld};
use crate::allocator::thread_local;
use crate::internal::atomic::{ReentrantOnce, SyncCell, SyncSentinel};
use crate::internal::random::RandomCtx;
use crate::pal::{Memory as _, Pal, Services as _, Threads as _};
pub(crate) use subproc::{
    current as current_subproc, heap_main, heap_main_ptr, heap_main_stats, subproc_stats,
    visit_heaps,
};
pub use thread::{
    default_safe as default_theap_safe, done as thread_done, init as thread_init,
    main_safe as main_theap_safe,
};
pub use tls::{
    default_theap, empty_theap, main_theap_tls_peek, main_theap_tls_set, theap_cached_set,
    thread_id, thread_is_initialized,
};

static PROCESS_INIT: ReentrantOnce = ReentrantOnce::new();
static OPTIONS_POST_INIT: ReentrantOnce = ReentrantOnce::new();
static MAIN_THREAD_ID: AtomicUsize = AtomicUsize::new(0);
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
    pub static THEAP_EMPTY: SyncSentinel<ThreadHeap> = SyncSentinel::new(ThreadHeap::new_static(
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

const PAL_UNBOUND: u8 = 0;
const PAL_BINDING: u8 = 1;
const PAL_BOUND: u8 = 2;

static BOUND_PAL_STATE: AtomicU8 = AtomicU8::new(PAL_UNBOUND);
static BOUND_PAL: SyncCell<Option<TypeId>> = SyncCell::new(None);

/// Binds `P` if no platform is bound yet; one is when this returns.
#[cold]
#[inline(never)]
fn bind_pal_slow<P: Pal>() {
    loop {
        match BOUND_PAL_STATE.compare_exchange(
            PAL_UNBOUND,
            PAL_BINDING,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {
                // SAFETY: exclusive ownership of `BOUND_PAL` while state == `PAL_BINDING`.
                unsafe {
                    *BOUND_PAL.as_ptr() = Some(TypeId::of::<P>());
                }
                BOUND_PAL_STATE.store(PAL_BOUND, Ordering::Release);
                return;
            }
            Err(PAL_BOUND) => return,
            Err(_) => P::Threads::yield_now(),
        }
    }
}

/// Enforces `Pal` obligation 11: at most one `Pal` type is used in a process.
/// Lock-free and safe to call before `PROCESS_INIT` touches any `LockWord`.
///
/// Process initialization calls it, and so does every public entry point that
/// can reach shared state without initializing: thread exit and fork directly,
/// configuration, statistics and collection through [`prepare`]. The allocation
/// and free paths of a thread that is already initialized are not checked:
/// there the obligation rests on the embedder alone.
#[inline]
pub(crate) fn check_bound_pal<P: Pal>() {
    if BOUND_PAL_STATE.load(Ordering::Acquire) != PAL_BOUND {
        bind_pal_slow::<P>();
    }
    // SAFETY: `BOUND_PAL` is written once before `PAL_BOUND` is published
    // with `Release`, and never mutated after.
    if unsafe { *BOUND_PAL.as_ptr() } != Some(TypeId::of::<P>()) {
        P::Services::abort();
    }
}

/// Loads what the rest of the allocator reads without asking the platform: the
/// options and the memory configuration.
#[inline]
fn load_facts<P: Pal>() {
    options::load::<P>();
    let _ = os::load_mem_config::<P>();
}

/// What a public entry point does first if it reads shared state but does not
/// need an initialized process.
#[inline]
pub(crate) fn prepare<P: Pal>() {
    check_bound_pal::<P>();
    load_facts::<P>();
}

#[inline]
pub(crate) fn is_process_initialized() -> bool {
    PROCESS_INIT.is_done()
}

#[inline(never)]
pub fn current_thread_id<P: Pal>() -> usize {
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
pub fn is_preloading() -> bool {
    OS_PRELOADING.load(Ordering::Relaxed)
}

fn init_main_heap<P: Pal>() {
    static HEAP_MAIN_INIT: ReentrantOnce = ReentrantOnce::new();
    HEAP_MAIN_INIT.call_once::<P>(|| {
        options::load::<P>();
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
            subproc::main_init::<P>();
            stats::init::<P>();
            os::init::<P>();
            init_main_heap::<P>();
            // With no page allocator the page map is carved from the first
            // donated region, when one arrives.
            if P::Memory::SOURCE.has_os_alloc() {
                let _ = page_map::init::<P>();
            }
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
/// `HostHooks::random_after_init` is set).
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
pub unsafe fn process_init<P: Pal>() {
    // Before the first atomic read-modify-write: a build that uses an
    // instruction this CPU lacks stops here with a message, not on a fault.
    if let Some(message) = (P::HOSTED.missing_cpu_feature)() {
        P::Services::write_stderr(message.as_bytes());
        P::Services::abort();
    }
    check_bound_pal::<P>();
    #[cfg(debug_assertions)]
    crate::internal::install_debug_fail_handler(options::debug_assert_fail_handler::<P>);
    #[cfg(rimalloc_model_trace)]
    crate::internal::install_trace_thread_id(current_thread_id::<P>);
    OS_PRELOADING.store(false, Ordering::Relaxed);
    load_facts::<P>();
    unsafe { process_init_inner::<P>() };
    init_main_heap::<P>();
    OPTIONS_POST_INIT.call_once::<P>(options::post_init::<P>);
    // SAFETY: `process_init_inner()` initialized `theap_main` above.
    unsafe { reinit_main_random_if_weak::<P>() };
    // Registered after initialization: registration may allocate.
    // Backends that coordinate fork quiescence externally (such as macOS zone
    // interposition) or have no fork (Miri, bare-metal) leave the default no-op.
    static FORK_HANDLERS_REGISTERED: AtomicBool = AtomicBool::new(false);
    if !FORK_HANDLERS_REGISTERED.swap(true, Ordering::AcqRel) {
        (P::HOSTED.register_fork_handlers)(
            crate::internal::atomic::fork_prepare::<P>,
            crate::internal::atomic::fork_reopen,
            crate::internal::atomic::fork_reopen,
        );
    }
}

/// How an interposed C allocation entry point is served.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterposedAlloc {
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

pub fn interposed_alloc() -> InterposedAlloc {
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
pub unsafe fn process_done<P: Pal>() {
    if !PROCESS_INIT.is_done() {
        return;
    }
    if PROCESS_DONE.swap(true, Ordering::AcqRel) {
        return;
    }

    unsafe {
        let destroy_on_exit = options::destroy_on_exit();
        if destroy_on_exit {
            thread_local::done::<P>();
            (P::HOSTED.remove_exit_hook)();
            subproc::unsafe_destroy_all::<P>();
        }
        // Destroying the heaps folds their counters into the static main
        // heap's, which outlives them; fold those into the subprocess either
        // way, so that the exit statistics include them.
        heap_main::<P>().merge_stats_to_subproc();
        if options::show_stats() || options::verbose() {
            stats::print_subproc::<P>();
        }
        // Only release process-wide TLS keys/indices when the caller opted into
        // destructive teardown; during normal exit detached threads and later
        // destructors may still invoke the allocator.
        if destroy_on_exit {
            (P::HOSTED.release_thread_slots)();
        }
        OS_PRELOADING.store(true, Ordering::Release);
    }
}

pub(crate) use crate::internal::atomic::{fork_prepare, fork_reopen};

#[cfg(test)]
pub(crate) mod tests {
    use crate::allocator::thread_heap::ThreadHeapPtr;
    use crate::test_pal::TestPal as P;

    /// The command that runs only the test with this full path, in a process of
    /// its own, with `marker` set to `value` in its environment.
    pub(crate) fn child_command(marker: &str, value: &str, test: &str) -> std::process::Command {
        let mut command = std::process::Command::new(std::env::current_exe().expect("test binary"));
        command.env(marker, value).args(["--exact", test]);
        command
    }

    /// Reruns the test with this full path in a process of its own, with `marker`
    /// and `envs` set in its environment, and returns whether this is that process.
    pub(crate) fn is_child_running(marker: &str, test: &str, envs: &[(&str, &str)]) -> bool {
        if std::env::var_os(marker).is_some() {
            return true;
        }
        let status = child_command(marker, "1", test)
            .envs(envs.iter().copied())
            .status()
            .expect("spawn test child");
        assert!(status.success(), "{test} child failed: {status}");
        false
    }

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
            let retain = crate::allocator::options::thread_heap_policy().page_full_retain();
            assert_eq!(
                ThreadHeapPtr::new_unchecked(theap)
                    .as_ref()
                    .page_full_retain(),
                retain
            );
        }
    }

    /// Each way of reaching shared state through a second `Pal` type aborts,
    /// and the same calls through the bound type do not.
    #[cfg(all(unix, not(miri)))]
    #[test]
    fn second_pal_in_same_process_aborts() {
        use crate::pal::Pal;
        use crate::test_pal::{StdMemory, TestPalWith};
        use crate::{Allocator, Config, Stats};
        use std::os::unix::process::ExitStatusExt;

        /// Another type than `P`, though it behaves the same.
        type SecondPal = TestPalWith<StdMemory, true>;

        fn scenario<Q: Pal>(name: &str) {
            match name {
                "init" => Allocator::<Q>::new().init(),
                "config-set" => Config::<Q>::set_purge_delay_ms(Config::<P>::purge_delay_ms()),
                "config-get" => drop(Config::<Q>::show_errors()),
                "reserve" => drop(Config::<Q>::reserve_os_memory(0, false, false)),
                "stats" => drop(Stats::capture::<Q>()),
                "collect" => Allocator::<Q>::new().collect(false),
                // SAFETY: this thread holds no heap references.
                "thread-exit" => unsafe { Allocator::<Q>::new().thread_exit() },
                other => panic!("unknown scenario {other}"),
            }
        }
        const SCENARIOS: [&str; 7] = [
            "init",
            "config-set",
            "config-get",
            "reserve",
            "stats",
            "collect",
            "thread-exit",
        ];

        const CHILD_ENV: &str = "RIMALLOC_TEST_SECOND_PAL_CHILD";
        if let Some(child) = std::env::var_os(CHILD_ENV) {
            let child = child.into_string().expect("scenario name");
            let (pal, name) = child.split_once(':').expect("pal:scenario");
            // Bind `P` through a configuration call alone, before any
            // process initialization.
            Config::<P>::set_show_errors(false);
            match pal {
                "same" => scenario::<P>(name),
                "second" => scenario::<SecondPal>(name),
                other => panic!("unknown pal {other}"),
            }
            return;
        }

        let run = |pal: &str, name: &str| {
            const TEST: &str = "allocator::init::tests::second_pal_in_same_process_aborts";
            child_command(CHILD_ENV, &format!("{pal}:{name}"), TEST)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .expect("spawn child")
        };
        for name in SCENARIOS {
            let same = run("same", name);
            assert!(same.success(), "{name} through the bound Pal: {same}");
            let second = run("second", name);
            assert_eq!(
                second.signal(),
                Some(libc::SIGABRT),
                "{name} through a second Pal type must abort, got {second}"
            );
        }
    }
}
