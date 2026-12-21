//! Linux, on glibc, musl or Android's bionic: a futex lock, thread-local
//! storage defined in assembly (in `pthread` keys on bionic), and the C
//! library for everything else.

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

#[cfg(target_os = "android")]
use core::ffi::c_char;
use core::ffi::{CStr, c_int, c_long, c_void};
#[cfg(all(target_os = "linux", not(miri)))]
use core::ptr;
#[cfg(not(miri))]
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, Ordering};
#[cfg(not(miri))]
use core::sync::atomic::{AtomicU32, AtomicUsize};

use crate::pal::contract;
#[cfg(all(target_os = "linux", not(miri)))]
use crate::pal::contract::NumaNodeMask;
#[cfg(not(miri))]
use crate::pal::contract::{
    CommitOutcome, DecommitOutcome, MemConfig, OsAlloc, OsAllocRequest, OsError, PageAccess,
    ProcessInfo,
};
#[cfg(all(target_os = "linux", not(miri)))]
use crate::pal::cpu_nodes::CpuNodeCache;
#[cfg(miri)]
use crate::pal::parts::SpinLock;
#[cfg(not(miri))]
use crate::pal::parts::{WaitLock, WaitWord};
#[cfg(not(miri))]
use rimalloc_core::__raw::config::MIB;
#[cfg(all(target_os = "linux", not(miri)))]
use rimalloc_core::__raw::stack_str::StackStr;

#[cfg(any(test, rimalloc_errno))]
pub(crate) use sys::{EINVAL, ENOMEM};

#[cfg(any(test, rimalloc_errno_get))]
#[inline(always)]
pub(crate) fn get_errno() -> c_int {
    posix::last_errno()
}

#[cfg(any(test, rimalloc_errno))]
#[inline(always)]
pub(crate) fn set_errno(err: c_int) {
    posix::set_errno(err);
}

#[cfg(all(test, not(miri)))]
pub(crate) use posix::thread_exit_key;

#[cfg(not(miri))]
pub(crate) struct SysWait;

// SAFETY: `sys::futex_wait` sleeps while `*word == expected` and `futex_wake`
// wakes one waiter; both preserve `errno` and never allocate or unwind.
#[cfg(not(miri))]
unsafe impl WaitWord for SysWait {
    #[inline]
    fn wait(word: &AtomicU32, expected: u32) {
        // SAFETY: `word` lives inside a live `LockWord`.
        unsafe { sys::futex_wait(word.as_ptr(), expected) };
    }

    #[inline]
    fn wake_one(word: &AtomicU32) {
        // SAFETY: `word` lives inside a live `LockWord`.
        unsafe { sys::futex_wake(word.as_ptr(), 1) };
    }
}

pub(crate) struct HostPal;

// SAFETY: composes Linux/Android ELF/pthread TLS, POSIX/Miri memory, futex
// WaitLock (SpinLock under Miri), POSIX threads, and Linux services.
unsafe impl contract::Pal for HostPal {
    type Tls = tls::Tls;
    type Memory = Os;
    #[cfg(not(miri))]
    type Lock = WaitLock<SysWait>;
    #[cfg(miri)]
    type Lock = SpinLock<Os>;
    type Threads = Os;
    type Services = Os;
    const SIMD_ZERO: bool = true;
}

#[cfg(not(miri))]
const LARGE_PAGE_SIZE: usize = 2 * MIB;

#[cfg(not(miri))]
static LARGE_PAGE_TRY_OK: AtomicUsize = AtomicUsize::new(0);
#[cfg(target_os = "linux")]
static NO_GETRANDOM: AtomicBool = AtomicBool::new(false);
#[cfg(all(target_os = "linux", not(miri)))]
static NO_MBIND: AtomicBool = AtomicBool::new(false);
/// With the vDSO's `sched_getcpu()`, this avoids a `SYS_getcpu` kernel trap.
#[cfg(all(target_os = "linux", not(miri)))]
static CPU_TO_NODE: CpuNodeCache = CpuNodeCache::new();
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

/// Parses an unsigned decimal number, ignoring surrounding ASCII whitespace.
#[cfg(all(target_os = "linux", not(miri)))]
fn parse_u32(bytes: &[u8]) -> Option<u32> {
    core::str::from_utf8(bytes.trim_ascii()).ok()?.parse().ok()
}

