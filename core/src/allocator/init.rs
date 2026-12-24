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
pub use thread::{default_safe as default_theap_safe, done as thread_done, init as thread_init};
pub(crate) use tls::default_theap_peek;
pub use tls::{default_theap, empty_theap, theap_cached_set, thread_id, thread_is_initialized};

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

/// Checks `P` against `BOUND_PAL` if a PAL is already published; aborts on
/// mismatch and returns `true` iff `PAL_BOUND` was observed (and matched).
#[inline(always)]
fn verify_if_bound<P: Pal>() -> bool {
    if BOUND_PAL_STATE.load(Ordering::Acquire) != PAL_BOUND {
        return false;
    }
    // SAFETY: `BOUND_PAL` is written once before `PAL_BOUND` is published
    // with `Release`, and never mutated after.
    if unsafe { *BOUND_PAL.as_ptr() } != Some(TypeId::of::<P>()) {
        P::Services::abort();
    }
    true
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
    if !verify_if_bound::<P>() {
        bind_pal_slow::<P>();
        verify_if_bound::<P>();
    }
}

/// Non-blocking, read-only debug check of `Pal` obligation 11 for hot and
/// atomic entry points: never mutates `BOUND_PAL_STATE`, never yields, and
/// compiles to nothing in release builds.
#[inline(always)]
pub(crate) fn debug_assert_bound_pal<P: Pal>() {
    #[cfg(debug_assertions)]
    {
        let _ = verify_if_bound::<P>();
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
            thread::init_default::<P>();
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
    if subproc::main_destroyed() {
        return;
    }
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
            thread_local::thread_done::<P>();
            tls::disarm_current_theap_tls::<P>();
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
        // Only release process-wide TLS keys/indices and divert interposed
        // callers to `AfterDestroy` when the caller opted into destructive
        // teardown; during normal exit detached threads, later destructors,
        // arena growth, purging, and diagnostics keep working normally.
        if destroy_on_exit {
            (P::HOSTED.release_thread_slots)();
            OS_PRELOADING.store(true, Ordering::Release);
        }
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
            assert!(!super::is_preloading());
            let before = crate::allocator::alloc::malloc::<P>(64);
            assert!(!before.is_null());
            super::process_done::<P>();
            assert_eq!(interposed_alloc(), InterposedAlloc::Allocator);
            assert!(
                !super::is_preloading(),
                "ordinary non-destructive teardown must not re-enter preloading mode"
            );
            crate::Allocator::<P>::new().print_stats();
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
                "owns" => drop(Allocator::<Q>::new().owns(core::ptr::null())),
                "good-size" => drop(Allocator::<Q>::new().good_size(64)),
                // SAFETY: this thread holds no heap references.
                "thread-exit" => unsafe { Allocator::<Q>::new().thread_exit() },
                // SAFETY: testing bound-Pal check on fork reopen hooks.
                "fork-parent" => unsafe { Allocator::<Q>::new().fork_parent() },
                // SAFETY: testing bound-Pal check on fork reopen hooks.
                "fork-child" => unsafe { Allocator::<Q>::new().fork_child() },
                other => panic!("unknown scenario {other}"),
            }
        }
        const SCENARIOS: [&str; 11] = [
            "init",
            "config-set",
            "config-get",
            "reserve",
            "stats",
            "collect",
            "owns",
            "good-size",
            "thread-exit",
            "fork-parent",
            "fork-child",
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

    /// Regression (2.3): when a dynamic TLS backend silently drops writes to
    /// `THEAP_DEFAULT`, `init_default` must roll back the freshly allocated
    /// TLD + ThreadHeap instead of leaking metadata and inflating thread stats
    /// on every call.
    #[cfg(all(unix, not(miri)))]
    #[test]
    fn dropped_tls_writes_do_not_leak_thread_heaps() {
        use core::alloc::Layout;
        use core::num::NonZeroUsize;
        use core::sync::atomic::{AtomicBool, Ordering};

        use crate::pal::{Pal, ThreadSlot, Tls};
        use crate::test_pal::{StdMemory, StdServices, TestThreads};
        use crate::{Allocator, Heap, Stats};

        static DROP_DEFAULT: AtomicBool = AtomicBool::new(false);
        static DROP_LOCALS: AtomicBool = AtomicBool::new(false);

        struct DroppingTls;

        // SAFETY: delegates to `TestPal::Tls` except deliberately drops writes
        // to `THEAP_DEFAULT` / `THREAD_LOCALS` while enabled (simulating
        // exhausted dynamic OS TLS slots).
        unsafe impl Tls for DroppingTls {
            fn get<const SLOT: usize>() -> *mut u8 {
                <P as Pal>::Tls::get::<SLOT>()
            }
            fn set<const SLOT: usize>(value: *mut u8) {
                if SLOT == ThreadSlot::THEAP_DEFAULT && DROP_DEFAULT.load(Ordering::Acquire) {
                    return;
                }
                if SLOT == ThreadSlot::THREAD_LOCALS && DROP_LOCALS.load(Ordering::Acquire) {
                    return;
                }
                <P as Pal>::Tls::set::<SLOT>(value);
            }
            fn thread_id() -> NonZeroUsize {
                <P as Pal>::Tls::thread_id()
            }
        }

        struct DropPal;
        // SAFETY: test-only Pal in an isolated child process.
        unsafe impl Pal for DropPal {
            type Tls = DroppingTls;
            type Memory = StdMemory;
            type Lock = crate::parts::SpinLock<TestThreads>;
            type Threads = TestThreads;
            type Services = StdServices;
        }

        const TEST: &str = "allocator::init::tests::dropped_tls_writes_do_not_leak_thread_heaps";
        if !is_child_running("RIMALLOC_TEST_DROP_TLS_CHILD", TEST, &[]) {
            return;
        }

        let alloc = Allocator::<DropPal>::new();
        alloc.init();
        let before = Stats::capture::<DropPal>().active_threads;

        DROP_DEFAULT.store(true, Ordering::Release);
        std::thread::spawn(move || {
            let layout = Layout::from_size_align(64, 8).unwrap();
            for _ in 0..8 {
                assert!(alloc.allocate(layout).is_err());
            }
        })
        .join()
        .expect("worker");
        DROP_DEFAULT.store(false, Ordering::Release);

        assert_eq!(
            Stats::capture::<DropPal>().active_threads,
            before,
            "dropped THEAP_DEFAULT writes must not leak thread heaps or thread stats"
        );

        // Regression (2.1): dropping `THREAD_LOCALS` writes on an already-
        // initialized thread must fail `Heap::allocate` cleanly without
        // panicking debug assertions or leaking `ThreadLocals` / `ThreadHeap`s.
        let heap_a = Heap::<DropPal>::new().expect("heap_a");
        let heap_b = Heap::<DropPal>::new().expect("heap_b");
        let layout = Layout::from_size_align(64, 8).unwrap();
        DROP_LOCALS.store(true, Ordering::Release);
        for _ in 0..4 {
            assert!(heap_a.allocate(layout).is_err());
            assert!(heap_b.allocate(layout).is_err());
        }
        DROP_LOCALS.store(false, Ordering::Release);
        let ok = heap_a
            .allocate(layout)
            .expect("heap_a recovers once TLS accepts writes");
        unsafe { heap_a.deallocate(ok.cast(), layout) };
        drop(heap_a);
        drop(heap_b);
        unsafe { alloc.thread_exit() };
    }

    /// Regression (2.5): setting `RIMALLOC_MAX_VABITS` below the addresses the
    /// OS actually maps must return OOM cleanly rather than aborting on a
    /// debug assertion inside `page_map`.
    #[cfg(all(unix, not(miri)))]
    #[test]
    fn small_max_va_bits_fails_cleanly_without_aborting() {
        use core::alloc::Layout;

        use crate::Allocator;

        const TEST: &str =
            "allocator::init::tests::small_max_va_bits_fails_cleanly_without_aborting";
        if !is_child_running(
            "RIMALLOC_TEST_SMALL_VABITS_CHILD",
            TEST,
            &[("RIMALLOC_MAX_VABITS", "20"), ("RIMALLOC_SHOW_ERRORS", "0")],
        ) {
            return;
        }

        let alloc = Allocator::<P>::new();
        let layout = Layout::from_size_align(64, 8).unwrap();
        assert!(alloc.allocate(layout).is_err());
    }

    /// Regression (4.5): a buggy `Memory::mem_config` that re-enters the
    /// allocator aborts cleanly instead of silently returning `MemConfig::DEFAULT`.
    #[cfg(all(unix, not(miri)))]
    #[test]
    fn reentrant_mem_config_aborts() {
        use crate::pal::{
            CommitOutcome, DecommitOutcome, MemConfig, Memory, MemorySource, OsAlloc,
            OsAllocRequest, OsError, PageAccess,
        };
        use crate::test_pal::TestPalWith;
        use std::os::unix::process::ExitStatusExt;

        struct ReentrantMemory;
        // SAFETY: intentionally violates Obligation 6 in a child process to
        // prove `OnceCell` aborts on same-thread reentrancy.
        unsafe impl Memory for ReentrantMemory {
            const SOURCE: MemorySource = MemorySource::Donated;
            const FOREIGN_POINTERS: bool = true;
            const ADDRESS_BASE: bool = false;
            fn mem_config() -> MemConfig {
                let _ = crate::allocator::os::load_mem_config::<ReentrantPal>();
                MemConfig::DEFAULT
            }
            unsafe fn alloc(_: OsAllocRequest) -> Result<OsAlloc, OsError> {
                Err(OsError::ENOMEM)
            }
            unsafe fn free(_: core::ptr::NonNull<u8>, _: usize) -> Result<(), OsError> {
                Ok(())
            }
            unsafe fn commit(
                _: core::ptr::NonNull<u8>,
                _: usize,
            ) -> Result<CommitOutcome, OsError> {
                Ok(CommitOutcome { is_zero: false })
            }
            unsafe fn decommit(
                _: core::ptr::NonNull<u8>,
                _: usize,
            ) -> Result<DecommitOutcome, OsError> {
                Ok(DecommitOutcome {
                    needs_recommit: false,
                })
            }
            unsafe fn reset(_: core::ptr::NonNull<u8>, _: usize) -> Result<(), OsError> {
                Ok(())
            }
            unsafe fn protect(
                _: core::ptr::NonNull<u8>,
                _: usize,
                _: PageAccess,
            ) -> Result<(), OsError> {
                Err(OsError::ENOSYS)
            }
        }

        type ReentrantPal = TestPalWith<ReentrantMemory>;

        const CHILD_ENV: &str = "RIMALLOC_TEST_REENTRANT_MEM_CONFIG_CHILD";
        const TEST: &str = "allocator::init::tests::reentrant_mem_config_aborts";
        if std::env::var_os(CHILD_ENV).is_some() {
            let _ = crate::allocator::os::load_mem_config::<ReentrantPal>();
            return;
        }
        let status = child_command(CHILD_ENV, "1", TEST)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("spawn child");
        assert_eq!(status.signal(), Some(libc::SIGABRT));
    }

    /// Regression: destructive `process_exit` must clear `ThreadSlot::THREAD_LOCALS`
    /// before unmapping arenas, and subsequent `Allocator::allocate` / `Heap::new`
    /// attempts must fail closed without writing any TLS slot (which would
    /// re-allocate freed OS TLS keys/indices on Windows or Android).
    #[cfg(all(unix, not(miri)))]
    #[test]
    fn destructive_process_exit_clears_thread_locals_and_post_destroy_calls_never_write_tls() {
        use core::alloc::Layout;
        use core::num::NonZeroUsize;
        use core::sync::atomic::{AtomicUsize, Ordering};

        use crate::pal::{Pal, ThreadSlot, Tls};
        use crate::test_pal::{StdMemory, StdServices, TestThreads};
        use crate::{Allocator, Heap};

        static TLS_WRITES: AtomicUsize = AtomicUsize::new(0);

        struct CountingTls;
        // SAFETY: delegates to `TestPal::Tls` while counting `Tls::set` calls.
        unsafe impl Tls for CountingTls {
            fn get<const SLOT: usize>() -> *mut u8 {
                <P as Pal>::Tls::get::<SLOT>()
            }
            fn set<const SLOT: usize>(value: *mut u8) {
                TLS_WRITES.fetch_add(1, Ordering::Relaxed);
                <P as Pal>::Tls::set::<SLOT>(value);
            }
            fn thread_id() -> NonZeroUsize {
                <P as Pal>::Tls::thread_id()
            }
        }

        struct CountPal;
        // SAFETY: isolated child process verifying destructive-teardown TLS hygiene.
        unsafe impl Pal for CountPal {
            type Tls = CountingTls;
            type Memory = StdMemory;
            type Lock = crate::parts::SpinLock<TestThreads>;
            type Threads = TestThreads;
            type Services = StdServices;
        }

        const TEST: &str = "allocator::init::tests::destructive_process_exit_clears_thread_locals_and_post_destroy_calls_never_write_tls";
        if !is_child_running(
            "RIMALLOC_TEST_DESTROY_TLS_CHILD",
            TEST,
            &[
                ("RIMALLOC_DESTROY_ON_EXIT", "1"),
                ("RIMALLOC_SHOW_ERRORS", "0"),
            ],
        ) {
            return;
        }

        let alloc = Allocator::<CountPal>::new();
        alloc.init();
        let layout = Layout::from_size_align(64, 8).unwrap();
        let heap = Heap::<CountPal>::new().expect("heap before teardown");
        let ptr = heap.allocate(layout).expect("heap alloc before teardown");
        unsafe { heap.deallocate(ptr.cast(), layout) };
        drop(heap);

        assert!(
            !CountingTls::get::<{ ThreadSlot::THREAD_LOCALS }>().is_null(),
            "heap allocation must populate THREAD_LOCALS"
        );

        unsafe { alloc.process_exit() };

        assert!(
            CountingTls::get::<{ ThreadSlot::THREAD_LOCALS }>().is_null(),
            "destructive process_exit must clear THREAD_LOCALS before unmapping arenas"
        );
        assert!(
            CountingTls::get::<{ ThreadSlot::THEAP_CACHED }>().is_null(),
            "destructive process_exit must clear THEAP_CACHED"
        );

        TLS_WRITES.store(0, Ordering::SeqCst);
        assert!(alloc.allocate(layout).is_err());
        assert!(Heap::<CountPal>::new().is_err());
        assert_eq!(
            TLS_WRITES.load(Ordering::SeqCst),
            0,
            "post-destroy allocate / Heap::new must fail closed without writing any TLS slot"
        );
    }
}
