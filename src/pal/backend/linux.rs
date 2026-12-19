//! Linux, on glibc, musl or Android's bionic: a futex lock, thread-local
//! storage defined in assembly (in `pthread` keys on bionic), and the C
//! library for everything else.

#[cfg(not(miri))]
#[path = "../lock/futex.rs"]
mod lock;
#[cfg(miri)]
#[path = "../lock/spin.rs"]
mod lock;
#[cfg(miri)]
#[path = "../miri_memory.rs"]
mod miri_memory;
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

#[cfg(not(miri))]
use core::ffi::c_char;
use core::ffi::{CStr, c_int, c_long, c_void};
#[cfg(not(miri))]
use core::ptr::{self, NonNull};
#[cfg(not(miri))]
use core::sync::atomic::AtomicUsize;
use core::sync::atomic::{AtomicBool, Ordering};

#[cfg(not(miri))]
use crate::allocator::config::MIB;
#[cfg(not(miri))]
use crate::internal::stack_str::StackStr;
use crate::pal::contract;
#[cfg(not(miri))]
use crate::pal::contract::{
    CommitOutcome, DecommitOutcome, OsAlloc, OsAllocRequest, OsError, OsMemConfig, PageAccess,
    ProcessInfo,
};

pub(crate) use lock::Lock;
#[cfg(any(test, rimalloc_errno))]
pub(crate) use sys::{EINVAL, ENOMEM};
pub(crate) use tls::Tls;

#[cfg(all(test, not(miri)))]
pub(crate) use posix::thread_exit_key;

#[cfg(not(miri))]
const LARGE_PAGE_SIZE: usize = 2 * MIB;

#[cfg(not(miri))]
static LARGE_PAGE_TRY_OK: AtomicUsize = AtomicUsize::new(0);
#[cfg(target_os = "linux")]
static NO_GETRANDOM: AtomicBool = AtomicBool::new(false);
/// Set by the first `thp_enable`: from then on new mappings ask for huge pages.
#[cfg(not(miri))]
static THP_ARMED: AtomicBool = AtomicBool::new(false);

/// RAII wrapper around a Linux file descriptor closed on drop.
struct OwnedFd(c_int);

impl OwnedFd {
    fn open_readonly(path: &CStr) -> Option<Self> {
        loop {
            // SAFETY: `path` is nul-terminated.
            let fd = unsafe { sys::open(path.as_ptr(), sys::O_RDONLY | sys::O_CLOEXEC) };
            if fd >= 0 {
                return Some(Self(fd));
            }
            if posix::last_errno() != sys::EINTR {
                return None;
            }
        }
    }

    fn read_once(&self, buf: &mut [u8]) -> isize {
        loop {
            // SAFETY: `self.0` is an open fd and `buf` is writable for `buf.len()`.
            let nread = unsafe { sys::read(self.0, buf.as_mut_ptr().cast::<c_void>(), buf.len()) };
            if nread >= 0 || posix::last_errno() != sys::EINTR {
                return nread;
            }
        }
    }
}

impl Drop for OwnedFd {
    fn drop(&mut self) {
        // SAFETY: `self.0` is owned exclusively by this guard.
        let _ = unsafe { sys::close(self.0) };
    }
}

/// Reads the start of a `/proc` or `/sys` file into `buf` and returns the
/// byte count, or `None` if it cannot be opened or read.
#[cfg(not(miri))]
fn read_file(path: &CStr, buf: &mut [u8]) -> Option<usize> {
    let fd = OwnedFd::open_readonly(path)?;
    usize::try_from(fd.read_once(buf))
        .ok()
        .filter(|&nread| nread > 0)
}

#[cfg(not(miri))]
fn detect_overcommit() -> bool {
    let mut buf = [0u8; 32];
    match read_file(c"/proc/sys/vm/overcommit_memory", &mut buf) {
        Some(_) => buf[0] == b'0' || buf[0] == b'1',
        None => true,
    }
}

#[cfg(not(miri))]
fn detect_thp() -> bool {
    let mut buf = [0u8; 64];
    match read_file(c"/sys/kernel/mm/transparent_hugepage/enabled", &mut buf) {
        Some(nread) => !buf[..nread].windows(7).any(|w| w == b"[never]"),
        None => false,
    }
}

pub(crate) struct Os;

#[cfg(not(miri))]
impl contract::Memory for Os {
    const TRANSPARENT_HUGE_PAGES: bool = true;
    const EXPLICIT_LARGE_OS_PAGES: bool = true;
    const ALLOW_THP_BY_DEFAULT: bool = cfg!(not(target_os = "android"));

