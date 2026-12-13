//! Platform abstraction layer: the only code that knows which operating system
//! or CPU it is built for (PAL_SPEC.md section 6).
//!
//! One backend is selected here, once. The allocator core calls the functions
//! and reads the constants below and contains no target predicates.

pub(crate) mod contract;

use core::ffi::{c_char, c_int, c_void};

use backend::Os;
use contract::{Memory, Services, Threads, Tls};
pub(crate) use contract::{RawLock, ThreadSlot, mi_os_mem_config_t};

use crate::types::{mi_msecs_t, mi_process_info_t, mi_theap_t, mi_threadid_t};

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

cfg_select! {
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
        // The C ABI layer's bootstrap allocator maps memory before the
        // allocator is up.
        #[allow(unused_imports)]
        pub(crate) use backend::sys;
    }
    all(target_os = "macos", any(target_arch = "x86_64", target_arch = "aarch64")) => {
        #[path = "backend/apple.rs"]
        mod backend;
        // The C ABI layer's bootstrap allocator maps memory before the
        // allocator is up.
        #[allow(unused_imports)]
        pub(crate) use backend::sys;
    }
    all(target_os = "freebsd", target_arch = "x86_64") => {
        #[path = "backend/freebsd.rs"]
        mod backend;
        // The C ABI layer's bootstrap allocator maps memory before the
        // allocator is up.
        #[allow(unused_imports)]
        pub(crate) use backend::sys;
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
        compile_error!(
            "rimalloc does not support this target: no platform backend claims it (PAL_SPEC.md section 5)"
        );
    }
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

pub use arch::{_mi_memcpy, _mi_memset};
pub(crate) use arch::{cpu_init, pic_static, static_addr, table_or_inline_element};

/// Highest virtual address bits of a user-space pointer: x86-64 canonical
/// user addresses end at 47 bits (even on `x86_64-unknown-none` without SSE2).
pub(crate) const MAX_VABITS: usize = if cfg!(target_arch = "x86_64") {
    47
} else {
    48
};

/// Gives the unmangled static named here hidden visibility, so that it never
/// leaves the linked image: `static_addr!` may then address it directly, and
/// the thread-local block's initial image binds to this image's copy.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
macro_rules! hidden_static {
    ($name:literal) => {
        core::arch::global_asm!(concat!(".hidden ", $name));
    };
}
#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
macro_rules! hidden_static {
    ($name:literal) => {};
}
pub(crate) use hidden_static;
#[cfg(mi_c_malloc_fast)]
pub(crate) use arch::_mi_cpu_stosb_max;
pub use backend::c_wchar;
pub(crate) use backend::{EAGAIN, EFAULT, EINVAL, ENOMEM, EOVERFLOW, Lock};

/// See [`Tls::INIT_AS_NULL`].
pub(crate) const TLS_INIT_AS_NULL: bool = <backend::Tls as Tls>::INIT_AS_NULL;
/// See [`Tls::LAZY_COLD_SLOTS`].
pub(crate) const TLS_LAZY_COLD_SLOTS: bool = <backend::Tls as Tls>::LAZY_COLD_SLOTS;

/// Reads the calling thread's slot `SLOT`, a [`ThreadSlot`] index.
#[inline(always)]
pub(crate) fn tls_get<const SLOT: usize>() -> *mut c_void {
    <backend::Tls as Tls>::get::<SLOT>()
}

/// Writes the calling thread's slot `SLOT`, a [`ThreadSlot`] index.
#[inline(always)]
pub(crate) fn tls_set<const SLOT: usize>(value: *mut c_void) {
    <backend::Tls as Tls>::set::<SLOT>(value);
}

/// See [`Tls::slot_exists`].
#[inline(always)]
pub(crate) fn tls_slot_exists<const SLOT: usize>() -> bool {
    <backend::Tls as Tls>::slot_exists::<SLOT>()
}

/// See [`Tls::process_done`].
pub(crate) fn tls_process_done() {
    <backend::Tls as Tls>::process_done();
}

