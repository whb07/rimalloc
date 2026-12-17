//! Records the steps of the Lean model's page protocol (`formal/`) so that
//! `lake exe replay` can check a run against the proved model.
//!
//! Only builds with `--cfg rimalloc_model_trace` record anything. In every
//! other build `model_event!` expands to nothing and its arguments are never
//! evaluated, so production code and its machine code are unchanged.
//!
//! An event is recorded right after the operation it stands for. Recording
//! reserves the event's slot with one `SeqCst` `fetch_add`, which is also its
//! stamp. The buffer is a fixed static array, so recording never allocates.
//! `formal/Rimalloc/Trace.lean` documents each operation and its arguments.

/// Record one model step, e.g. `model_event!(Alloc, page_addr, block, used)`.
/// Arguments are converted with `as usize` and are evaluated only in
/// `rimalloc_model_trace` builds.
macro_rules! model_event {
    (@init $page:expr) => {
        #[cfg(rimalloc_model_trace)]
        $crate::allocator::model_trace::record_init($page);
    };
    (@extend $page:expr, $bytes:expr) => {
        #[cfg(rimalloc_model_trace)]
        $crate::allocator::model_trace::record_extend($page, $bytes);
    };
    (@release_page $page:expr) => {
        #[cfg(rimalloc_model_trace)]
        $crate::allocator::model_trace::record_release_page($page);
    };
    (@release $memid:expr, $committed:expr) => {
        #[cfg(rimalloc_model_trace)]
        $crate::allocator::model_trace::record_release($memid, $committed);
    };
    (@lpage $op:ident, $page:expr $(, $arg:expr)* $(,)?) => {
        #[cfg(rimalloc_model_trace)]
        $crate::allocator::model_trace::record_page_event(
            $crate::allocator::model_trace::Op::$op,
            $page,
            &[$(($arg) as usize),*],
        );
    };
    (@lqueue $theap:expr, $queue:expr) => {
        #[cfg(rimalloc_model_trace)]
        $crate::allocator::model_trace::record_queue($theap, $queue);
    };
    ($op:ident $(, $arg:expr)* $(,)?) => {
        #[cfg(rimalloc_model_trace)]
        $crate::allocator::model_trace::record(
            $crate::allocator::model_trace::Op::$op,
            &[$(($arg) as usize),*],
        );
    };
}
pub(crate) use model_event;

#[cfg(rimalloc_model_trace)]
pub(crate) use recorder::*;

#[cfg(rimalloc_model_trace)]
pub(crate) mod recorder {
    use core::fmt;
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use crate::allocator::page::{PageBlockLayout, PagePtr, PageQueuePtr};
    use crate::allocator::thread_heap::ThreadHeapPtr;

    /// The model operations, named as in the trace format.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    #[repr(usize)]
    pub(crate) enum Op {
        Init = 1,
        Release,
        Alloc,
        Adjust,
        Interior,
        Uninterior,
        Free,
        Collect,
        Partly,
        MoveLocal,
        Extend,
        Abandon,
        Map,
        Unmap,
        Reclaim,
        Unown,
        Push,
        Find,
        Claim,
        Rearm,
        CArena,
        CClaim,
        CRun,
        CSetup,
        CExtend,
        CRelease,
        CSched,
        CFree,
        CPClaim,
        CPFree,
        LPush,
        LSelect,
        LToFull,
        LUnfull,
        LRemove,
        LRetire,
        LTeardown,
        LObs,
    }

    impl Op {
        const ALL: [Self; 38] = [
            Self::Init,
            Self::Release,
            Self::Alloc,
            Self::Adjust,
            Self::Interior,
            Self::Uninterior,
            Self::Free,
            Self::Collect,
            Self::Partly,
            Self::MoveLocal,
            Self::Extend,
            Self::Abandon,
            Self::Map,
            Self::Unmap,
            Self::Reclaim,
            Self::Unown,
            Self::Push,
            Self::Find,
            Self::Claim,
            Self::Rearm,
            Self::CArena,
            Self::CClaim,
            Self::CRun,
            Self::CSetup,
            Self::CExtend,
            Self::CRelease,
            Self::CSched,
            Self::CFree,
            Self::CPClaim,
            Self::CPFree,
            Self::LPush,
            Self::LSelect,
            Self::LToFull,
            Self::LUnfull,
            Self::LRemove,
            Self::LRetire,
            Self::LTeardown,
            Self::LObs,
        ];