    fn mem_init() -> OsMemConfig {
        OsMemConfig {
            large_page_size: LARGE_PAGE_SIZE,
            has_overcommit: detect_overcommit(),
            has_transparent_huge_pages: detect_thp(),
            ..posix::mem_init_config()
        }
    }

    unsafe fn alloc(req: OsAllocRequest) -> Result<OsAlloc, OsError> {
        let protect_flags = posix::commit_prot(req.commit);
        let size = req.size.get();
        let mut flags = sys::MAP_PRIVATE | sys::MAP_ANONYMOUS;
        if req.overcommit {
            flags |= sys::MAP_NORESERVE;
        }
        if req.large_pages.explicit_hugetlb {
            let try_ok = LARGE_PAGE_TRY_OK.load(Ordering::Acquire);
            if try_ok > 0 {
                let _ = LARGE_PAGE_TRY_OK.compare_exchange(
                    try_ok,
                    try_ok - 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            } else {
                let lflags = (flags & !sys::MAP_NORESERVE) | sys::MAP_HUGETLB | sys::MAP_HUGE_2MB;
                if let Ok(ptr) =
                    unsafe { posix::mmap_anonymous(req.hint, size, protect_flags, lflags, -1) }
                {
                    return Ok(OsAlloc {
                        ptr,
                        is_large: true,
                        is_zero: true,
                    });
                }
                LARGE_PAGE_TRY_OK.store(8, Ordering::Release);
            }
        }
        let ptr = unsafe { posix::mmap_anonymous(req.hint, size, protect_flags, flags, -1) }?;
        if req.large_pages.transparent_huge_pages && THP_ARMED.load(Ordering::Relaxed) {
            let _ = unsafe { posix::madvise(ptr, size, sys::MADV_HUGEPAGE) };
        }
        Ok(OsAlloc {
            ptr,
            is_large: false,
            is_zero: true,
        })
    }

    unsafe fn free(addr: NonNull<u8>, size: usize) -> Result<(), OsError> {
        unsafe { posix::free(addr, size) }
    }

    unsafe fn commit(start: NonNull<u8>, size: usize) -> Result<CommitOutcome, OsError> {
        unsafe { posix::commit(start, size) }
    }

    unsafe fn decommit(start: NonNull<u8>, size: usize) -> Result<DecommitOutcome, OsError> {
        unsafe {
            let res = posix::madvise(start, size, sys::MADV_DONTNEED);
            posix::finish_decommit(start, size, res)
        }
    }

    unsafe fn reset(start: NonNull<u8>, size: usize) -> Result<(), OsError> {
        unsafe { posix::reset(start, size) }
    }

    unsafe fn protect(start: NonNull<u8>, size: usize, access: PageAccess) -> Result<(), OsError> {
        unsafe { posix::protect(start, size, access) }
    }

    unsafe fn thp_enable(addr: NonNull<u8>, size: usize) {
        THP_ARMED.store(true, Ordering::Relaxed);
        // Best effort, invisible to the caller: a range that cannot take huge pages (memory the
        // application handed to the allocator, or a kernel before 6.1 for the collapse) leaves
        // `errno` as it was, because `posix::madvise` restores it.
        let _ = unsafe { posix::madvise(addr, size, sys::MADV_HUGEPAGE) };
        // Also turn what is already resident into huge pages.
        let _ = unsafe { posix::madvise(addr, size, sys::MADV_COLLAPSE) };
    }
}

impl contract::Services for Os {
    /// bionic's `getenv` is not usable while the process is still loading.
    const GETENV_DURING_PRELOAD: bool = cfg!(not(target_os = "android"));

    fn abort() -> ! {
        // SAFETY: `abort` has no preconditions.
        unsafe { sys::abort() }
    }

    fn clock_now_ms() -> Option<i64> {
        posix::clock_now_ms()
    }

    #[cfg(target_os = "android")]
    fn random_buf(buf: &mut [u8]) -> bool {
        if !buf.is_empty() {
            // SAFETY: `buf` is writable for `buf.len()` bytes.
            unsafe { sys::arc4random_buf(buf.as_mut_ptr().cast::<c_void>(), buf.len()) };
        }
        true
    }