/// Parses a Linux kernel node-list string (e.g. `"0"`, `"0-3"`, `"0,2,4-7\n"`)
/// into a [`NumaNodeMask`]. Node IDs above `255` are ignored; returns `None`
/// if no valid node IDs are present.
#[cfg(all(target_os = "linux", not(miri)))]
pub(crate) fn parse_linux_node_list(raw: &[u8]) -> Option<NumaNodeMask> {
    let mut mask = NumaNodeMask::EMPTY;
    for part in raw.split(|&b| b == b',') {
        let (start, end) = match part.iter().position(|&b| b == b'-') {
            Some(dash) => (parse_u32(&part[..dash])?, parse_u32(&part[dash + 1..])?),
            None => {
                let node = parse_u32(part)?;
                (node, node)
            }
        };
        if start > end {
            return None;
        }
        for node in start..=end.min(u32::from(u8::MAX)) {
            mask.set(node as u8);
        }
    }
    (!mask.is_empty()).then_some(mask)
}

/// Extracts `Mems_allowed_list:` from a single `/proc/self/status` line.
#[cfg(all(target_os = "linux", not(miri)))]
pub(crate) fn parse_status_mems_allowed_line(line: &[u8]) -> Option<NumaNodeMask> {
    let rest = line.strip_prefix(b"Mems_allowed_list:")?;
    parse_linux_node_list(rest)
}

/// Picks the node of `candidates` nearest to `node` from one kernel
/// `nodeN/distance` row, whose values follow `online` in ascending node order.
/// Equidistant candidates are shared out by `node`, so that several nodes
/// without memory of their own do not all land on the lowest candidate.
/// `None` if the row does not line up with `online` or names no candidate.
#[cfg(all(target_os = "linux", not(miri)))]
pub(crate) fn nearest_node_in_distance_row(
    node: u8,
    row: &[u8],
    online: NumaNodeMask,
    candidates: NumaNodeMask,
) -> Option<u8> {
    let mut nearest = NumaNodeMask::EMPTY;
    let mut best = u32::MAX;
    let mut online_nodes = online.iter();
    for field in row
        .split(u8::is_ascii_whitespace)
        .filter(|field| !field.is_empty())
    {
        let target = online_nodes.next()?;
        let distance = parse_u32(field)?;
        if !candidates.contains(target) {
            continue;
        }
        if distance < best {
            best = distance;
            nearest = NumaNodeMask::EMPTY;
        }
        if distance == best {
            nearest.set(target);
        }
    }
    if online_nodes.next().is_some() || nearest.is_empty() {
        return None;
    }
    nearest.nth(usize::from(node) % nearest.count())
}

/// Node bits for `get_mempolicy(2)`: 5 words (320 bits) give headroom above
/// `maxnode = 257` (node bits `0..=255`) even if a kernel copies
/// `BITS_TO_LONGS(maxnode)`.
#[cfg(all(target_os = "linux", not(miri)))]
type MempolicyNodes = [sys::c_ulong; 5];

/// One `get_mempolicy(2)` query about the calling thread, filling whichever
/// of `mode` and `nodes` is given. Returns whether the kernel answered.
#[cfg(all(target_os = "linux", not(miri)))]
fn get_mempolicy(
    mode: Option<&mut c_int>,
    nodes: Option<&mut MempolicyNodes>,
    flags: c_int,
) -> bool {
    let mode = mode.map_or(ptr::null_mut(), ptr::from_mut);
    let (nodes, maxnode) = nodes.map_or((ptr::null_mut(), 0), |words| (words.as_mut_ptr(), 257));
    // SAFETY: `mode` and `nodes` are each null or writable for what the kernel
    // stores there (`maxnode` bits of `nodes`); the null `addr` is only read
    // under a flag that makes the kernel validate it.
    let ret = unsafe {
        sys::syscall(
            sys::SYS_get_mempolicy,
            mode,
            nodes,
            maxnode as sys::c_ulong,
            ptr::null_mut::<c_void>(),
            flags as sys::c_ulong,
        )
    };
    ret == 0
}

/// The nodes `0..=255` that `get_mempolicy` reported, if any.
#[cfg(all(target_os = "linux", not(miri)))]
fn mempolicy_node_mask(words: &MempolicyNodes) -> Option<NumaNodeMask> {
    let mask = NumaNodeMask::from_words([words[0], words[1], words[2], words[3]]);
    (!mask.is_empty()).then_some(mask)
}

