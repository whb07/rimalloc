//! Platform abstraction layer.
//!
//! One backend module is chosen at compile time for the target; the rest of the
//! crate talks to it only through the traits in [`contract`]. The allocator
//! core sits above this module and never tests a target OS or architecture.

mod contract;

#[cfg(any(test, mi_export_libc_aliases, mi_osx_interpose, mi_export_msvc_aliases))]
use core::ffi::c_int;
use core::ffi::{CStr, c_void};
use core::ptr::NonNull;

use crate::types::{ThreadHeap, ThreadId};
use backend::Os;
#[cfg(mi_os_process)]
pub(crate) use contract::ProcessInfo;
pub(crate) use contract::{
    CommitMode, CommitOutcome, DecommitOutcome, LargePageRequest, Memory, OsAlloc, OsAllocRequest,
    OsError, OsMemConfig, PageAccess, RawLock, Services, ThreadSlot, Threads, Tls,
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
    // Checked first so `--cfg mi_pal="hooks"` can run the no-OS backend on a
    // host target as well as on bare metal (`target_os = "none"`).
    any(mi_pal = "hooks", target_os = "none") => {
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

#[cfg(all(
    target_family = "unix",
    not(mi_pal = "hooks"),
    not(mi_c_malloc_fast),
    not(miri),
    any(test, all(mi_export_libc_aliases, not(mi_sanitizer_runtime)))
))]
pub(crate) unsafe fn bootstrap_mmap(size: usize) -> Option<NonNull<u8>> {
    use backend::sys;
    let base = unsafe {
        sys::mmap(
            core::ptr::null_mut(),
            size,
            sys::PROT_READ | sys::PROT_WRITE,
            sys::MAP_PRIVATE | sys::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    if base.is_null() || base == sys::MAP_FAILED {
        None
    } else {
        NonNull::new(base.cast::<u8>())
    }
}

#[cfg(all(
    target_family = "unix",
    not(mi_pal = "hooks"),
    not(mi_c_malloc_fast),
    not(miri),
    any(test, all(mi_export_libc_aliases, not(mi_sanitizer_runtime)))
))]
pub(crate) unsafe fn bootstrap_munmap(addr: NonNull<u8>, size: usize) {
    let _ = unsafe { backend::sys::munmap(addr.as_ptr().cast::<c_void>(), size) };
}

cfg_select! {
    // The x86-64 copy is written with SSE2, which kernel targets leave off.
    all(target_arch = "x86_64", target_feature = "sse2") => {
        #[path = "arch/x86_64.rs"]
        mod arch;
    }
    _ => {
        #[path = "arch/generic.rs"]
        mod arch;
    }
}

#[cfg(mi_c_malloc_fast)]
pub(crate) use arch::CPU_STOSB_MAX;
pub(crate) use arch::{cpu_init, memcpy_fast, memset_fast, static_addr, table_or_inline_element};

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

pub(crate) use backend::Lock;
#[cfg(any(test, mi_export_libc_aliases, mi_osx_interpose, mi_export_msvc_aliases))]
pub(crate) use backend::{EINVAL, ENOMEM};

/// RAII guard for short local IRQ-critical bitmap handoffs; zero-sized no-op
/// on every hosted OS backend.
///
/// `!Send + !Sync` so a guard cannot be dropped on a different thread/CPU.
pub(crate) struct IrqGuard(
    <Os as Services>::IrqState,
    core::marker::PhantomData<*const ()>,
);

#[cfg(not(any(mi_pal = "hooks", target_os = "none")))]
const _: () = assert!(size_of::<IrqGuard>() == 0);

impl IrqGuard {
    #[inline(always)]
    #[allow(clippy::unit_arg)]
    pub(crate) fn enter() -> Self {
        Self(<Os as Services>::irq_enter(), core::marker::PhantomData)
    }
}

