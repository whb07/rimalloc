//! Linux, on glibc, musl or Android's bionic: a futex lock, thread-local
//! storage defined in assembly (in `pthread` keys on bionic), and the C
//! library for everything else.

#[cfg(not(miri))]
#[path = "../lock/futex.rs"]
mod lock;
#[cfg(miri)]
#[path = "../lock/spin.rs"]
mod lock;
#[path = "../posix.rs"]
mod posix;
#[path = "../sys/linux.rs"]
pub(crate) mod sys;
#[cfg(all(not(miri), target_os = "linux"))]
#[path = "../tls/elf.rs"]
mod tls;
#[cfg(all(not(miri), target_os = "android"))]
#[path = "../tls/pthread_key.rs"]
mod tls;
#[cfg(miri)]
#[path = "../tls/std_tls.rs"]
mod tls;

use core::ffi::{c_char, c_int, c_long, c_void};
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::allocator::arena::MI_ARENA_SLICE_ALIGN;
use crate::allocator::options::{_mi_warning_message_fmt, mi_option_is_enabled, mi_option_t};
use crate::bits::{MI_GiB, MI_MiB};
use crate::os::{_mi_os_canuse_large_page, _mi_os_has_overcommit, _mi_os_page_size_typed};
use crate::pal::contract::{self, mi_os_mem_config_t};
use crate::types::{mi_msecs_t, mi_process_info_t, mi_theap_t};

pub(crate) use lock::Lock;
pub use sys::c_wchar;
pub(crate) use sys::{EAGAIN, EFAULT, EINVAL, ENOMEM, EOVERFLOW};
pub(crate) use tls::Tls;

#[cfg(all(test, not(miri)))]
pub(crate) use posix::thread_exit_key;

/// What a spinlock waiter does between attempts.
#[cfg(miri)]
#[inline]
fn relax() {
    core::hint::spin_loop();
}

const LARGE_PAGE_SIZE: usize = 2 * MI_MiB;

static LARGE_PAGE_TRY_OK: AtomicUsize = AtomicUsize::new(0);
#[cfg(target_os = "linux")]
static NO_GETRANDOM: AtomicUsize = AtomicUsize::new(0);
/// Set by the first `thp_enable`: from then on new mappings ask for huge pages.
static THP_ARMED: AtomicBool = AtomicBool::new(false);

/// Reads the start of a `/proc` or `/sys` file into `buf` and returns the
/// byte count, or `None` if it cannot be opened or read.
fn read_file(path: &core::ffi::CStr, buf: &mut [u8]) -> Option<usize> {
    // SAFETY: `path` is nul-terminated and `buf` is writable for its length.
    unsafe {
        let fd = loop {
            let fd = sys::open(path.as_ptr(), sys::O_RDONLY | sys::O_CLOEXEC);
            if fd >= 0 {
                break fd;
            }
            if posix::last_errno() != sys::EINTR {
                return None;
            }
        };
        let nread = loop {
            let nread = sys::read(fd, buf.as_mut_ptr().cast::<c_void>(), buf.len());
            if nread >= 0 || posix::last_errno() != sys::EINTR {
                break nread;
            }
        };
        let _ = sys::close(fd);
        usize::try_from(nread).ok().filter(|nread| *nread > 0)
    }
}

fn detect_overcommit() -> bool {
    let mut buf = [0u8; 32];
    match read_file(c"/proc/sys/vm/overcommit_memory", &mut buf) {
        Some(_) => buf[0] == b'0' || buf[0] == b'1',
        None => true,
    }
}

fn detect_thp() -> bool {
    let mut buf = [0u8; 64];
    match read_file(c"/sys/kernel/mm/transparent_hugepage/enabled", &mut buf) {
        Some(nread) => !buf[..nread].windows(7).any(|w| w == b"[never]"),
        None => false,
    }
}

