//! Platform abstraction layer.
//!
//! One backend module is chosen at compile time for the target; the rest of the
//! crate talks to it only through the composed traits in [`contract`]. The
//! allocator core sits above this module and never tests a target OS or
//! architecture.

pub(crate) mod contract;
pub(crate) mod parts;

use core::ffi::CStr;
#[cfg(any(test, rimalloc_errno))]
use core::ffi::c_int;
use core::ffi::c_void;
use core::ptr::NonNull;

use crate::allocator::page::ThreadId;
use backend::HostPal;
pub(crate) use backend::HostPal as ActivePal;
#[cfg(rimalloc_os_process)]
pub(crate) use contract::ProcessInfo;
pub(crate) use contract::{
    CommitMode, CommitOutcome, DecommitOutcome, LargePageRequest, LockWord, MemConfig, Memory,
    NumaNodeMask, OsAlloc, OsAllocRequest, OsError, PageAccess, Pal, RawLock, Services, ThreadSlot,
    Threads, Tls,
};

/// Expands the items of the first arm whose predicate holds, like the unstable
/// `core::cfg_select!`. Arms cannot overlap and the `_` arm catches the rest.
macro_rules! cfg_select {
    (@arms $seen:tt) => {};
    (@arms $seen:tt _ => { $($item:item)* }) => {
        $( #[cfg(not(any $seen))] $item )*
    };
    (@arms ($($seen:meta,)*) $predicate:meta => { $($item:item)* } $($rest:tt)*) => {
        cfg_select! { @emit ($($seen,)*) $predicate { $($item)* } }
        cfg_select! { @arms ($($seen,)* $predicate,) $($rest)* }
    };
    (@emit $seen:tt $predicate:meta { $($item:item)* }) => {
        $( #[cfg(all($predicate, not(any $seen)))] $item )*
    };
    ($($arms:tt)*) => {
        cfg_select! { @arms () $($arms)* }
    };
}

// Each arm names one target backend. Adding a target means adding a backend
// module that implements the contract traits and a single arm here.
cfg_select! {
    // Checked first so `--cfg rimalloc_pal="hooks"` can run the no-OS backend on a
    // host target as well as on bare metal (`target_os = "none"`).
    any(rimalloc_pal = "hooks", target_os = "none") => {
        #[path = "backend/hooks.rs"]
        mod backend;
        pub use backend::api as hooks;
        #[cfg(test)]
        pub(crate) use backend::set_platform_in_crate;
    }
    any(
        all(
            target_os = "linux",
            any(target_env = "gnu", target_env = "musl"),
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
        all(target_os = "linux", target_env = "gnu", target_arch = "riscv64"),
        all(target_os = "android", target_arch = "aarch64")
    ) => {
        #[path = "backend/linux.rs"]
        mod backend;
    }
    all(target_os = "macos", any(target_arch = "x86_64", target_arch = "aarch64")) => {
        #[path = "backend/apple.rs"]
        mod backend;
    }
    all(target_os = "freebsd", target_arch = "x86_64") => {
        #[path = "backend/freebsd.rs"]
        mod backend;
    }
    all(
        windows,
        target_env = "msvc",
        not(target_vendor = "uwp"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ) => {
        #[path = "backend/windows.rs"]
        mod backend;
    }
    _ => {
        compile_error!("rimalloc has no platform backend for this target");
    }
}

// rustfmt does not look inside `cfg_select!`, so `cargo fmt` would skip every
// backend and the files they include by `#[path]`. These declarations show
// them to rustfmt, which follows `mod` items without evaluating `cfg`;
// `cfg(any())` is never true, so they compile to nothing.
#[cfg(any())]
#[path = "backend/apple.rs"]
mod fmt_apple;
#[cfg(any())]
#[path = "backend/freebsd.rs"]
mod fmt_freebsd;
#[cfg(any())]
#[path = "backend/hooks.rs"]
mod fmt_hooks;
#[cfg(any())]
#[path = "backend/linux.rs"]
mod fmt_linux;
#[cfg(any())]
#[path = "backend/windows.rs"]
mod fmt_windows;

mod arch;
pub(crate) mod probe;

/// The native `x86_64` SysV zero kernel, for the Linux `calloc` assembly fast
/// path in `src/raw/libc_unix.rs` (`rimalloc_c_malloc_fast` implies it).
#[cfg(rimalloc_c_malloc_fast)]
pub(crate) use arch::zero::memzero as memzero_asm;
pub(crate) use arch::{memcpy_fast, memset_fast, memzero_fast, static_addr};

/// Highest virtual address bits of a user-space pointer: x86-64 canonical
/// user addresses end at 47 bits (even on `x86_64-unknown-none` without SSE2).
pub(crate) const MAX_VABITS: usize = if cfg!(target_arch = "x86_64") { 47 } else { 48 };

/// Defines a `static` with hidden visibility and a crate-private link name
/// on ELF targets (Linux, FreeBSD) so `static_addr!` and the ELF TLS block
/// bind directly to this image's copy without exporting a symbol. On other
/// targets it expands to an ordinary Rust static.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
macro_rules! elf_hidden_static {
    ($(#[$meta:meta])* $vis:vis static $name:ident: $ty:ty = $init:expr;) => {
        $(#[$meta])*
        #[unsafe(export_name = concat!("__rimalloc_", stringify!($name)))]
        $vis static $name: $ty = $init;
        core::arch::global_asm!(concat!(".hidden __rimalloc_", stringify!($name)));
    };
}
#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
macro_rules! elf_hidden_static {
    ($(#[$meta:meta])* $vis:vis static $name:ident: $ty:ty = $init:expr;) => {
        $(#[$meta])*
        $vis static $name: $ty = $init;
    };
}
pub(crate) use elf_hidden_static;

#[cfg(any(test, rimalloc_errno))]
pub(crate) use backend::{EINVAL, ENOMEM};

/// See [`Tls::INIT_AS_NULL`].
pub(crate) const TLS_INIT_AS_NULL: bool = <<HostPal as Pal>::Tls as Tls>::INIT_AS_NULL;
/// See [`Tls::LAZY_COLD_SLOTS`].
pub(crate) const TLS_LAZY_COLD_SLOTS: bool = <<HostPal as Pal>::Tls as Tls>::LAZY_COLD_SLOTS;

/// Reads the calling thread's slot `SLOT`, a [`ThreadSlot`] index.
#[inline(always)]
pub(crate) fn tls_get<const SLOT: usize>() -> *mut u8 {
    const {
        assert!(SLOT < ThreadSlot::COUNT, "ThreadSlot index out of range");
    }
    <<HostPal as Pal>::Tls as Tls>::get::<SLOT>()
}

/// Writes the calling thread's slot `SLOT`, a [`ThreadSlot`] index.
#[inline(always)]
pub(crate) fn tls_set<const SLOT: usize>(value: *mut u8) {
    const {
        assert!(SLOT < ThreadSlot::COUNT, "ThreadSlot index out of range");
    }
    <<HostPal as Pal>::Tls as Tls>::set::<SLOT>(value);
}

/// See [`Tls::slot_exists`].
#[inline(always)]
pub(crate) fn tls_slot_exists<const SLOT: usize>() -> bool {
    const {
        assert!(SLOT < ThreadSlot::COUNT, "ThreadSlot index out of range");
    }
    <<HostPal as Pal>::Tls as Tls>::slot_exists::<SLOT>()
}

/// See [`Tls::process_init`].
#[inline(always)]
pub(crate) fn tls_process_init() {
    <<HostPal as Pal>::Tls as Tls>::process_init();
}

/// See [`Tls::process_done`].
#[cfg(rimalloc_os_process)]
#[inline(always)]
pub(crate) fn tls_process_done() {
    <<HostPal as Pal>::Tls as Tls>::process_done();
}

/// The calling thread's validated id; see [`Tls::thread_id`].
#[inline(always)]
pub(crate) fn thread_id() -> ThreadId {
    // SAFETY: `Tls::thread_id` upholds `Pal` obligation 2 (> 1, low 2 bits 0).
    unsafe { ThreadId::new_unchecked(<<HostPal as Pal>::Tls as Tls>::thread_id().get()) }
}

// Memory operations.

/// See [`Memory::os_alloc_available_runtime`].
#[inline(always)]
pub(crate) fn os_alloc_available() -> bool {
    <<HostPal as Pal>::Memory as Memory>::os_alloc_available_runtime()
}

#[inline(always)]
pub(crate) fn mem_init() -> MemConfig {
    <<HostPal as Pal>::Memory as Memory>::mem_config()
}

#[inline(always)]
pub(crate) unsafe fn alloc(req: OsAllocRequest) -> Result<OsAlloc, OsError> {
    unsafe { <<HostPal as Pal>::Memory as Memory>::alloc(req) }
}

/// # Safety
///
/// `addr..addr + size` must be a range [`alloc`] returned.
#[inline(always)]
pub(crate) unsafe fn free(addr: NonNull<u8>, size: usize) -> Result<(), OsError> {
    unsafe { <<HostPal as Pal>::Memory as Memory>::free(addr, size) }
}

/// # Safety
///
/// `start..start + size` must lie in a range [`alloc`] returned.
#[inline(always)]
pub(crate) unsafe fn commit(start: NonNull<u8>, size: usize) -> Result<CommitOutcome, OsError> {
    unsafe { <<HostPal as Pal>::Memory as Memory>::commit(start, size) }
}

/// # Safety
///
/// `start..start + size` must lie in a range [`alloc`] returned.
#[inline(always)]
pub(crate) unsafe fn decommit(start: NonNull<u8>, size: usize) -> Result<DecommitOutcome, OsError> {
    unsafe { <<HostPal as Pal>::Memory as Memory>::decommit(start, size) }
}

/// # Safety
///
/// `start..start + size` must lie in a range [`alloc`] returned.
#[inline(always)]
pub(crate) unsafe fn reset(start: NonNull<u8>, size: usize) -> Result<(), OsError> {
    unsafe { <<HostPal as Pal>::Memory as Memory>::reset(start, size) }
}

/// # Safety
///
/// `start..start + size` must lie in a range [`alloc`] returned.
#[inline(always)]
pub(crate) unsafe fn reuse(start: NonNull<u8>, size: usize) -> Result<(), OsError> {
    unsafe { <<HostPal as Pal>::Memory as Memory>::reuse(start, size) }
}

/// # Safety
///
/// `start..start + size` must lie in a range [`alloc`] returned.
#[inline(always)]
pub(crate) unsafe fn protect(
    start: NonNull<u8>,
    size: usize,
    access: PageAccess,
) -> Result<(), OsError> {
    unsafe { <<HostPal as Pal>::Memory as Memory>::protect(start, size, access) }
}

/// See [`Memory::SUPPORTS_ALIGNED_HINT`].
pub(crate) const SUPPORTS_ALIGNED_HINT: bool =
    <<HostPal as Pal>::Memory as Memory>::SUPPORTS_ALIGNED_HINT;
/// See [`Memory::TRANSPARENT_HUGE_PAGES`].
pub(crate) const HAS_TRANSPARENT_HUGE_PAGES: bool =
    <<HostPal as Pal>::Memory as Memory>::TRANSPARENT_HUGE_PAGES;
/// See [`Memory::EXPLICIT_LARGE_OS_PAGES`].
pub(crate) const EXPLICIT_LARGE_OS_PAGES: bool =
    <<HostPal as Pal>::Memory as Memory>::EXPLICIT_LARGE_OS_PAGES;
/// See [`Memory::HAS_VIRTUAL_RESERVE`].
pub(crate) const HAS_VIRTUAL_RESERVE: bool =
    <<HostPal as Pal>::Memory as Memory>::HAS_VIRTUAL_RESERVE;
/// See [`Memory::ADDRESS_BASE`].
pub(crate) const HAS_ADDRESS_BASE: bool = <<HostPal as Pal>::Memory as Memory>::ADDRESS_BASE;
/// See [`Memory::FOREIGN_POINTERS`].
pub(crate) const HAS_FOREIGN_POINTERS: bool =
    <<HostPal as Pal>::Memory as Memory>::FOREIGN_POINTERS;
/// See [`Memory::ARENA_RESERVE_BYTES_BY_DEFAULT`].
pub(crate) const ARENA_RESERVE_BYTES_BY_DEFAULT: usize =
    <<HostPal as Pal>::Memory as Memory>::ARENA_RESERVE_BYTES_BY_DEFAULT;
/// See [`Memory::ALLOW_THP_BY_DEFAULT`].
pub(crate) const ALLOW_THP_BY_DEFAULT: bool =
    <<HostPal as Pal>::Memory as Memory>::ALLOW_THP_BY_DEFAULT;
/// See [`Memory::PAGEMAP_COMMIT_BY_DEFAULT`].
pub(crate) const PAGEMAP_COMMIT_BY_DEFAULT: bool =
    <<HostPal as Pal>::Memory as Memory>::PAGEMAP_COMMIT_BY_DEFAULT;
/// See [`Services::GETENV_DURING_PRELOAD`].
pub(crate) const GETENV_DURING_PRELOAD: bool =
    <<HostPal as Pal>::Services as Services>::GETENV_DURING_PRELOAD;
/// See [`Services::RANDOM_BUF_DURING_HEAP_INIT`].
pub(crate) const RANDOM_BUF_DURING_HEAP_INIT: bool =
    <<HostPal as Pal>::Services as Services>::RANDOM_BUF_DURING_HEAP_INIT;

/// See [`Memory::thp_enable`].
///
/// # Safety
///
/// `addr..addr + size` must be memory this allocator manages.
#[inline(always)]
pub(crate) unsafe fn thp_enable(addr: NonNull<u8>, size: usize) {
    unsafe { <<HostPal as Pal>::Memory as Memory>::thp_enable(addr, size) }
}

/// See [`Memory::thp_collapse`].
///
/// # Safety
///
/// `addr..addr + size` must be memory this allocator manages.
#[inline(always)]
pub(crate) unsafe fn thp_collapse(addr: NonNull<u8>, size: usize) {
    unsafe { <<HostPal as Pal>::Memory as Memory>::thp_collapse(addr, size) }
}

// Threads.

/// # Safety
///
/// Must be called once, during process initialization.
#[inline(always)]
pub(crate) unsafe fn thread_exit_hook_install(on_exit: unsafe extern "C" fn(*mut c_void)) {
    unsafe { <<HostPal as Pal>::Threads as Threads>::exit_hook_install(on_exit) }
}

/// # Safety
///
/// Must be called during process teardown.
#[cfg(rimalloc_os_process)]
#[inline(always)]
pub(crate) unsafe fn thread_exit_hook_remove() {
    unsafe { <<HostPal as Pal>::Threads as Threads>::exit_hook_remove() }
}

/// # Safety
///
/// `token`, when `Some`, must stay live until the calling thread exits or arms
/// another token.
#[inline(always)]
pub(crate) unsafe fn thread_exit_hook_arm(token: Option<NonNull<c_void>>) {
    unsafe { <<HostPal as Pal>::Threads as Threads>::exit_hook_arm(token) }
}

#[inline(always)]
pub(crate) fn thread_is_in_threadpool() -> bool {
    <<HostPal as Pal>::Threads as Threads>::is_in_threadpool()
}

#[inline(always)]
pub(crate) fn thread_yield() {
    <<HostPal as Pal>::Threads as Threads>::yield_now();
}

// Services.

/// Ends the process abnormally.
#[inline(always)]
pub(crate) fn abort() -> ! {
    <<HostPal as Pal>::Services as Services>::abort()
}

/// See [`Services::clock_now_ms`].
#[inline(always)]
pub(crate) fn clock_now_ms() -> Option<i64> {
    <<HostPal as Pal>::Services as Services>::clock_now_ms()
}

/// Milliseconds on a monotonic clock; zero without one.
#[inline(always)]
pub(crate) fn clock_now() -> i64 {
    clock_now_ms().unwrap_or(0)
}

#[inline(always)]
pub(crate) fn random_buf(buf: &mut [u8]) -> bool {
    <<HostPal as Pal>::Services as Services>::random_buf(buf)
}

#[inline(always)]
pub(crate) fn write_stderr(msg: &[u8]) {
    <<HostPal as Pal>::Services as Services>::write_stderr(msg);
}

/// See [`Services::missing_cpu_feature`].
#[inline(always)]
pub(crate) fn missing_cpu_feature() -> Option<&'static str> {
    <<HostPal as Pal>::Services as Services>::missing_cpu_feature()
}

#[inline(always)]
pub(crate) fn getenv(name: &CStr, result: &mut [u8]) -> Result<Option<usize>, ()> {
    <<HostPal as Pal>::Services as Services>::getenv(name, result)
}

#[inline(always)]
pub(crate) fn numa_node() -> usize {
    <<HostPal as Pal>::Services as Services>::numa_node()
}

#[inline(always)]
pub(crate) fn numa_node_mask() -> NumaNodeMask {
    <<HostPal as Pal>::Services as Services>::numa_node_mask()
}

#[inline(always)]
pub(crate) fn numa_cpu_node_mask() -> Option<NumaNodeMask> {
    <<HostPal as Pal>::Services as Services>::numa_cpu_node_mask()
}

#[inline(always)]
pub(crate) fn numa_nearest_node(node: u8, candidates: NumaNodeMask) -> Option<u8> {
    <<HostPal as Pal>::Services as Services>::numa_nearest_node(node, candidates)
}

#[cfg(rimalloc_os_process)]
#[inline(always)]
pub(crate) fn process_info(pinfo: ProcessInfo) -> ProcessInfo {
    <<HostPal as Pal>::Services as Services>::process_info(pinfo)
}

/// Reads the calling thread's `errno`, where there is one (`0` otherwise).
/// Hosted-only: never part of the core `Pal` contract.
#[cfg(any(test, rimalloc_errno_get))]
#[inline(always)]
pub(crate) fn get_errno() -> c_int {
    backend::get_errno()
}

/// Publishes `err` to the calling thread's `errno`, where there is one.
/// Hosted-only: never part of the core `Pal` contract.
#[cfg(any(test, rimalloc_errno))]
#[inline(always)]
pub(crate) fn set_errno(err: c_int) {
    backend::set_errno(err);
}

/// See [`Services::HAS_FORK`].
pub(crate) const HAS_FORK: bool = <<HostPal as Pal>::Services as Services>::HAS_FORK;

/// See [`Services::register_fork_handlers`]. Miri has no `fork`.
#[inline(always)]
pub(crate) fn register_fork_handlers(
    prepare: extern "C" fn(),
    parent: extern "C" fn(),
    child: extern "C" fn(),
) {
    if cfg!(not(miri)) {
        <<HostPal as Pal>::Services as Services>::register_fork_handlers(prepare, parent, child);
    }
}

// Process lifecycle: the entry points a hosted backend's loader hooks call.

/// # Safety
///
/// Must be called only by the process attach constructor or an equivalent
/// process initialization path.
#[cfg(rimalloc_os_process)]
#[inline(never)]
pub(crate) unsafe extern "C" fn process_attach() {
    unsafe { crate::allocator::init::process_init() }
}

/// # Safety
///
/// Must be called only by the process detach destructor or an equivalent
/// process teardown path.
#[cfg(rimalloc_os_process)]
#[inline(never)]
pub(crate) unsafe extern "C" fn process_detach() {
    unsafe { crate::allocator::init::process_done() }
}

#[cfg(test)]
pub(crate) mod tests;