impl Drop for IrqGuard {
    #[inline(always)]
    #[allow(clippy::unit_arg)]
    fn drop(&mut self) {
        // SAFETY: `self.0` was returned by `irq_enter` on this thread/CPU.
        unsafe { <Os as Services>::irq_exit(self.0) };
    }
}

/// See [`Tls::INIT_AS_NULL`].
pub(crate) const TLS_INIT_AS_NULL: bool = <backend::Tls as Tls>::INIT_AS_NULL;
/// See [`Tls::LAZY_COLD_SLOTS`].
pub(crate) const TLS_LAZY_COLD_SLOTS: bool = <backend::Tls as Tls>::LAZY_COLD_SLOTS;

/// Reads the calling thread's slot `SLOT`, a [`ThreadSlot`] index.
#[inline(always)]
pub(crate) fn tls_get<const SLOT: usize>() -> *mut c_void {
    const {
        assert!(SLOT < ThreadSlot::COUNT, "ThreadSlot index out of range");
    }
    <backend::Tls as Tls>::get::<SLOT>()
}

/// Writes the calling thread's slot `SLOT`, a [`ThreadSlot`] index.
#[inline(always)]
pub(crate) fn tls_set<const SLOT: usize>(value: *mut c_void) {
    const {
        assert!(SLOT < ThreadSlot::COUNT, "ThreadSlot index out of range");
    }
    <backend::Tls as Tls>::set::<SLOT>(value);
}

/// See [`Tls::slot_exists`].
#[inline(always)]
pub(crate) fn tls_slot_exists<const SLOT: usize>() -> bool {
    const {
        assert!(SLOT < ThreadSlot::COUNT, "ThreadSlot index out of range");
    }
    <backend::Tls as Tls>::slot_exists::<SLOT>()
}

/// See [`Tls::process_init`].
#[inline(always)]
pub(crate) fn tls_process_init() {
    <backend::Tls as Tls>::process_init();
}

/// See [`Tls::process_done`].
#[cfg(mi_os_process)]
pub(crate) fn tls_process_done() {
    <backend::Tls as Tls>::process_done();
}

/// The calling thread's validated id; see [`Tls::thread_id`].
#[inline(always)]
pub(crate) fn thread_id() -> ThreadId {
    <backend::Tls as Tls>::thread_id()
}

// Memory operations.

/// See [`Memory::os_alloc_available`].
#[inline(always)]
pub(crate) fn os_alloc_available() -> bool {
    <Os as Memory>::os_alloc_available()
}

/// See [`Memory::address_base`].
#[inline(always)]
pub(crate) fn address_base() -> usize {
    <Os as Memory>::address_base()
}

/// See [`Memory::address_span`].
#[inline(always)]
pub(crate) fn address_span() -> usize {
    <Os as Memory>::address_span()
}

#[inline(always)]
pub(crate) fn mem_init(config: &mut OsMemConfig, allow_thp: bool) {
    <Os as Memory>::mem_init(config, allow_thp);
}

#[inline(always)]
pub(crate) unsafe fn alloc(req: OsAllocRequest) -> Result<OsAlloc, OsError> {
    unsafe { <Os as Memory>::alloc(req) }
}

/// # Safety
///
/// `addr..addr + size` must be a range [`alloc`] returned.
#[inline(always)]
pub(crate) unsafe fn free(addr: NonNull<u8>, size: usize) -> Result<(), OsError> {
    unsafe { <Os as Memory>::free(addr, size) }
}

/// # Safety
///
/// `start..start + size` must lie in a range [`alloc`] returned.
#[inline(always)]
pub(crate) unsafe fn commit(start: NonNull<u8>, size: usize) -> Result<CommitOutcome, OsError> {
    unsafe { <Os as Memory>::commit(start, size) }
}

/// # Safety
///
/// `start..start + size` must lie in a range [`alloc`] returned.
#[inline(always)]
pub(crate) unsafe fn decommit(start: NonNull<u8>, size: usize) -> Result<DecommitOutcome, OsError> {
    unsafe { <Os as Memory>::decommit(start, size) }
}

