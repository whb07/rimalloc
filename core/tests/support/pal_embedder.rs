//! POSIX test-embedder helpers for `rimalloc-core` integration tests.
//!
//! Each `core/tests/pal_*.rs` binary includes this module with `#[path]` and
//! composes its own [`Pal`](rimalloc_core::Pal) from shipped `rimalloc_core`
//! parts and these helpers.

#![allow(dead_code)]

use rimalloc_core::Threads;

/// Reruns only the test `name`, in a new process with `marker` set and no
/// `RIMALLOC_*` option inherited.
pub fn child_command(marker: &str, name: &str) -> std::process::Command {
    let mut command = std::process::Command::new(std::env::current_exe().expect("test binary"));
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("RIMALLOC_") {
            command.env_remove(key);
        }
    }
    command
        .env(marker, "1")
        .args(["--exact", name, "--nocapture"]);
    command
}

/// Fast word-sized byte equality scan for verifying large allocations in debug builds.
pub fn bytes_all_eq(bytes: &[u8], expected: u8) -> bool {
    let word = u128::from_ne_bytes([expected; 16]);
    // SAFETY: `u8` has alignment 1 and every bit pattern is a valid `u128`.
    let (prefix, middle, suffix) = unsafe { bytes.align_to::<u128>() };
    prefix.iter().all(|&b| b == expected)
        && middle.iter().all(|&w| w == word)
        && suffix.iter().all(|&b| b == expected)
}

/// Manual-exit [`Threads`] implementation yielding via `std::thread::yield_now`.
pub struct StdThreads;

// SAFETY: default exit hooks are no-ops (contexts run `thread_exit` from
// `context_destructor`), and `std::thread::yield_now` neither allocates nor unwinds.
unsafe impl Threads for StdThreads {
    fn yield_now() {
        std::thread::yield_now();
    }
}

/// Writes the [`Memory`](rimalloc_core::Memory) functions a test platform does
/// not alter, each forwarding to the platform `$inner`:
/// `forward_memory!(PosixMemory: free, commit, decommit, reset, protect);`
#[allow(unused_macros)]
macro_rules! forward_memory {
    ($inner:ty: $($function:ident),+) => {
        $($crate::embedder::forward_memory!(@$function $inner);)+
    };
    (@alloc $inner:ty) => {
        unsafe fn alloc(
            req: rimalloc_core::OsAllocRequest,
        ) -> Result<rimalloc_core::OsAlloc, rimalloc_core::OsError> {
            // SAFETY: forwarded, as is every function below.
            unsafe { <$inner as rimalloc_core::Memory>::alloc(req) }
        }
    };
    (@free $inner:ty) => {
        unsafe fn free(
            addr: core::ptr::NonNull<u8>,
            size: usize,
        ) -> Result<(), rimalloc_core::OsError> {
            unsafe { <$inner as rimalloc_core::Memory>::free(addr, size) }
        }
    };
    (@commit $inner:ty) => {
        unsafe fn commit(
            start: core::ptr::NonNull<u8>,
            size: usize,
        ) -> Result<rimalloc_core::CommitOutcome, rimalloc_core::OsError> {
            unsafe { <$inner as rimalloc_core::Memory>::commit(start, size) }
        }
    };
    (@decommit $inner:ty) => {
        unsafe fn decommit(
            start: core::ptr::NonNull<u8>,
            size: usize,
        ) -> Result<rimalloc_core::DecommitOutcome, rimalloc_core::OsError> {
            unsafe { <$inner as rimalloc_core::Memory>::decommit(start, size) }
        }
    };
    (@reset $inner:ty) => {
        unsafe fn reset(
            start: core::ptr::NonNull<u8>,
            size: usize,
        ) -> Result<(), rimalloc_core::OsError> {
            unsafe { <$inner as rimalloc_core::Memory>::reset(start, size) }
        }
    };
    (@protect $inner:ty) => {
        unsafe fn protect(
            start: core::ptr::NonNull<u8>,
            size: usize,
            access: rimalloc_core::PageAccess,
        ) -> Result<(), rimalloc_core::OsError> {
            unsafe { <$inner as rimalloc_core::Memory>::protect(start, size, access) }
        }
    };
}
#[allow(unused_imports)]
pub(crate) use forward_memory;

#[cfg(unix)]
mod unix {
    use core::ffi::c_void;
    use core::marker::PhantomData;
    use core::ptr::{self, NonNull};
    use std::sync::OnceLock;

    use rimalloc_core::parts::{ContextTls, SpinLock, ThreadContext, ThreadContextSource};
    use rimalloc_core::{
        Allocator, CommitOutcome, DecommitOutcome, MemConfig, Memory, MemorySource, OptionDefaults,
        OsAlloc, OsAllocRequest, OsError, PageAccess, Pal, RawLock, Services,
    };