/// The calling thread's id; see [`Tls::thread_id`].
#[inline(always)]
pub(crate) fn _mi_prim_thread_id() -> mi_threadid_t {
    <backend::Tls as Tls>::thread_id()
}

// Memory: upstream's primitive names and signatures. The ones the C parity
// probes call directly keep an unmangled name under `mi_internal_c_probe`.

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

/// # Safety
///
/// `config`, when non-null, must point to writable configuration storage.
#[inline(always)]
pub(crate) unsafe extern "C" fn _mi_prim_mem_init(config: *mut mi_os_mem_config_t) {
    unsafe { <Os as Memory>::mem_init(config) }
}

/// # Safety
///
/// `is_large`, `is_zero` and `addr`, when non-null, must be writable for the
/// duration of the call.
#[cfg_attr(not(mi_internal_c_probe), inline(always))]
#[cfg_attr(mi_internal_c_probe, unsafe(no_mangle))]
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe extern "C" fn _mi_prim_alloc(
    hint_addr: *mut c_void,
    size: usize,
    try_alignment: usize,
    commit: bool,
    allow_large: bool,
    is_large: *mut bool,
    is_zero: *mut bool,
    addr: *mut *mut c_void,
) -> c_int {
    unsafe {
        <Os as Memory>::alloc(
            hint_addr,
            size,
            try_alignment,
            commit,
            allow_large,
            is_large,
            is_zero,
            addr,
        )
    }
}

/// # Safety
///
/// `addr..addr + size` must be a range `_mi_prim_alloc` returned.
#[cfg_attr(not(mi_internal_c_probe), inline(always))]
#[cfg_attr(mi_internal_c_probe, unsafe(no_mangle))]
pub(crate) unsafe extern "C" fn _mi_prim_free(addr: *mut c_void, size: usize) -> c_int {
    unsafe { <Os as Memory>::free(addr, size) }
}

/// # Safety
///
/// `start..start + size` must lie in a range `_mi_prim_alloc` returned.
/// `is_zero`, when non-null, must be writable.
#[cfg_attr(not(mi_internal_c_probe), inline(always))]
#[cfg_attr(mi_internal_c_probe, unsafe(no_mangle))]
pub(crate) unsafe extern "C" fn _mi_prim_commit(
    start: *mut c_void,
    size: usize,
    is_zero: *mut bool,
) -> c_int {
    unsafe { <Os as Memory>::commit(start, size, is_zero) }
}

/// # Safety
///
/// `start..start + size` must lie in a range `_mi_prim_alloc` returned.
/// `needs_recommit`, when non-null, must be writable.
#[cfg_attr(not(mi_internal_c_probe), inline(always))]
#[cfg_attr(mi_internal_c_probe, unsafe(no_mangle))]
pub(crate) unsafe extern "C" fn _mi_prim_decommit(
    start: *mut c_void,
    size: usize,
    needs_recommit: *mut bool,
) -> c_int {
    unsafe { <Os as Memory>::decommit(start, size, needs_recommit) }
}

/// # Safety
///
/// `start..start + size` must lie in a range `_mi_prim_alloc` returned.
#[cfg_attr(not(mi_internal_c_probe), inline(always))]
#[cfg_attr(mi_internal_c_probe, unsafe(no_mangle))]
pub(crate) unsafe extern "C" fn _mi_prim_reset(start: *mut c_void, size: usize) -> c_int {
    unsafe { <Os as Memory>::reset(start, size) }
}

/// # Safety
///
/// `start..start + size` must lie in a range `_mi_prim_alloc` returned.
#[inline(always)]
pub(crate) unsafe extern "C" fn _mi_prim_reuse(start: *mut c_void, size: usize) -> c_int {
    unsafe { <Os as Memory>::reuse(start, size) }
}

/// # Safety
///
/// `start..start + size` must lie in a range `_mi_prim_alloc` returned.
#[cfg_attr(not(mi_internal_c_probe), inline(always))]
#[cfg_attr(mi_internal_c_probe, unsafe(no_mangle))]
pub(crate) unsafe extern "C" fn _mi_prim_protect(
    start: *mut c_void,
    size: usize,
    protect: bool,
) -> c_int {
    unsafe { <Os as Memory>::protect(start, size, protect) }
}