unsafe fn mmap(
    addr: *mut c_void,
    size: usize,
    try_alignment: usize,
    protect_flags: c_int,
    large_only: bool,
    allow_large: bool,
    is_large: *mut bool,
) -> *mut c_void {
    if !is_large.is_null() {
        unsafe { *is_large = false };
    }
    let mut flags = sys::MAP_PRIVATE | sys::MAP_ANONYMOUS;
    if unsafe { _mi_os_has_overcommit() } {
        flags |= sys::MAP_NORESERVE;
    }
    if allow_large
        && (large_only
            || (unsafe { _mi_os_canuse_large_page(size, try_alignment) }
                && mi_option_is_enabled(mi_option_t::mi_option_allow_large_os_pages)))
    {
        let try_ok = LARGE_PAGE_TRY_OK.load(Ordering::Acquire);
        if !large_only && try_ok > 0 {
            let _ = LARGE_PAGE_TRY_OK.compare_exchange(
                try_ok,
                try_ok - 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        } else {
            let lflags = (flags & !sys::MAP_NORESERVE) | sys::MAP_HUGETLB;
            let mut p = ptr::null_mut();
            if large_only && size.is_multiple_of(MI_GiB) {
                p = unsafe {
                    posix::mmap_aligned(
                        addr,
                        size,
                        try_alignment,
                        protect_flags,
                        lflags | sys::MAP_HUGE_1GB,
                        -1,
                    )
                };
                if p.is_null() {
                    _mi_warning_message_fmt(format_args!(
                        "unable to allocate huge (1GiB) page, trying large (2MiB) pages instead (errno: {})\n",
                        posix::last_errno()
                    ));
                }
            }
            if p.is_null() {
                p = unsafe {
                    posix::mmap_aligned(
                        addr,
                        size,
                        try_alignment,
                        protect_flags,
                        lflags | sys::MAP_HUGE_2MB,
                        -1,
                    )
                };
            }
            if large_only || !p.is_null() {
                if !is_large.is_null() {
                    unsafe { *is_large = !p.is_null() };
                }
                return p;
            }
            LARGE_PAGE_TRY_OK.store(8, Ordering::Release);
        }
    }
    let p = unsafe { posix::mmap_aligned(addr, size, try_alignment, protect_flags, flags, -1) };
    if !p.is_null()
        && allow_large
        && mi_option_is_enabled(mi_option_t::mi_option_allow_thp)
        && THP_ARMED.load(Ordering::Relaxed)
        && unsafe { _mi_os_canuse_large_page(size, try_alignment) }
    {
        let _ = unsafe { posix::madvise(p, size, sys::MADV_HUGEPAGE) };
    }
    p
}

fn numa_node_path(node: usize, buf: &mut [c_char; 128]) -> *const c_char {
    let prefix = b"/sys/devices/system/node/node";
    let mut pos = 0usize;
    while pos < prefix.len() {
        buf[pos] = prefix[pos] as c_char;
        pos += 1;
    }

    let mut n = node + 1;
    let mut digits = [0u8; 20];
    let mut digit_count = 0usize;
    loop {
        digits[digit_count] = b'0' + (n % 10) as u8;
        digit_count += 1;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    while digit_count > 0 {
        digit_count -= 1;
        buf[pos] = digits[digit_count] as c_char;
        pos += 1;
    }
    buf[pos] = 0;
    buf.as_ptr()
}

pub(crate) struct Os;

impl contract::Memory for Os {
    const TRANSPARENT_HUGE_PAGES: bool = true;
    const ALLOW_THP_BY_DEFAULT: bool = cfg!(not(target_os = "android"));

    unsafe fn mem_init(config: *mut mi_os_mem_config_t) {
        if config.is_null() {
            return;
        }
        // SAFETY: the caller keeps the nonnull `config` writable.
        unsafe {
            posix::mem_init_page_size(config);
            (*config).large_page_size = LARGE_PAGE_SIZE;
            (*config).has_overcommit = detect_overcommit();
            (*config).has_partial_free = true;
            (*config).has_virtual_reserve = true;
            (*config).has_transparent_huge_pages =
                detect_thp() && mi_option_is_enabled(mi_option_t::mi_option_allow_thp);
        }
    }

    unsafe fn alloc(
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
            crate::internal::mi_assert_internal!(
                size > 0 && size.is_multiple_of(_mi_os_page_size_typed().get())
            );
            crate::internal::mi_assert_internal!(commit || !allow_large);
            crate::internal::mi_assert_internal!(try_alignment > 0);
            if !is_zero.is_null() {
                *is_zero = true;
            }
            let protect_flags = if commit {
                sys::PROT_READ | sys::PROT_WRITE
            } else {
                sys::PROT_NONE
            };
            let p = mmap(
                hint_addr,
                size,
                try_alignment,
                protect_flags,
                false,
                allow_large,
                is_large,
            );
            if !addr.is_null() {
                *addr = p;
            }
            if p.is_null() { posix::last_errno() } else { 0 }
        }
    }

    unsafe fn free(addr: *mut c_void, size: usize) -> c_int {
        unsafe { posix::free(addr, size) }
    }

    unsafe fn commit(start: *mut c_void, size: usize, is_zero: *mut bool) -> c_int {
        unsafe { posix::commit(start, size, is_zero) }
    }

    unsafe fn decommit(start: *mut c_void, size: usize, needs_recommit: *mut bool) -> c_int {
        unsafe {
            let err = posix::madvise(start, size, sys::MADV_DONTNEED);
            posix::finish_decommit(start, size, err, needs_recommit)
        }
    }

    unsafe fn reset(start: *mut c_void, size: usize) -> c_int {
        unsafe { posix::reset(start, size) }
    }

    unsafe fn reuse(_start: *mut c_void, _size: usize) -> c_int {
        0
    }

    unsafe fn protect(start: *mut c_void, size: usize, protect: bool) -> c_int {
        unsafe { posix::protect(start, size, protect) }
    }

    unsafe fn alloc_huge_os_pages(
        hint_addr: *mut c_void,
        size: usize,
        numa_node: c_int,
        is_zero: *mut bool,
        addr: *mut *mut c_void,
    ) -> c_int {
        unsafe {
            let mut is_large = true;
            if !is_zero.is_null() {
                *is_zero = true;
            }
            if addr.is_null() {
                return sys::ENOMEM;
            }
            *addr = mmap(
                hint_addr,
                size,
                MI_ARENA_SLICE_ALIGN,
                sys::PROT_READ | sys::PROT_WRITE,
                true,
                true,
                &raw mut is_large,
            );
            if cfg!(not(target_os = "android"))
                && !(*addr).is_null()
                && let Some((numa_mask, maxnode)) = mbind_node_mask(numa_node)
            {
                let err = sys::syscall(
                    sys::SYS_mbind,
                    *addr,
                    size as sys::c_ulong,
                    sys::MPOL_PREFERRED,
                    &raw const numa_mask,
                    maxnode,
                    0 as sys::c_ulong,
                );
                if err != 0 {
                    let errno = posix::last_errno();
                    _mi_warning_message_fmt(format_args!(
                        "failed to bind huge (1GiB) pages to numa node {} (error: {} (0x{:x}))\n",
                        numa_node, errno, errno
                    ));
                }
            }
            if (*addr).is_null() {
                let err = posix::last_errno();
                if err != 0 { err } else { sys::ENOMEM }
            } else {
                0
            }
        }
    }

    unsafe fn thp_enable(addr: *mut c_void, size: usize) {
        THP_ARMED.store(true, Ordering::Relaxed);
        if mi_option_is_enabled(mi_option_t::mi_option_allow_thp) {
            // Best effort, invisible to the caller: a range that cannot take huge pages (memory the
            // application handed to the allocator, or a kernel before 6.1 for the collapse) leaves
            // `errno` as it was, because `posix::madvise` restores it.
            let _ = unsafe { posix::madvise(addr, size, sys::MADV_HUGEPAGE) };
            // Also turn what is already resident into huge pages.
            let _ = unsafe { posix::madvise(addr, size, sys::MADV_COLLAPSE) };
        }
    }
}

impl contract::Threads for Os {
    unsafe fn exit_hook_install() {
        unsafe { posix::exit_hook_install() };
    }

    unsafe fn exit_hook_remove() {
        unsafe { posix::exit_hook_remove() };
    }

    unsafe fn exit_hook_arm(theap: *mut mi_theap_t) {
        unsafe { posix::exit_hook_arm(theap) };
    }

    fn yield_now() {
        posix::yield_now();
    }
}

impl contract::Services for Os {
    /// bionic's `getenv` is not usable while the process is still loading.
    const GETENV_DURING_PRELOAD: bool = cfg!(not(target_os = "android"));

    fn abort() -> ! {
        // SAFETY: `abort` has no preconditions.
        unsafe { sys::abort() }
    }

    fn clock_now_ms() -> Option<mi_msecs_t> {
        posix::clock_now_ms()
    }

    #[cfg(target_os = "android")]
    unsafe fn random_buf(buf: *mut c_void, buf_len: usize) -> bool {
        if buf_len != 0 {
            unsafe { sys::arc4random_buf(buf, buf_len) };
        }
        true
    }

    #[cfg(target_os = "linux")]
    unsafe fn random_buf(buf: *mut c_void, buf_len: usize) -> bool {
        if buf_len == 0 {
            return true;
        }
        if NO_GETRANDOM.load(Ordering::Acquire) == 0 {
            let ret = unsafe {
                sys::syscall(sys::SYS_getrandom, buf, buf_len, sys::GRND_NONBLOCK)
            };
            if ret >= 0 {
                return ret as usize == buf_len;
            }
            if posix::last_errno() != sys::ENOSYS {
                return false;
            }
            NO_GETRANDOM.store(1, Ordering::Release);
        }

        let fd = unsafe { sys::open(c"/dev/urandom".as_ptr(), sys::O_RDONLY | sys::O_CLOEXEC) };
        if fd < 0 {
            return false;
        }
        let mut count = 0usize;
        while count < buf_len {
            let ret = unsafe {
                sys::read(
                    fd,
                    buf.cast::<u8>().add(count).cast::<c_void>(),
                    buf_len - count,
                )
            };
            if ret == 0 {
                break;
            }
            if ret < 0 {
                let err = posix::last_errno();
                if err != sys::EAGAIN && err != sys::EINTR {
                    break;
                }
            } else {
                count += ret as usize;
            }
        }
        let _ = unsafe { sys::close(fd) };
        count == buf_len
    }

    unsafe fn out_stderr(msg: *const c_char) {
        unsafe { posix::out_stderr(msg) };
    }

    #[cfg(any(target_env = "gnu", target_env = "musl"))]
    fn is_stdio_stream(stream: *mut c_void) -> bool {
        // SAFETY: reads the C library's `FILE*` globals by value.
        stream == unsafe { sys::stdout } || stream == unsafe { sys::stderr }
    }

    #[cfg(target_os = "android")]
    fn is_stdio_stream(stream: *mut c_void) -> bool {
        use core::ffi::CStr;
        use core::sync::atomic::AtomicPtr;

        const UNRESOLVED: *mut *mut c_void = ptr::without_provenance_mut(1);
        static STDOUT_SYM: AtomicPtr<*mut c_void> = AtomicPtr::new(UNRESOLVED);
        static STDERR_SYM: AtomicPtr<*mut c_void> = AtomicPtr::new(UNRESOLVED);

        fn resolve(cache: &AtomicPtr<*mut c_void>, name: &CStr) -> *mut *mut c_void {
            let sym = cache.load(Ordering::Acquire);
            if sym != UNRESOLVED {
                return sym;
            }
            // SAFETY: bionic exports `stdout` and `stderr` as `FILE*` globals on
            // API >= 23; `dlsym` returns their address (`*mut *mut c_void`) or
            // null on older APIs.
            let sym = unsafe { sys::dlsym(sys::RTLD_DEFAULT, name.as_ptr()).cast::<*mut c_void>() };
            cache.store(sym, Ordering::Release);
            sym
        }

        if stream.is_null() {
            return false;
        }
        let stdout_sym = resolve(&STDOUT_SYM, c"stdout");
        // SAFETY: `resolve` returned either null or the address of bionic's `FILE*` global.
        if !stdout_sym.is_null() && stream == unsafe { *stdout_sym } {
            return true;
        }
        let stderr_sym = resolve(&STDERR_SYM, c"stderr");
        // SAFETY: as above.
        !stderr_sym.is_null() && stream == unsafe { *stderr_sym }
    }

    #[cfg(target_os = "linux")]
    unsafe fn getenv(name: *const c_char, result: *mut c_char, result_size: usize) -> bool {
        unsafe { posix::getenv(name, result, result_size) }
    }

    /// bionic guards `environ`, so ask its `getenv`, also for the upper-case
    /// spelling of the name.
    #[cfg(target_os = "android")]
    unsafe fn getenv(name: *const c_char, result: *mut c_char, result_size: usize) -> bool {
        use crate::internal::cstr::{_mi_strlcpy, _mi_strnlen, _mi_toupper};
        if name.is_null() {
            return false;
        }
        unsafe {
            let mut value = sys::getenv(name);
            if value.is_null() {
                let mut upper = [0 as c_char; 65];
                let len = _mi_strnlen(name, upper.len() - 1);
                for (index, slot) in upper.iter_mut().take(len).enumerate() {
                    *slot = _mi_toupper(*name.add(index));
                }
                value = sys::getenv(upper.as_ptr());
            }
            if value.is_null() || _mi_strnlen(value, result_size) >= result_size {
                return false;
            }
            _mi_strlcpy(result, value, result_size);
            true
        }
    }

    unsafe fn c_getenv(name: *const c_char) -> *const c_char {
        unsafe { sys::getenv(name) }
    }

    // Android has one node: its sandbox need not allow the NUMA system calls,
    // and upstream makes none there.

    fn numa_node() -> usize {
        if cfg!(target_os = "android") {
            return 0;
        }
        let mut node: core::ffi::c_uint = 0;
        let mut ncpu: core::ffi::c_uint = 0;
        // SAFETY: Linux `getcpu(2)` writes two `unsigned int` values; the
        // cache argument is unused.
        let err = unsafe {
            sys::syscall(
                sys::SYS_getcpu,
                &raw mut ncpu,
                &raw mut node,
                ptr::null_mut::<c_void>(),
            )
        };
        if err == 0 { node as usize } else { 0 }
    }

    fn numa_node_count() -> usize {
        if cfg!(target_os = "android") {
            return 1;
        }
        let mut node: usize = 0;
        let mut buf = [0 as c_char; 128];
        while node < 256 {
            let path = numa_node_path(node, &mut buf);
            // SAFETY: `path` is the nul-terminated string in `buf`.
            if unsafe { sys::access(path, sys::R_OK) } != 0 {
                break;
            }
            node += 1;
        }
        node + 1
    }

    unsafe fn process_info(pinfo: *mut mi_process_info_t) {
        if pinfo.is_null() {
            return;
        }
        // SAFETY: the caller keeps the nonnull `pinfo` writable.
        if let Some(usage) = unsafe { posix::process_info_rusage(pinfo) } {
            // Linux reports the peak resident size in KiB.
            unsafe { (*pinfo).peak_rss = (usage.ru_maxrss as usize).saturating_mul(1024) };
        }
    }

    fn set_errno(err: c_int) {
        posix::set_errno(err);
    }

    unsafe fn realpath(name: *const c_char, resolved: *mut c_char) -> *mut c_char {
        unsafe { sys::realpath(name, resolved) }
    }

    fn path_max() -> isize {
        posix::path_max()
    }

    fn cxx_get_new_handler() -> *mut c_void {
        posix::cxx_get_new_handler()
    }

    fn register_fork_handlers(
        prepare: extern "C" fn(),
        parent: extern "C" fn(),
        child: extern "C" fn(),
    ) {
        #[cfg(target_env = "gnu")]
        // SAFETY: the handlers are plain functions of this image, and
        // `__dso_handle` is the image's handle that the C runtime start files
        // define (null in an executable), so unloading the image removes them.
        let _: c_int = unsafe {
            sys::__register_atfork(Some(prepare), Some(parent), Some(child), sys::__dso_handle)
        };
        #[cfg(any(target_env = "musl", target_os = "android"))]
        // SAFETY: the handlers are plain functions that live for the whole process.
        let _: c_int = unsafe { sys::pthread_atfork(Some(prepare), Some(parent), Some(child)) };
    }
}

/// Builds the single-word `nodemask` and `maxnode` arguments for Linux
/// `mbind(2)`. Linux's `get_nodes()` decrements `maxnode` before computing
/// `BITS_TO_LONGS(maxnode - 1)`, so passing `65` covers nodes `0..64` while
/// reading exactly one 8-byte `unsigned long`.
#[inline]
const fn mbind_node_mask(numa_node: c_int) -> Option<(sys::c_ulong, sys::c_ulong)> {
    if numa_node < 0 || (numa_node as usize) >= sys::c_ulong::BITS as usize {
        return None;
    }
    Some((
        1u64 << (numa_node as u32),
        (sys::c_ulong::BITS as sys::c_ulong) + 1,
    ))
}

// The loader runs the allocator's process hooks through these sections.
#[cfg(not(miri))]
#[used]
#[unsafe(link_section = ".init_array")]
pub(crate) static PROCESS_ATTACH: unsafe extern "C" fn() = crate::pal::mi_process_attach;

#[cfg(not(miri))]
#[used]
#[unsafe(link_section = ".fini_array")]
pub(crate) static PROCESS_DETACH: unsafe extern "C" fn() = crate::pal::mi_process_detach;

const _: () = assert!(size_of::<c_long>() == 8);

#[cfg(test)]
mod tests {
    use super::mbind_node_mask;

    #[test]
    fn mbind_node_mask_covers_exact_64_bit_word() {
        assert_eq!(mbind_node_mask(-1), None);
        assert_eq!(mbind_node_mask(i32::MIN), None);
        assert_eq!(mbind_node_mask(0), Some((1, 65)));
        assert_eq!(mbind_node_mask(63), Some((1u64 << 63, 65)));
        assert_eq!(mbind_node_mask(64), None);
        assert_eq!(mbind_node_mask(511), None);
        assert_eq!(mbind_node_mask(i32::MAX), None);
        for node in 0..64 {
            let (mask, maxnode) = mbind_node_mask(node).expect("0..64 valid");
            assert_eq!(mask, 1u64 << node);
            assert_eq!(maxnode, 65);
            // Linux kernel `BITS_TO_LONGS(maxnode - 1)` must equal 1 word.
            assert_eq!((maxnode - 1).div_ceil(64), 1);
        }
    }
}