    use super::StdThreads;

    static ON_EXIT: OnceLock<unsafe fn()> = OnceLock::new();

    fn context_key() -> libc::pthread_key_t {
        static KEY: OnceLock<libc::pthread_key_t> = OnceLock::new();
        *KEY.get_or_init(|| {
            let mut key = 0;
            // SAFETY: `key` is writable and the destructor matches the pthread ABI.
            let rc = unsafe { libc::pthread_key_create(&raw mut key, Some(context_destructor)) };
            assert_eq!(rc, 0, "pthread_key_create failed");
            key
        })
    }

    /// Runs when a thread that has a context exits: calls the registered
    /// `Allocator::<P>::thread_exit()` before freeing the `ThreadContext`.
    unsafe extern "C" fn context_destructor(context: *mut c_void) {
        // SAFETY: this is the exiting thread. `pthread` cleared the key before
        // calling here, so restore it while the allocator tears the thread down.
        unsafe {
            libc::pthread_setspecific(context_key(), context);
            if let Some(&on_exit) = ON_EXIT.get() {
                on_exit();
            }
            libc::pthread_setspecific(context_key(), ptr::null());
            libc::free(context);
        }
    }

    fn thread_context(on_exit: unsafe fn()) -> NonNull<ThreadContext> {
        let _ = ON_EXIT.set(on_exit);
        let key = context_key();
        // SAFETY: the key is valid; a new context is zeroed (its valid initial
        // state) and aligned to `align_of::<ThreadContext>()`.
        unsafe {
            let mut context = libc::pthread_getspecific(key);
            if context.is_null() {
                let rc = libc::posix_memalign(
                    &raw mut context,
                    align_of::<ThreadContext>(),
                    size_of::<ThreadContext>(),
                );
                assert_eq!(rc, 0, "out of memory for a thread context");
                context
                    .cast::<u8>()
                    .write_bytes(0, size_of::<ThreadContext>());
                libc::pthread_setspecific(key, context);
            }
            NonNull::new_unchecked(context.cast())
        }
    }

    pub fn page_size() -> usize {
        // SAFETY: `sysconf` takes a scalar query identifier.
        unsafe { libc::sysconf(libc::_SC_PAGESIZE) as usize }
    }

    /// `size` bytes of fresh zeroed pages aligned to `align`.
    pub fn os_alloc(size: usize, align: usize) -> Option<NonNull<u8>> {
        assert!(
            align >= 4096 && align.is_power_of_two(),
            "os_alloc alignment must be a power of two >= 4096 (got {align})"
        );
        let page = page_size();
        let align = align.max(page);
        let reserve = size.checked_add(align)?;
        // SAFETY: anonymous private mapping; unaligned head and tail are unmapped.
        unsafe {
            let base = libc::mmap(
                ptr::null_mut(),
                reserve,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            );
            if base == libc::MAP_FAILED {
                return None;
            }
            let base = base as usize;
            let start = base.next_multiple_of(align);
            let size = size.next_multiple_of(page);
            if start > base {
                libc::munmap(ptr::with_exposed_provenance_mut(base), start - base);
            }
            let end = base + reserve;
            if end > start + size {
                libc::munmap(
                    ptr::with_exposed_provenance_mut(start + size),
                    end - (start + size),
                );
            }
            Some(NonNull::new_unchecked(ptr::with_exposed_provenance_mut(
                start,
            )))
        }
    }

    pub fn os_free(ptr: NonNull<u8>, size: usize) {
        // SAFETY: freeing a mapping previously created by `os_alloc`.
        unsafe { libc::munmap(ptr.as_ptr().cast(), size.next_multiple_of(page_size())) };
    }

    /// Maps `len` bytes at a hinted slot inside `[base, base + slots * step)`.
    pub fn map_in_span(base: usize, step: usize, slots: usize, len: usize) -> NonNull<u8> {
        for slot in 0..slots {
            let hint = base + slot * step;
            // SAFETY: anonymous private mapping at a hinted address without
            // `MAP_FIXED`, so the kernel never replaces an existing mapping.
            let p = unsafe {
                libc::mmap(
                    ptr::with_exposed_provenance_mut(hint),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANON,
                    -1,
                    0,
                )
            };
            assert_ne!(p, libc::MAP_FAILED, "mmap failed");
            if p as usize == hint {
                return NonNull::new(p.cast()).expect("non-null mmap");
            }
            // SAFETY: freeing the mapping just created outside the requested slot.
            unsafe { libc::munmap(p, len) };
        }
        panic!("host could not map memory inside the configured address span");
    }