/// # Safety
///
/// `start..start + size` must lie in a range [`alloc`] returned.
#[inline(always)]
pub(crate) unsafe fn reset(start: NonNull<u8>, size: usize) -> Result<(), OsError> {
    unsafe { <Os as Memory>::reset(start, size) }
}

/// # Safety
///
/// `start..start + size` must lie in a range [`alloc`] returned.
#[inline(always)]
pub(crate) unsafe fn reuse(start: NonNull<u8>, size: usize) -> Result<(), OsError> {
    unsafe { <Os as Memory>::reuse(start, size) }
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
    unsafe { <Os as Memory>::protect(start, size, access) }
}

/// See [`Memory::SUPPORTS_ALIGNED_HINT`].
pub(crate) const SUPPORTS_ALIGNED_HINT: bool = <Os as Memory>::SUPPORTS_ALIGNED_HINT;
/// See [`Memory::TRANSPARENT_HUGE_PAGES`].
pub(crate) const HAS_TRANSPARENT_HUGE_PAGES: bool = <Os as Memory>::TRANSPARENT_HUGE_PAGES;
/// See [`Memory::ADDRESS_BASE`].
pub(crate) const HAS_ADDRESS_BASE: bool = <Os as Memory>::ADDRESS_BASE;
/// See [`Memory::can_decommit`].
#[inline(always)]
pub(crate) fn can_decommit() -> bool {
    <Os as Memory>::can_decommit()
}

/// See [`Memory::arena_min_size`].
#[inline(always)]
pub(crate) fn arena_min_size() -> usize {
    <Os as Memory>::arena_min_size()
}
/// See [`Memory::FOREIGN_POINTERS`].
pub(crate) const HAS_FOREIGN_POINTERS: bool = <Os as Memory>::FOREIGN_POINTERS;
/// See [`Memory::ARENA_RESERVE_KIB_BY_DEFAULT`].
pub(crate) const ARENA_RESERVE_KIB_BY_DEFAULT: usize = <Os as Memory>::ARENA_RESERVE_KIB_BY_DEFAULT;
/// See [`Memory::ALLOW_THP_BY_DEFAULT`].
pub(crate) const ALLOW_THP_BY_DEFAULT: bool = <Os as Memory>::ALLOW_THP_BY_DEFAULT;
/// See [`Memory::PAGEMAP_COMMIT_BY_DEFAULT`].
pub(crate) const PAGEMAP_COMMIT_BY_DEFAULT: bool = <Os as Memory>::PAGEMAP_COMMIT_BY_DEFAULT;
/// See [`Services::GETENV_DURING_PRELOAD`].
pub(crate) const GETENV_DURING_PRELOAD: bool = <Os as Services>::GETENV_DURING_PRELOAD;
/// See [`Services::RANDOM_BUF_DURING_HEAP_INIT`].
pub(crate) const RANDOM_BUF_DURING_HEAP_INIT: bool = <Os as Services>::RANDOM_BUF_DURING_HEAP_INIT;

/// See [`Memory::thp_enable`].
///
/// # Safety
///
/// `addr..addr + size` must be memory this allocator manages.
#[inline(always)]
pub(crate) unsafe fn thp_enable(addr: NonNull<u8>, size: usize, allow_thp: bool) {
    unsafe { <Os as Memory>::thp_enable(addr, size, allow_thp) }
}

// Threads.

/// # Safety
///
/// Must be called once, during process initialization.
#[inline(always)]
pub(crate) unsafe fn thread_exit_hook_install() {
    unsafe { <Os as Threads>::exit_hook_install() }
}

/// # Safety
///
/// Must be called during process teardown.
#[cfg(mi_os_process)]
#[inline(always)]
pub(crate) unsafe fn thread_exit_hook_remove() {
    unsafe { <Os as Threads>::exit_hook_remove() }
}