#[cfg(all(target_os = "linux", not(miri)))]
fn query_mempolicy_mems_allowed() -> Option<NumaNodeMask> {
    let mut words: MempolicyNodes = [0; 5];
    if !get_mempolicy(None, Some(&mut words), sys::MPOL_F_MEMS_ALLOWED) {
        return None;
    }
    mempolicy_node_mask(&words)
}

/// Queries the calling thread's default `set_mempolicy(2)` mode (with
/// `MPOL_MODE_FLAGS` stripped) and optional nodemask.
#[cfg(all(target_os = "linux", not(miri)))]
fn query_task_mempolicy() -> Option<(c_int, Option<NumaNodeMask>)> {
    let mut mode: c_int = 0;
    let mut words: MempolicyNodes = [0; 5];
    if get_mempolicy(Some(&mut mode), Some(&mut words), 0) {
        return Some((mode & !sys::MPOL_MODE_FLAGS, mempolicy_node_mask(&words)));
    }
    // If the kernel has > 256 possible nodes, `maxnode = 257` can return `EINVAL`;
    // retry without a nodemask to still observe the policy mode.
    query_task_mempolicy_mode().map(|base_mode| (base_mode, None))
}

#[cfg(all(target_os = "linux", not(miri)))]
fn query_task_mempolicy_mode() -> Option<c_int> {
    let mut mode: c_int = 0;
    get_mempolicy(Some(&mut mode), None, 0).then_some(mode & !sys::MPOL_MODE_FLAGS)
}

/// Streams `/proc/self/status` with a bounded stack buffer to extract
/// `Mems_allowed_list:`, which honors cgroup `cpuset.mems` even when container
/// seccomp filters block `SYS_get_mempolicy`.
#[cfg(all(target_os = "linux", not(miri)))]
fn read_proc_mems_allowed() -> Option<NumaNodeMask> {
    let fd = OwnedFd::open_readonly(c"/proc/self/status")?;
    let mut buf = [0u8; 2048];
    let mut filled = 0usize;
    let mut skipping = false;
    loop {
        let nread = fd.read_once(&mut buf[filled..]);
        if nread < 0 {
            return None;
        }
        if nread == 0 {
            return (!skipping)
                .then(|| parse_status_mems_allowed_line(&buf[..filled]))
                .flatten();
        }
        filled += nread as usize;
        let mut start = 0usize;
        while let Some(rel_nl) = buf[start..filled].iter().position(|&b| b == b'\n') {
            if skipping {
                skipping = false;
            } else if let Some(mask) = parse_status_mems_allowed_line(&buf[start..start + rel_nl]) {
                return Some(mask);
            }
            start += rel_nl + 1;
        }
        let rem = filled - start;
        if skipping || rem == buf.len() {
            // Discard an overlong line (e.g., many supplementary groups) up to its newline.
            skipping = true;
            filled = 0;
        } else {
            buf.copy_within(start..filled, 0);
            filled = rem;
        }
    }
}

/// Reads a whole `/sys` file, which the kernel hands out in one read, into `buf`.
/// `None` if it may not have fitted: a truncated list is never parsed.
#[cfg(all(target_os = "linux", not(miri)))]
fn read_whole_file(path: &CStr, buf: &mut [u8]) -> Option<usize> {
    read_file(path, buf).filter(|&len| len < buf.len())
}

/// Reads one of the `/sys/devices/system/node` node lists (`online`,
/// `has_memory`, `has_cpu`).
#[cfg(all(target_os = "linux", not(miri)))]
fn read_sysfs_node_list(path: &CStr) -> Option<NumaNodeMask> {
    let mut buf = [0u8; 1024];
    let len = read_whole_file(path, &mut buf)?;
    parse_linux_node_list(&buf[..len])
}