    pub fn diagnostic(msg: &[u8]) {
        // SAFETY: `msg` is readable for its length.
        unsafe { libc::write(2, msg.as_ptr().cast(), msg.len()) };
    }

    pub fn abort() -> ! {
        // SAFETY: `abort` has no preconditions.
        unsafe { libc::abort() }
    }

    /// POSIX `mmap`-backed [`Memory`] part without virtual reserve or decommit.
    pub struct PosixMemory;

    // SAFETY: `os_alloc` returns exclusively owned, page-aligned, zeroed mappings;
    // `os_free` unmaps them cleanly without unwinding or re-entering the allocator.
    unsafe impl Memory for PosixMemory {
        const SOURCE: MemorySource = MemorySource::Committed;
        const FOREIGN_POINTERS: bool = true;
        const ADDRESS_BASE: bool = false;
        const OPTION_DEFAULTS: OptionDefaults =
            OptionDefaults::DEFAULT.with_arena_reserve(2 * 1024 * 1024);

        fn mem_config() -> MemConfig {
            let page = page_size();
            MemConfig::new(page, page, MemConfig::DEFAULT.virtual_address_bits())
                .with_min_arena_size(2 << 20)
        }

        unsafe fn alloc(req: OsAllocRequest) -> Result<OsAlloc, OsError> {
            let align = req.try_alignment.get().max(4096);
            let ptr = os_alloc(req.size.get(), align).ok_or(OsError::ENOMEM)?;
            Ok(OsAlloc {
                ptr,
                is_large: false,
                is_zero: true,
            })
        }

        unsafe fn free(addr: NonNull<u8>, size: usize) -> Result<(), OsError> {
            os_free(addr, size);
            Ok(())
        }

        unsafe fn commit(_start: NonNull<u8>, _size: usize) -> Result<CommitOutcome, OsError> {
            Ok(CommitOutcome { is_zero: false })
        }

        unsafe fn decommit(_start: NonNull<u8>, _size: usize) -> Result<DecommitOutcome, OsError> {
            Ok(DecommitOutcome {
                needs_recommit: false,
            })
        }

        unsafe fn reset(_start: NonNull<u8>, _size: usize) -> Result<(), OsError> {
            Ok(())
        }

        unsafe fn protect(
            _start: NonNull<u8>,
            _size: usize,
            _access: PageAccess,
        ) -> Result<(), OsError> {
            Err(OsError::ENOSYS)
        }
    }

    /// POSIX `write(2)` + `abort()` services (clockless, no env).
    pub struct PosixServices;

    // SAFETY: neither `abort` nor `write_stderr` allocates or unwinds.
    unsafe impl Services for PosixServices {
        fn abort() -> ! {
            abort()
        }

        fn write_stderr(msg: &[u8]) {
            diagnostic(msg);
        }
    }

    /// Quiet POSIX services (discards diagnostic output; used by tests expecting
    /// intentional OOM/refusal diagnostics).
    pub struct QuietServices;

    // SAFETY: `abort` never returns or allocates.
    unsafe impl Services for QuietServices {
        fn abort() -> ! {
            abort()
        }
    }

    /// Generic POSIX test [`Pal`] composing `ContextTls`, `StdThreads`, `L`,
    /// `M`, and `S` with pthread-destructor teardown.
    pub struct PosixPal<M = PosixMemory, S = PosixServices, L = SpinLock<StdThreads>>(
        PhantomData<(M, S, L)>,
    );

    pub struct PthreadCtx<M, S, L>(PhantomData<(M, S, L)>);

    // SAFETY: each thread gets its own zeroed `ThreadContext` and runs
    // `Allocator::<PosixPal<M, S, L>>::thread_exit()` from its pthread destructor.
    unsafe impl<M: Memory + 'static, S: Services + 'static, L: RawLock + 'static>
        ThreadContextSource for PthreadCtx<M, S, L>
    {
        fn current() -> NonNull<ThreadContext> {
            thread_context(|| unsafe { Allocator::<PosixPal<M, S, L>>::new().thread_exit() })
        }
    }

    // SAFETY: composes shipped parts with `M`, `S`, and `L` over POSIX thread
    // contexts upholding all `Pal` obligations.
    unsafe impl<M: Memory + 'static, S: Services + 'static, L: RawLock + 'static> Pal
        for PosixPal<M, S, L>
    {
        type Tls = ContextTls<PthreadCtx<M, S, L>>;
        type Memory = M;
        type Lock = L;
        type Threads = StdThreads;
        type Services = S;
    }
}

#[cfg(unix)]
#[allow(unused_imports)]
pub use unix::*;