    #[cfg(target_os = "linux")]
    fn random_buf(buf: &mut [u8]) -> bool {
        if buf.is_empty() {
            return true;
        }
        if !NO_GETRANDOM.load(Ordering::Acquire) {
            // SAFETY: `buf` is writable for `buf.len()` bytes.
            let ret = unsafe {
                sys::syscall(
                    sys::SYS_getrandom,
                    buf.as_mut_ptr().cast::<c_void>(),
                    buf.len(),
                    sys::GRND_NONBLOCK,
                )
            };
            if ret >= 0 {
                return ret as usize == buf.len();
            }
            if posix::last_errno() != sys::ENOSYS {
                return false;
            }
            NO_GETRANDOM.store(true, Ordering::Release);
        }

        let Some(fd) = OwnedFd::open_readonly(c"/dev/urandom") else {
            return false;
        };
        let mut remaining = buf;
        while !remaining.is_empty() {
            let ret = fd.read_once(remaining);
            if ret == 0 {
                break;
            }
            if ret < 0 {
                if posix::last_errno() != sys::EAGAIN {
                    break;
                }
            } else {
                remaining = remaining.get_mut(ret as usize..).unwrap_or(&mut []);
            }
        }
        remaining.is_empty()
    }

    fn write_stderr(msg: &[u8]) {
        posix::write_stderr(msg);
    }

    /// The repository's Cargo configuration builds Linux arm64 with LSE.
    #[cfg(all(target_arch = "aarch64", target_feature = "lse", not(miri)))]
    fn missing_cpu_feature() -> Option<&'static str> {
        // SAFETY: `getauxval` has no preconditions.
        let hwcap = unsafe { sys::getauxval(sys::AT_HWCAP) };
        (hwcap & sys::HWCAP_ATOMICS == 0).then_some(
            "rimalloc: this library was built for the ARMv8.1 atomic instructions (LSE), \
             which this CPU lacks; rebuild it with RUSTFLAGS=\"-C target-feature=-lse\"\n",
        )
    }

    #[cfg(target_os = "linux")]
    fn getenv(name: &CStr, result: &mut [u8]) -> Result<Option<usize>, ()> {
        posix::getenv(name, result)
    }

    /// bionic guards `environ`, so ask its `getenv`, also for the upper-case
    /// spelling of the name.
    #[cfg(target_os = "android")]
    fn getenv(name: &CStr, result: &mut [u8]) -> Result<Option<usize>, ()> {
        // SAFETY: `name` is nul-terminated.
        let mut value = unsafe { sys::getenv(name.as_ptr()) };
        if value.is_null() {
            let bytes = name.to_bytes();
            let len = bytes.len().min(64);
            let mut upper = [0u8; 65];
            for (dst, &src) in upper[..len].iter_mut().zip(&bytes[..len]) {
                *dst = src.to_ascii_uppercase();
            }
            // SAFETY: `upper` is nul-terminated at `upper[len]`.
            value = unsafe { sys::getenv(upper.as_ptr().cast::<c_char>()) };
        }
        if value.is_null() {
            return Ok(None);
        }
        // SAFETY: `sys::getenv` returned a valid nul-terminated C string.
        let val_bytes = unsafe { CStr::from_ptr(value) }.to_bytes();
        if val_bytes.len() > result.len() {
            return Err(());
        }
        result[..val_bytes.len()].copy_from_slice(val_bytes);
        Ok(Some(val_bytes.len()))
    }

    // Android has one node: its sandbox need not allow the NUMA system calls,
    // and upstream makes none there.

    // Miri has neither `getcpu` nor `/sys`: one NUMA node there.
    #[cfg(not(miri))]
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

    #[cfg(not(miri))]
    fn numa_node_count() -> usize {
        if cfg!(target_os = "android") {
            return 1;
        }
        let mut node: usize = 0;
        while node < usize::from(u8::MAX - 1) {
            let path =
                StackStr::<64>::format(format_args!("/sys/devices/system/node/node{}\0", node + 1));
            // SAFETY: `path` holds a NUL-terminated ASCII path (<= 33 bytes).
            if unsafe { sys::access(path.as_bytes().as_ptr().cast::<c_char>(), sys::R_OK) } != 0 {
                break;
            }
            node += 1;
        }
        node + 1
    }

    #[cfg(not(miri))]
    fn process_info(pinfo: ProcessInfo) -> ProcessInfo {
        posix::process_info_kib(pinfo)
    }

    #[cfg(any(test, rimalloc_errno_get))]
    fn get_errno() -> c_int {
        posix::last_errno()
    }

    #[cfg(any(test, rimalloc_errno))]
    fn set_errno(err: c_int) {
        posix::set_errno(err);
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

// The loader runs the allocator's process hooks through these sections.
#[cfg(not(miri))]
#[used]
#[unsafe(link_section = ".init_array")]
pub(crate) static PROCESS_ATTACH: unsafe extern "C" fn() = crate::pal::process_attach;

#[cfg(not(miri))]
#[used]
#[unsafe(link_section = ".fini_array")]
pub(crate) static PROCESS_DETACH: unsafe extern "C" fn() = crate::pal::process_detach;

const _: () = assert!(size_of::<c_long>() == 8);