/// Applies `MPOL_PREFERRED` NUMA placement on a freshly mapped anonymous range
/// before first touch. Best effort: preserves `errno`, respects explicit task
/// `set_mempolicy` / `numactl` policies (`MPOL_BIND`, `MPOL_INTERLEAVE`, etc.),
/// never fails allocation, and latches `NO_MBIND` if the kernel or seccomp
/// refuses `SYS_mbind`.
#[cfg(all(target_os = "linux", not(miri)))]
unsafe fn mbind_preferred(ptr: NonNull<u8>, size: usize, node: u8) {
    if NO_MBIND.load(Ordering::Relaxed) {
        return;
    }
    let _preserve = posix::PreserveErrno::enter();
    // Respect explicit process/thread policies set via `numactl` or `set_mempolicy`:
    // VMA `MPOL_PREFERRED` would override `--interleave`, `--preferred`, or break
    // `--membind` containment.
    if let Some(mode) = query_task_mempolicy_mode()
        && mode != sys::MPOL_DEFAULT
        && mode != sys::MPOL_LOCAL
    {
        return;
    }
    let mut nodemask = [0 as sys::c_ulong; 5];
    let bits = sys::c_ulong::BITS as usize;
    let node_idx = usize::from(node);
    nodemask[node_idx / bits] = 1 << (node_idx % bits);
    // Linux `get_nodes()` inspects `maxnode - 1` bits, so `node + 2` covers `node`.
    let maxnode = (node_idx + 2) as sys::c_ulong;
    // SAFETY: `ptr..ptr + size` is a freshly mapped anonymous VMA, `nodemask`
    // holds at least `maxnode` bits (`5 * 64 = 320 >= 257`), and `flags == 0`
    // binds future faults without moving existing pages.
    let ret = unsafe {
        sys::syscall(
            sys::SYS_mbind,
            ptr.as_ptr().cast::<c_void>(),
            size as sys::c_ulong,
            sys::MPOL_PREFERRED as sys::c_ulong,
            nodemask.as_ptr(),
            maxnode,
            0 as sys::c_ulong,
        )
    };
    if ret != 0 {
        let err = posix::last_errno();
        if err == sys::ENOSYS || err == sys::EPERM {
            NO_MBIND.store(true, Ordering::Release);
        }
    }
}

#[cfg(all(target_os = "android", not(miri)))]
unsafe fn mbind_preferred(_ptr: NonNull<u8>, _size: usize, _node: u8) {}

#[cfg(not(miri))]
#[inline]
fn is_secure_execution() -> bool {
    let _preserve = posix::PreserveErrno::enter();
    // SAFETY: `getauxval` reads the kernel auxiliary vector without allocating
    // or unwinding; `PreserveErrno` keeps caller `errno` untouched if a libc
    // sets `ENOENT`.
    unsafe { sys::getauxval(sys::AT_SECURE) != 0 }
}

#[cfg(miri)]
#[inline]
fn is_secure_execution() -> bool {
    false
}

pub(crate) struct Os;

#[cfg(not(miri))]
// SAFETY: anonymous `mmap` returns exclusively owned, page-aligned, zeroed
// memory; `free`/`decommit`/`reset`/`protect` preserve `errno` and never unwind.
unsafe impl contract::Memory for Os {
    const OS_ALLOC_AVAILABLE: bool = true;
    const HAS_VIRTUAL_RESERVE: bool = true;
    const SUPPORTS_ALIGNED_HINT: bool = true;
    const FOREIGN_POINTERS: bool = false;
    const ADDRESS_BASE: bool = false;
    const TRANSPARENT_HUGE_PAGES: bool = true;
    const EXPLICIT_LARGE_OS_PAGES: bool = true;
    const ALLOW_THP_BY_DEFAULT: bool = cfg!(not(target_os = "android"));

    fn mem_config() -> MemConfig {
        posix::mem_init_config()
            .with_large_page_size(LARGE_PAGE_SIZE)
            .with_overcommit(detect_overcommit())
            .with_transparent_huge_pages(detect_thp())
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
                    if let Some(node) = req.numa_node {
                        // SAFETY: `ptr..ptr + size` was just mapped above and has not been touched.
                        unsafe { mbind_preferred(ptr, size, node) };
                    }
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
        if let Some(node) = req.numa_node {
            // SAFETY: `ptr..ptr + size` was just mapped above; binding before
            // `MADV_HUGEPAGE` and first touch keeps both regular and huge faults local.
            unsafe { mbind_preferred(ptr, size, node) };
        }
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
        // application handed to the allocator) leaves `errno` as it was, because
        // `posix::madvise` restores it.
        let _ = unsafe { posix::madvise(addr, size, sys::MADV_HUGEPAGE) };
    }

    unsafe fn thp_collapse(addr: NonNull<u8>, size: usize) {
        // Best effort, as above; `EINVAL` on a kernel before 6.1.
        let _ = unsafe { posix::madvise(addr, size, sys::MADV_COLLAPSE) };
    }
}