/// # Safety
///
/// `is_zero` and `addr`, when non-null, must be writable for the duration of
/// the call.
#[inline(always)]
pub(crate) unsafe extern "C" fn _mi_prim_alloc_huge_os_pages(
    hint_addr: *mut c_void,
    size: usize,
    numa_node: c_int,
    is_zero: *mut bool,
    addr: *mut *mut c_void,
) -> c_int {
    unsafe { <Os as Memory>::alloc_huge_os_pages(hint_addr, size, numa_node, is_zero, addr) }
}

/// See [`Memory::TRANSPARENT_HUGE_PAGES`].
pub(crate) const HAS_TRANSPARENT_HUGE_PAGES: bool = <Os as Memory>::TRANSPARENT_HUGE_PAGES;
/// See [`Memory::ADDRESS_BASE`].
pub(crate) const HAS_ADDRESS_BASE: bool = <Os as Memory>::ADDRESS_BASE;
/// See [`Memory::CAN_DECOMMIT`].
pub(crate) const CAN_DECOMMIT: bool = <Os as Memory>::CAN_DECOMMIT;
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
pub(crate) unsafe fn _mi_prim_thp_enable(addr: *mut c_void, size: usize) {
    unsafe { <Os as Memory>::thp_enable(addr, size) }
}

// Threads.

/// # Safety
///
/// Must be called once, during process initialization.
#[inline(always)]
pub(crate) unsafe extern "C" fn _mi_prim_thread_init_auto_done() {
    unsafe { <Os as Threads>::exit_hook_install() }
}

/// # Safety
///
/// Must be called during process teardown.
#[inline(always)]
pub(crate) unsafe extern "C" fn _mi_prim_thread_done_auto_done() {
    unsafe { <Os as Threads>::exit_hook_remove() }
}

/// # Safety
///
/// `theap` must be null or a thread heap that stays live until the calling
/// thread exits or associates another.
#[inline(always)]
pub(crate) unsafe extern "C" fn _mi_prim_thread_associate_default_theap(theap: *mut mi_theap_t) {
    unsafe { <Os as Threads>::exit_hook_arm(theap) }
}

#[inline(always)]
pub(crate) fn _mi_prim_thread_is_in_threadpool() -> bool {
    <Os as Threads>::is_in_threadpool()
}

