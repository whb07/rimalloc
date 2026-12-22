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
//!
//! "Right after" is not enough for operations of different threads on one
//! atomic word. When a remote push lands just behind the owner's detach of
//! the same thread-free word, the two threads race for their stamps, and a
//! thread preempted between its operation and its stamp is late by any
//! amount: the trace then orders the two the wrong way round and the replayer
//! sees a collect that took one block fewer, or more, than the model's. So
//! every operation on a page's thread-free word (push, detach, claiming and
//! releasing the owner bit) is recorded as a [`model_step!`]: the operation
//! and its stamp run under one trace-only lock, which makes the stamp order
//! of these events the order in which the operations took effect. The lock
//! covers the single atomic instruction and the stamp, nothing else, so every
//! interleaving of those instructions still occurs.
#![deny(unsafe_code)]

/// Record one model step, e.g. `model_event!(Alloc, page_addr, block, used)`.
/// Arguments are converted with `as usize` and are evaluated only in
/// `rimalloc_model_trace` builds. `@lpage Op, page, extra...` records a
/// page-queue event; `@record_x args...` calls the recorder's `record_x`.
macro_rules! model_event {
    (@lpage $op:ident, $page:expr $(, $arg:expr)* $(,)?) => {
        #[cfg(rimalloc_model_trace)]
        $crate::allocator::model_trace::record_page_event(
            $crate::allocator::model_trace::Op::$op,
            $page,
            &[$(($arg) as usize),*],
        );
    };
    (@$record:ident $($arg:expr),* $(,)?) => {
        #[cfg(rimalloc_model_trace)]
        $crate::allocator::model_trace::$record($($arg),*);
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

/// Evaluate `$op`, one atomic operation on state other threads operate on,
/// and record its event in `$record` (which sees the result as `$result`),
/// as a single step: see the module documentation. In builds that do not
/// record, this is `$op` alone.
macro_rules! model_step {
    ($op:expr, |$result:ident| $record:block) => {{
        #[cfg(rimalloc_model_trace)]
        let _step = $crate::allocator::model_trace::step();
        let $result = $op;
        #[cfg(rimalloc_model_trace)]
        $record
        $result
    }};
}
pub(crate) use model_step;

#[cfg(rimalloc_model_trace)]
pub(crate) use recorder::*;

#[cfg(rimalloc_model_trace)]
pub(crate) mod recorder {
    use core::fmt;
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use crate::allocator::config::{ARENA_SLICE_SIZE, slices_for_size};
    use crate::allocator::memid::MemId;
    use crate::allocator::page::model::SharedPage;
    use crate::allocator::page::{HeldPage, Page, PageBlockLayout, PageQueue, PageRef};
    use crate::allocator::thread_heap::ThreadHeap;

    /// Declares `Op` and `NAMES` from one table of operations and their
    /// names in the trace format.
    macro_rules! ops {
        ($($op:ident $name:literal,)*) => {
            /// The model operations.
            #[derive(Clone, Copy, Debug, PartialEq, Eq)]
            pub(crate) enum Op {
                $($op),*
            }

            /// Each operation's name in the trace format, indexed by `Op as usize`.
            const NAMES: &[&str] = &[$($name),*];
        };
    }

    ops! {
        Init "init",
        Release "release",
        Alloc "alloc",
        Interior "interior",
        Uninterior "uninterior",
        Free "free",
        Collect "collect",
        Partly "partly",
        MoveLocal "movelocal",
        Extend "extend",
        Abandon "abandon",
        Map "map",
        Unmap "unmap",
        Reclaim "reclaim",
        Unown "unown",
        Push "push",
        Find "find",
        Claim "claim",
        Rearm "rearm",
        CArena "carena",
        CClaim "cclaim",
        CRun "crun",
        CSetup "csetup",
        CExtend "cextend",
        CRelease "crelease",
        CSched "csched",
        CFree "cfree",
        CPClaim "cpclaim",
        CPFree "cpfree",
        LPush "lpush",
        LSelect "lselect",
        LToFull "ltofull",
        LUnfull "lunfull",
        LRemove "lremove",
        LRetire "lretire",
        LTeardown "lteardown",
        LObs "lobs",
    }

    const CAPACITY: usize = 1 << 17;
    const MAX_ARGS: usize = 8;
    /// Word 0: `Op as usize + 1` (0 while the slot is unwritten), with the
    /// argument count above `OP_BITS`; word 1: the thread; then the arguments.
    const WORDS: usize = 2 + MAX_ARGS;
    const OP_BITS: u32 = 8;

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

    /// A stamp taken now for an event whose arguments are known only later.
    /// It must be filled before the trace is written.
    struct Reserved(usize);

    fn reserve() -> Reserved {
        Reserved(NEXT.fetch_add(1, Ordering::SeqCst))
    }

    impl Reserved {
        fn fill(self, op: Op, args: &[usize]) {
            debug_assert!(args.len() <= MAX_ARGS);
            let args = &args[..args.len().min(MAX_ARGS)];
            let Some(slot) = SLOTS.get(self.0) else {
                OVERFLOW.store(true, Ordering::Relaxed);
                return;
            };
            slot.0[1].store(crate::internal::trace_thread_id(), Ordering::Relaxed);
            for (word, &arg) in slot.0[2..].iter().zip(args) {
                word.store(arg, Ordering::Relaxed);
            }
            slot.0[0].store(
                (op as usize + 1) | (args.len() << OP_BITS),
                Ordering::Release,
            );
        }
    }

    static STEP: AtomicBool = AtomicBool::new(false);

    /// Holds the lock that makes an operation and its stamp one step.
    pub(crate) struct Step(());

    /// Begins a step: see the module documentation. Nothing that takes a
    /// step may run while one is held.
    pub(crate) fn step() -> Step {
        while STEP.swap(true, Ordering::Acquire) {
            core::hint::spin_loop();
        }
        Step(())
    }

    impl Drop for Step {
        fn drop(&mut self) {
            STEP.store(false, Ordering::Release);
        }
    }

    /// A `collect`, stamped in the step of its thread-free detach (so exactly
    /// the pushes stamped before it are in it) and recorded by `finish` once
    /// the detached blocks are collected.
    pub(crate) struct CollectStamp<'a> {
        stamp: Reserved,
        page: HeldPage<'a>,
        used_before: usize,
    }

    impl<'a> CollectStamp<'a> {
        /// Ends the detach's step, stamping a `collect` if it detached blocks.
        pub(crate) fn new(step: Step, page: HeldPage<'a>, detached: bool) -> Option<Self> {
            let stamp = detached.then(reserve);
            drop(step);
            stamp.map(|stamp| Self {
                stamp,
                page,
                used_before: usize::from(page.used().get()),
            })
        }

        pub(crate) fn finish(self) {
            let used = usize::from(self.page.used().get());
            self.stamp.fill(
                Op::Collect,
                &[
                    core::ptr::from_ref::<Page>(&self.page).addr(),
                    self.used_before - used,
                    used,
                ],
            );
        }
    }

    /// The index of `block` in `page`, or `usize::MAX` (which the replayer
    /// rejects) if it is not one of the page's blocks.
    pub(crate) fn block_index(page: &SharedPage, block: *const u8) -> usize {
        let reserved = page.reserved().get() as usize;
        PageBlockLayout::from_current_page(page)
            .and_then(|layout| layout.nonempty_range(0, reserved))
            .and_then(|range| range.index_of(block.cast()))
            .unwrap_or(usize::MAX)
    }

    /// Record `op` (`cextend` or `crelease`) for `bytes` of the arena range
    /// `memid` names, if it is one (whole slices: `PAGE_MIN_COMMIT_SIZE` is a
    /// slice).
    fn record_slices(op: Op, memid: MemId, bytes: usize) {
        if let Some(arena) = memid.as_arena() {
            record(
                op,
                &[
                    arena.arena().as_ptr().addr(),
                    arena.range().start_usize(),
                    bytes / ARENA_SLICE_SIZE,
                ],
            );
        }
    }

    /// Record `cextend`: arena range `memid` committed `bytes` more on demand.
    pub(crate) fn record_commit(memid: MemId, bytes: usize) {
        record_slices(Op::CExtend, memid, bytes);
    }

    /// Record `crelease` for an arena range given back with `committed`
    /// bytes committed on demand (0 when it was committed at setup).
    pub(crate) fn record_release(memid: MemId, committed: usize) {
        record_slices(Op::CRelease, memid, committed);
    }

    /// Record a page-queue event (`l…`) for `page`: its heap, the page, its
    /// in-full flag and retire countdown after the operation, then `extra`.
    pub(crate) fn record_page_event(op: Op, page: &Page, extra: &[usize]) {
        let mut args = [0usize; MAX_ARGS];
        args[0] = page.theap_raw().addr();
        args[1] = core::ptr::from_ref(page).addr();
        args[2] = usize::from(page.is_in_full());
        args[3] = page.retire_expire().map_or(0, |r| usize::from(r.get()));
        args[4..4 + extra.len()].copy_from_slice(extra);
        record(op, &args[..4 + extra.len()]);
    }

    /// Record `lobs`: queue `queue` of `theap` as Rust sees it (count, first
    /// page, direct-cache page; 0 for none or the empty page), and the heap's
    /// page count.
    pub(crate) fn record_queue(theap: &ThreadHeap, queue: &PageQueue) {
        use crate::allocator::config::SMALL_SIZE_MAX;
        use crate::allocator::page::bins::direct_bin_from_size;
        use crate::allocator::page::empty_page;
        let index = theap.queue_index_of(queue).unwrap_or(usize::MAX);
        let direct = queue
            .block_size()
            .filter(|size| size.get() <= SMALL_SIZE_MAX)
            .and_then(|size| theap.direct_page_opt(direct_bin_from_size(size.get())))
            .filter(|&page| page != empty_page())
            .map_or(0, |page| page.as_ptr().addr());
        let args = [
            core::ptr::from_ref(theap).addr(),
            index,
            queue.count(),
            queue.first().map_or(0, |p| p.as_ptr().addr()),
            direct,
            theap.page_count(),
        ];
        record(Op::LObs, &args);
    }

    /// Record `init` for a page whose geometry and owner are initialized: its
    /// arena and first slice (for an OS-backed page, its own address and slice
    /// 0), slice count, block size, first-block offset and reserved count.
    pub(crate) fn record_init(page: PageRef<'_>) {
        let Some(area) = page.area() else {
            return;
        };
        let offset = page.slice_offset_of(0);
        let (arena, first, count) = match page.memid().as_arena() {
            Some(arena) => (
                arena.arena().as_ptr().addr(),
                arena.range().start_usize(),
                arena.range().count_usize(),
            ),
            None => (
                page.slice_start().addr(),
                0,
                slices_for_size(offset + area.byte_len()),
            ),
        };
        record(
            Op::Init,
            &[
                core::ptr::from_ref::<SharedPage>(&page).addr(),
                arena,
                first,
                count,
                page.block_size().get(),
                offset,
                page.reserved().get() as usize,
            ],
        );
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
            let header = slot.0[0].load(Ordering::Acquire);
            let op = header & ((1 << OP_BITS) - 1);
            let Some(name) = op.checked_sub(1).and_then(|op| NAMES.get(op)) else {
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
            write!(out, "{seq} {tid} {name}").map_err(TraceError::Write)?;
            for word in &slot.0[2..2 + (header >> OP_BITS)] {
                write!(out, " {}", word.load(Ordering::Relaxed)).map_err(TraceError::Write)?;
            }
            out.write_char('\n').map_err(TraceError::Write)?;
        }
        Ok(count)
    }
}