/// # Safety
///
/// `theap`, when `Some`, must stay live until the calling thread exits or arms
/// another heap.
#[inline(always)]
pub(crate) unsafe fn thread_exit_hook_arm(theap: Option<NonNull<ThreadHeap>>) {
    unsafe { <Os as Threads>::exit_hook_arm(theap) }
}

#[inline(always)]
pub(crate) fn thread_is_in_threadpool() -> bool {
    <Os as Threads>::is_in_threadpool()
}

#[inline(always)]
pub(crate) fn thread_yield() {
    <Os as Threads>::yield_now();
}

// Services.

/// Ends the process abnormally.
#[inline(always)]
pub(crate) fn abort() -> ! {
    <Os as Services>::abort()
}

/// See [`Services::clock_now_ms`].
#[inline(always)]
pub(crate) fn clock_now_ms() -> Option<i64> {
    <Os as Services>::clock_now_ms()
}

/// Milliseconds on a monotonic clock; zero without one.
#[inline(always)]
pub(crate) fn clock_now() -> i64 {
    clock_now_ms().unwrap_or(0)
}

/// See [`Services::random_buf_ready`].
#[inline(always)]
pub(crate) fn random_buf_ready() -> bool {
    <Os as Services>::random_buf_ready()
}

#[inline(always)]
pub(crate) fn random_buf(buf: &mut [u8]) -> bool {
    <Os as Services>::random_buf(buf)
}

#[inline(always)]
pub(crate) fn write_stderr(msg: &[u8]) {
    <Os as Services>::write_stderr(msg);
}

#[inline(always)]
pub(crate) fn getenv(name: &CStr, result: &mut [u8]) -> Option<usize> {
    <Os as Services>::getenv(name, result)
}

#[inline(always)]
pub(crate) fn numa_node() -> usize {
    <Os as Services>::numa_node()
}

#[inline(always)]
pub(crate) fn numa_node_count() -> usize {
    <Os as Services>::numa_node_count()
}

#[cfg(mi_os_process)]
#[inline(always)]
pub(crate) fn process_info(pinfo: &mut ProcessInfo) {
    <Os as Services>::process_info(pinfo);
}

/// Reads the calling thread's `errno`, where there is one (`0` otherwise).
#[cfg(any(test, mi_export_libc_aliases, mi_osx_interpose))]
#[inline(always)]
pub(crate) fn get_errno() -> c_int {
    <Os as Services>::get_errno()
}

/// Publishes `err` to the calling thread's `errno`, where there is one.
#[cfg(any(test, mi_export_libc_aliases, mi_osx_interpose, mi_export_msvc_aliases))]
#[inline(always)]
pub(crate) fn set_errno(err: c_int) {
    <Os as Services>::set_errno(err);
}

/// See [`Services::register_fork_handlers`]. Miri has no `fork`.
#[inline(always)]
pub(crate) fn register_fork_handlers(
    prepare: extern "C" fn(),
    parent: extern "C" fn(),
    child: extern "C" fn(),
) {
    if cfg!(not(miri)) {
        <Os as Services>::register_fork_handlers(prepare, parent, child);
    }
}

// Process lifecycle: the entry points a hosted backend's loader hooks call.

/// # Safety
///
/// Must be called only by the process attach constructor or an equivalent
/// process initialization path.
#[cfg(mi_os_process)]
#[inline(never)]
pub(crate) unsafe extern "C" fn mi_process_attach() {
    unsafe { crate::allocator::init::_mi_auto_process_init() }
}

/// # Safety
///
/// Must be called only by the process detach destructor or an equivalent
/// process teardown path.
#[cfg(mi_os_process)]
#[inline(never)]
pub(crate) unsafe extern "C" fn mi_process_detach() {
    unsafe { crate::allocator::init::_mi_auto_process_done() }
}

#[cfg(test)]
mod tests;