#[inline(always)]
pub(crate) fn _mi_prim_thread_yield() {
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
pub(crate) fn clock_now_ms() -> Option<mi_msecs_t> {
    <Os as Services>::clock_now_ms()
}

/// Milliseconds on a monotonic clock; zero without one.
#[inline(always)]
pub(crate) fn _mi_prim_clock_now() -> mi_msecs_t {
    clock_now_ms().unwrap_or(0)
}

/// See [`Services::random_buf_ready`].
#[inline(always)]
pub(crate) fn random_buf_ready() -> bool {
    <Os as Services>::random_buf_ready()
}

/// # Safety
///
/// `buf` must be writable for `buf_len` bytes.
#[inline(always)]
pub(crate) unsafe extern "C" fn _mi_prim_random_buf(buf: *mut c_void, buf_len: usize) -> bool {
    unsafe { <Os as Services>::random_buf(buf, buf_len) }
}

/// # Safety
///
/// `msg` must be null or point to a nul-terminated C string.
#[inline(always)]
pub(crate) unsafe extern "C" fn _mi_prim_out_stderr(msg: *const c_char) {
    unsafe { <Os as Services>::out_stderr(msg) }
}

/// See [`Services::is_stdio_stream`].
#[inline(always)]
pub(crate) fn is_stdio_stream(stream: *mut c_void) -> bool {
    <Os as Services>::is_stdio_stream(stream)
}

/// # Safety
///
/// `name` must be null or point to a nul-terminated C string. `result` must be
/// writable for `result_size` bytes.
#[inline(always)]
pub(crate) unsafe extern "C" fn _mi_prim_getenv(
    name: *const c_char,
    result: *mut c_char,
    result_size: usize,
) -> bool {
    unsafe { <Os as Services>::getenv(name, result, result_size) }
}

/// See [`Services::c_getenv`].
///
/// # Safety
///
/// `name` must point to a nul-terminated C string.
#[inline(always)]
pub(crate) unsafe fn c_getenv(name: *const c_char) -> *const c_char {
    unsafe { <Os as Services>::c_getenv(name) }
}

#[inline(always)]
pub(crate) fn _mi_prim_numa_node() -> usize {
    <Os as Services>::numa_node()
}

#[inline(always)]
pub(crate) fn _mi_prim_numa_node_count() -> usize {
    <Os as Services>::numa_node_count()
}

/// # Safety
///
/// `pinfo`, when non-null, must point to writable process-info storage.
#[inline(always)]
pub(crate) unsafe extern "C" fn _mi_prim_process_info(pinfo: *mut mi_process_info_t) {
    unsafe { <Os as Services>::process_info(pinfo) }
}

/// Publishes `err` to the calling thread's `errno`, where there is one.
#[inline(always)]
pub(crate) fn mi_set_errno(err: c_int) {
    <Os as Services>::set_errno(err);
}

/// See [`Services::realpath`].
///
/// # Safety
///
/// `name` must point to a nul-terminated C string and `resolved` to storage
/// for a path of [`path_max`] bytes and its terminator.
#[inline(always)]
pub(crate) unsafe fn realpath(name: *const c_char, resolved: *mut c_char) -> *mut c_char {
    unsafe { <Os as Services>::realpath(name, resolved) }
}

/// See [`Services::path_max`].
#[inline(always)]
pub(crate) fn path_max() -> isize {
    <Os as Services>::path_max()
}

/// See [`Services::cxx_get_new_handler`].
#[inline(always)]
pub(crate) fn cxx_get_new_handler() -> *mut c_void {
    <Os as Services>::cxx_get_new_handler()
}

/// See [`Services::register_fork_handlers`]. Miri has no `fork`.
#[inline(always)]
pub(crate) fn _mi_prim_register_fork_handlers(
    prepare: extern "C" fn(),
    parent: extern "C" fn(),
    child: extern "C" fn(),
) {
    if cfg!(not(miri)) {
        <Os as Services>::register_fork_handlers(prepare, parent, child);
    }
}

/// True if the platform redirects the C allocator to this one by patching
/// the process (upstream's Windows redirection). No backend does.
#[inline(always)]
pub(crate) fn _mi_is_redirected() -> bool {
    false
}

/// Platform allocator setup; `message`, when non-null, receives a diagnostic
/// string or null. Nothing to do on any current backend.
///
/// # Safety
///
/// `message`, when non-null, must be writable.
#[inline(always)]
pub(crate) unsafe fn _mi_allocator_init(message: *mut *const c_char) -> bool {
    if !message.is_null() {
        unsafe { *message = core::ptr::null() };
    }
    true
}

/// Platform allocator teardown. Nothing to do on any current backend.
#[inline(always)]
pub(crate) fn _mi_allocator_done() {}

// Process lifecycle: the entry points a hosted backend's loader hooks call.

/// # Safety
///
/// Must be called only by the process attach constructor or an equivalent
/// process initialization path.
#[allow(dead_code)] // No loader runs hooks on the no-OS backend.
#[inline(never)]
pub(crate) unsafe extern "C" fn mi_process_attach() {
    unsafe { crate::internal::_mi_auto_process_init() }
}

/// # Safety
///
/// Must be called only by the process detach destructor or an equivalent
/// process teardown path.
#[allow(dead_code)] // No loader runs hooks on the no-OS backend.
#[inline(never)]
pub(crate) unsafe extern "C" fn mi_process_detach() {
    unsafe { crate::internal::_mi_auto_process_done() }
}

#[cfg(test)]
mod tests;