        const fn name(self) -> &'static str {
            match self {
                Self::Init => "init",
                Self::Release => "release",
                Self::Alloc => "alloc",
                Self::Adjust => "adjust",
                Self::Interior => "interior",
                Self::Uninterior => "uninterior",
                Self::Free => "free",
                Self::Collect => "collect",
                Self::Partly => "partly",
                Self::MoveLocal => "movelocal",
                Self::Extend => "extend",
                Self::Abandon => "abandon",
                Self::Map => "map",
                Self::Unmap => "unmap",
                Self::Reclaim => "reclaim",
                Self::Unown => "unown",
                Self::Push => "push",
                Self::Find => "find",
                Self::Claim => "claim",
                Self::Rearm => "rearm",
                Self::CArena => "carena",
                Self::CClaim => "cclaim",
                Self::CRun => "crun",
                Self::CSetup => "csetup",
                Self::CExtend => "cextend",
                Self::CRelease => "crelease",
                Self::CSched => "csched",
                Self::CFree => "cfree",
                Self::CPClaim => "cpclaim",
                Self::CPFree => "cpfree",
                Self::LPush => "lpush",
                Self::LSelect => "lselect",
                Self::LToFull => "ltofull",
                Self::LUnfull => "lunfull",
                Self::LRemove => "lremove",
                Self::LRetire => "lretire",
                Self::LTeardown => "lteardown",
                Self::LObs => "lobs",
            }
        }
    }

    const CAPACITY: usize = 1 << 17;
    const MAX_ARGS: usize = 8;
    /// Word 0: the operation (0 while the slot is unwritten); word 1: the
    /// thread; then the arguments.
    const WORDS: usize = 2 + MAX_ARGS;

    struct Slot([AtomicUsize; WORDS]);

    static SLOTS: [Slot; CAPACITY] =
        [const { Slot([const { AtomicUsize::new(0) }; WORDS]) }; CAPACITY];
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    static OVERFLOW: AtomicBool = AtomicBool::new(false);

    /// True the first time it is called: deliberately broken builds
    /// (`rimalloc_model_trace_mutant`) break one operation, once.
    #[cfg(any(
        rimalloc_model_trace_mutant = "abandoned-local-free",
        rimalloc_model_trace_mutant = "lost-free-count",
        rimalloc_model_trace_mutant = "skip-direct-sync"
    ))]
    pub(crate) fn mutate_once() -> bool {
        static DONE: AtomicBool = AtomicBool::new(false);
        !DONE.swap(true, Ordering::Relaxed)
    }

    pub(crate) fn record(op: Op, args: &[usize]) {
        reserve().fill(op, args);
    }

    /// A stamp taken now for an event whose arguments are known only later
    /// (`collect`: the blocks taken, counted after the atomic detach). It
    /// must be filled before the trace is written.
    pub(crate) struct Reserved(usize);

    pub(crate) fn reserve() -> Reserved {
        Reserved(NEXT.fetch_add(1, Ordering::SeqCst))
    }

    impl Reserved {
        pub(crate) fn fill(self, op: Op, args: &[usize]) {
            debug_assert!(args.len() <= MAX_ARGS);
            let Some(slot) = SLOTS.get(self.0) else {
                OVERFLOW.store(true, Ordering::Relaxed);
                return;
            };
            slot.0[1].store(
                crate::allocator::init::current_thread_id(),
                Ordering::Relaxed,
            );
            for (word, &arg) in slot.0[2..].iter().zip(args) {
                word.store(arg, Ordering::Relaxed);
            }
            slot.0[0].store(op as usize, Ordering::Release);
        }
    }

    /// The index of `block` in `page`, or `usize::MAX` (which the replayer
    /// rejects) if it is not one of the page's blocks.
    pub(crate) fn block_index(page: PagePtr, block: *const u8) -> usize {
        // SAFETY: trace builds call this only on live pages they are operating on.
        unsafe {
            let reserved = page.reserved().get() as usize;
            PageBlockLayout::from_current_page(page)
                .and_then(|layout| layout.nonempty_range(0, reserved))
                .and_then(|range| range.index_of(block.cast()))
                .unwrap_or(usize::MAX)
        }
    }

    /// The page's `used` count.
    pub(crate) fn used(page: PagePtr) -> usize {
        // SAFETY: trace builds call this only on live pages they are operating on.
        usize::from(unsafe { page.used().get() })
    }

    /// The page's capacity.
    pub(crate) fn capacity(page: PagePtr) -> usize {
        // SAFETY: trace builds call this only on live pages they are operating on.
        usize::from(unsafe { page.capacity().get() })
    }

    /// Record `cextend`: a page that commits on demand committed `bytes` more
    /// (whole slices: `PAGE_MIN_COMMIT_SIZE` is a slice).
    pub(crate) fn record_extend(page: PagePtr, bytes: usize) {
        use crate::allocator::config::ARENA_SLICE_SIZE;
        // SAFETY: trace builds call this only on the live page being extended.
        if let Some(arena) = unsafe { page.memid() }.as_arena() {
            record(
                Op::CExtend,
                &[
                    arena.arena().as_ptr().addr(),
                    arena.range().start_usize(),
                    bytes / ARENA_SLICE_SIZE,
                ],
            );
        }
    }

    /// Record `crelease` for an arena range given back with `committed`
    /// bytes committed on demand (0 when it was committed at setup).
    pub(crate) fn record_release(memid: crate::allocator::memid::MemId, committed: usize) {
        use crate::allocator::config::ARENA_SLICE_SIZE;
        if let Some(arena) = memid.as_arena() {
            record(
                Op::CRelease,
                &[
                    arena.arena().as_ptr().addr(),
                    arena.range().start_usize(),
                    committed / ARENA_SLICE_SIZE,
                ],
            );
        }
    }

    /// Record a page-queue event (`l…`) for `page`: its heap, the page, its
    /// in-full flag and retire countdown after the operation, then `extra`.
    pub(crate) fn record_page_event(op: Op, page: PagePtr, extra: &[usize]) {
        let mut args = [0usize; MAX_ARGS];
        // SAFETY: trace builds call this only on live page metadata, right
        // after a queue operation of its owning heap.
        unsafe {
            args[0] = page.theap_raw().addr();
            args[2] = usize::from(page.is_in_full());
            args[3] = page.retire_expire().map_or(0, |r| usize::from(r.get()));
        }
        args[1] = page.as_ptr().addr();
        args[4..4 + extra.len()].copy_from_slice(extra);
        record(op, &args[..4 + extra.len()]);
    }

    /// Record `lobs`: queue `queue` of `theap` as Rust sees it (count, first
    /// page, direct-cache page; 0 for none or the empty page), and the heap's
    /// page count.
    pub(crate) fn record_queue(theap: ThreadHeapPtr, queue: PageQueuePtr) {
        use crate::allocator::config::SMALL_SIZE_MAX;
        use crate::allocator::init::empty_page;
        use crate::allocator::page::bins::direct_bin_from_size;
        // SAFETY: trace builds call this only on the live owning heap and one
        // of its queues, right after a queue operation.
        let args = unsafe {
            let index = queue.as_ptr().offset_from(theap.page_queues_base()) as usize;
            let direct = match queue.block_size() {
                Some(size) if size.get() <= SMALL_SIZE_MAX => {
                    let page = theap.direct_page(direct_bin_from_size(size.get()));
                    if page == empty_page() {
                        0
                    } else {
                        page.as_ptr().addr()
                    }
                }
                _ => 0,
            };
            [
                theap.as_ptr().addr(),
                index,
                queue.count(),
                queue.first().map_or(0, |p| p.as_ptr().addr()),
                direct,
                theap.page_count(),
            ]
        };
        record(Op::LObs, &args);
    }

    /// Record `crelease` for a page given back to its arena.
    pub(crate) fn record_release_page(page: PagePtr) {
        // SAFETY: trace builds call this only on the live page being released.
        let (memid, committed) = unsafe { (page.memid(), page.slice_committed()) };
        record_release(memid, committed.map_or(0, core::num::NonZeroUsize::get));
    }

    /// Record `init` for a page whose geometry and owner are initialized: its
    /// arena and first slice (for an OS-backed page, its own address and slice
    /// 0), slice count, block size, first-block offset and reserved count.
    pub(crate) fn record_init(page: PagePtr) {
        use crate::allocator::config::ARENA_SLICE_SIZE;
        // SAFETY: trace builds call this only on the live page being initialized.
        unsafe {
            let Some(area) = page.area() else { return };
            let slice_start = page.slice_start().addr();
            let start = area.start_address();
            let (arena, first, count) = match page.memid().as_arena() {
                Some(arena) => (
                    arena.arena().as_ptr().addr(),
                    arena.range().start_usize(),
                    arena.range().count_usize(),
                ),
                None => (
                    slice_start,
                    0,
                    (start - slice_start + area.byte_len()).div_ceil(ARENA_SLICE_SIZE),
                ),
            };
            record(
                Op::Init,
                &[
                    page.as_ptr().addr(),
                    arena,
                    first,
                    count,
                    page.block_size().get(),
                    start - slice_start,
                    page.reserved().get() as usize,
                ],
            );
        }
    }

    /// Why a trace could not be written.
    #[derive(Debug)]
    pub enum TraceError {
        /// More events than the buffer holds; the trace would be incomplete.
        Overflow,
        /// An event was reserved but never written: a thread is still running.
        Incomplete,
        /// More distinct threads than the writer numbers.
        TooManyThreads,
        /// The output refused a write.
        Write(fmt::Error),
    }

    /// Forget every recorded event.
    pub fn reset() {
        let used = NEXT.load(Ordering::SeqCst).min(CAPACITY);
        for slot in &SLOTS[..used] {
            for word in &slot.0 {
                word.store(0, Ordering::Relaxed);
            }
        }
        OVERFLOW.store(false, Ordering::Relaxed);
        NEXT.store(0, Ordering::SeqCst);
    }

    /// Write the recorded events in the format `lake exe replay` reads, with
    /// threads numbered in order of their first event. Call only once every
    /// recording thread has finished. Returns the number of events.
    pub fn write(out: &mut impl fmt::Write) -> Result<usize, TraceError> {
        const MAX_THREADS: usize = 64;
        if OVERFLOW.load(Ordering::Relaxed) {
            return Err(TraceError::Overflow);
        }
        let count = NEXT.load(Ordering::SeqCst).min(CAPACITY);
        let mut threads = [0usize; MAX_THREADS];
        let mut thread_count = 0usize;
        out.write_str("rimalloc-trace 1\n")
            .map_err(TraceError::Write)?;
        for (seq, slot) in SLOTS[..count].iter().enumerate() {
            let op = slot.0[0].load(Ordering::Acquire);
            let Some(op) = Op::ALL.iter().copied().find(|o| *o as usize == op) else {
                return Err(TraceError::Incomplete);
            };
            let thread = slot.0[1].load(Ordering::Relaxed);
            let tid = if let Some(i) = threads[..thread_count].iter().position(|&t| t == thread) {
                i
            } else {
                if thread_count == MAX_THREADS {
                    return Err(TraceError::TooManyThreads);
                }
                threads[thread_count] = thread;
                thread_count += 1;
                thread_count - 1
            };
            write!(out, "{seq} {tid} {}", op.name()).map_err(TraceError::Write)?;
            for word in &slot.0[2..2 + arity(op)] {
                write!(out, " {}", word.load(Ordering::Relaxed)).map_err(TraceError::Write)?;
            }
            out.write_char('\n').map_err(TraceError::Write)?;
        }
        Ok(count)
    }

    const fn arity(op: Op) -> usize {
        match op {
            Op::CArena => 8,
            Op::LPush | Op::LObs => 6,
            Op::LSelect | Op::LToFull | Op::LUnfull | Op::LRemove | Op::LRetire => 4,
            Op::LTeardown => 1,
            Op::CClaim | Op::CSetup | Op::CSched => 4,
            Op::CRun => 5,
            Op::CExtend | Op::CRelease | Op::CFree | Op::CPClaim | Op::CPFree => 3,
            Op::Init => 7,
            Op::Alloc | Op::Adjust | Op::Free | Op::Collect | Op::Extend | Op::Push => 3,
            Op::Interior | Op::Partly | Op::Claim => 2,
            Op::Release
            | Op::Uninterior
            | Op::MoveLocal
            | Op::Abandon
            | Op::Map
            | Op::Unmap
            | Op::Reclaim
            | Op::Unown
            | Op::Find
            | Op::Rearm => 1,
        }
    }
}