// SAFETY: Linux/Android services never allocate from this allocator or unwind.
unsafe impl contract::Services for Os {
    /// bionic's `getenv` is not usable while the process is still loading.
    const GETENV_DURING_PRELOAD: bool = cfg!(not(target_os = "android"));

    fn abort() -> ! {
        // SAFETY: `abort` has no preconditions.
        unsafe { sys::abort() }
    }

    fn clock_now_ms() -> Option<i64> {
        posix::clock_now_ms(sys::CLOCK_MONOTONIC_COARSE)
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
        if is_secure_execution() {
            return Ok(None);
        }
        posix::getenv(name, result)
    }

    /// bionic guards `environ`, so ask its `getenv`, also for the upper-case
    /// spelling of the name.
    #[cfg(target_os = "android")]
    fn getenv(name: &CStr, result: &mut [u8]) -> Result<Option<usize>, ()> {
        if is_secure_execution() {
            return Ok(None);
        }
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

    // Android and Miri keep the one-node defaults: Android's sandbox need not
    // allow the NUMA system calls (and upstream makes none there), and Miri has
    // neither `getcpu` nor `/sys`.
    #[cfg(all(target_os = "linux", not(miri)))]
    fn numa_node() -> usize {
        let _preserve = posix::PreserveErrno::enter();
        // SAFETY: `sched_getcpu` takes no pointers and returns the CPU index or -1.
        let cpu = unsafe { sys::sched_getcpu() };
        if let Some(node) = usize::try_from(cpu)
            .ok()
            .and_then(|cpu| CPU_TO_NODE.get(cpu))
        {
            return node;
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
        if err != 0 {
            return 0;
        }
        // The exact pair that `getcpu` returned: the thread may have moved since.
        CPU_TO_NODE.set(ncpu as usize, node as usize);
        node as usize
    }

    #[cfg(all(target_os = "linux", not(miri)))]
    fn numa_node_mask() -> NumaNodeMask {
        let _preserve = posix::PreserveErrno::enter();
        let mems_allowed = query_mempolicy_mems_allowed()
            .or_else(read_proc_mems_allowed)
            .or_else(|| read_sysfs_node_list(c"/sys/devices/system/node/has_memory"))
            .unwrap_or(NumaNodeMask::SINGLE_ZERO);
        if mems_allowed.count() <= 1 {
            return mems_allowed;
        }
        match query_task_mempolicy() {
            Some((sys::MPOL_BIND, Some(bind_mask))) => mems_allowed.intersect(bind_mask),
            Some((
                sys::MPOL_INTERLEAVE
                | sys::MPOL_WEIGHTED_INTERLEAVE
                | sys::MPOL_PREFERRED
                | sys::MPOL_PREFERRED_MANY,
                _,
            )) => {
                // Operator selected an explicit process-wide memory policy (e.g.,
                // `numactl --interleave=all` or `--preferred=N`): do not split arenas
                // per CPU. (`mbind_preferred` checks the policy itself, each time.)
                NumaNodeMask::SINGLE_ZERO
            }
            _ => mems_allowed,
        }
    }

    #[cfg(all(target_os = "linux", not(miri)))]
    fn numa_cpu_node_mask() -> Option<NumaNodeMask> {
        let _preserve = posix::PreserveErrno::enter();
        read_sysfs_node_list(c"/sys/devices/system/node/has_cpu")
    }

    #[cfg(all(target_os = "linux", not(miri)))]
    fn numa_nearest_node(node: u8, candidates: NumaNodeMask) -> Option<u8> {
        let _preserve = posix::PreserveErrno::enter();
        let online = read_sysfs_node_list(c"/sys/devices/system/node/online")?;
        let path = StackStr::<64>::format(format_args!(
            "/sys/devices/system/node/node{node}/distance\0"
        ));
        // At most 256 distances of up to three digits each.
        let mut row = [0u8; 2048];
        let len = read_whole_file(CStr::from_bytes_with_nul(path.as_bytes()).ok()?, &mut row)?;
        nearest_node_in_distance_row(node, &row[..len], online, candidates)
    }

    #[cfg(not(miri))]
    fn process_info(pinfo: ProcessInfo) -> ProcessInfo {
        posix::process_info_kib(pinfo)
    }

    const HAS_FORK: bool = true;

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
