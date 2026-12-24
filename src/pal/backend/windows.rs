//! Windows: thread-local slots read from the thread environment block, a slim
//! reader/writer lock, and Win32 for everything else.
//!
//! Large and huge OS pages and `VirtualAlloc2` aligned placement are not
//! implemented; the OS layer aligns by over-reserving, as upstream does on a
//! system without `VirtualAlloc2`.

#[cfg(not(miri))]
#[path = "../lock/srw.rs"]
mod lock;
#[path = "../sys/windows.rs"]
pub(crate) mod sys;
#[cfg(not(miri))]
#[path = "../tls/windows_teb.rs"]
mod tls;

#[cfg(any(not(miri), test, rimalloc_errno))]
use core::ffi::c_int;
use core::ffi::c_void;
#[cfg(not(miri))]
use core::ffi::{CStr, c_char};
#[cfg(not(miri))]
use core::mem::MaybeUninit;
use core::ptr::{self, NonNull};
#[cfg(not(miri))]
use core::sync::atomic::Ordering;

#[cfg(not(miri))]
use crate::pal::cpu_nodes::CpuNodeCache;
#[cfg(not(miri))]
use rimalloc_core::__raw::config::MIB;
#[cfg(not(miri))]
use rimalloc_core::{
    CommitMode, CommitOutcome, DecommitOutcome, HostHooks, MemConfig, MemorySource, NumaNodeMask,
    NumaOps, OsAlloc, OsAllocRequest, OsError, PageAccess, ProcessInfo,
};

#[cfg(any(test, rimalloc_errno))]
pub(crate) use sys::{EINVAL, ENOMEM};

#[cfg(any(test, rimalloc_errno_get))]
pub(crate) fn get_errno() -> c_int {
    // SAFETY: UCRT's `_errno()` returns this thread's errno slot.
    let slot = unsafe { sys::_errno() };
    if slot.is_null() {
        0
    } else {
        // SAFETY: checked non-null above.
        unsafe { *slot }
    }
}

#[cfg(any(test, rimalloc_errno))]
pub(crate) fn set_errno(err: c_int) {
    // SAFETY: UCRT's `_errno()` returns this thread's writable errno slot.
    let slot = unsafe { sys::_errno() };
    if !slot.is_null() {
        // SAFETY: checked non-null above.
        unsafe { *slot = err };
    }
}

#[cfg(not(miri))]
pub(crate) type Tls = tls::Tls;
#[cfg(not(miri))]
pub(crate) type Lock = lock::Lock;
#[cfg(not(miri))]
pub(crate) const HOSTED: HostHooks = HostHooks {
    process_info,
    ..tls::HOOKS
};

/// Indexed by `group * 64 + number`. `GetCurrentProcessorNumberEx` runs in
/// userspace without touching `LastError`, so a hit costs no kernel trap.
#[cfg(not(miri))]
static CPU_TO_NODE: CpuNodeCache = CpuNodeCache::new();

/// The calling thread's last Win32 error as a non-zero [`OsError`].
#[cfg(not(miri))]
fn last_error() -> OsError {
    // SAFETY: `GetLastError` has no preconditions.
    match unsafe { sys::GetLastError() } {
        0 => OsError::new(sys::ERROR_INVALID_PARAMETER as c_int),
        error => OsError::new(error as c_int),
    }
}

#[cfg(not(miri))]
#[inline]
fn win32_ok(ok: sys::BOOL) -> Result<(), OsError> {
    if ok != 0 { Ok(()) } else { Err(last_error()) }
}

/// Saves and restores the calling thread's Win32 `LastError` across operations
/// reachable from `free()` (`free`, `decommit`, `reset`, `protect`, `write_stderr`,
/// `clock_now_ms`, and lazy TLS allocation).
pub(super) struct PreserveLastError(sys::DWORD);

impl PreserveLastError {
    #[inline]
    pub(super) fn enter() -> Self {
        // SAFETY: `GetLastError` has no preconditions.
        Self(unsafe { sys::GetLastError() })
    }
}

impl Drop for PreserveLastError {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: `SetLastError` has no preconditions.
        unsafe { sys::SetLastError(self.0) };
    }
}

#[cfg(not(miri))]
fn filetime_ms(time: sys::FILETIME) -> i64 {
    // A `FILETIME` counts 100-nanosecond intervals.
    let ticks = (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    (ticks / 10_000) as i64
}

pub(crate) struct Os;

#[cfg(not(miri))]
// SAFETY: Win32 `VirtualAlloc` returns exclusively owned, aligned, zeroed
// memory; `free`/`decommit`/`reset`/`protect` preserve `LastError`.
unsafe impl rimalloc_core::Memory for Os {
    const SOURCE: MemorySource = MemorySource::Reservable;
    const FOREIGN_POINTERS: bool = false;
    const ADDRESS_BASE: bool = false;

    fn mem_config() -> MemConfig {
        // Anchor this CGU's loader/CRT callback tables so multi-CGU `rlib` and
        // `staticlib` links always pull in the `.drectve` `/INCLUDE:` entries.
        core::hint::black_box(&raw const PROCESS_ATTACH);
        core::hint::black_box(&raw const PROCESS_DETACH);
        core::hint::black_box(&raw const CRT_INIT);
        // SAFETY: `GetSystemInfo` fills in the `SYSTEM_INFO` structure.
        let info = unsafe {
            let mut info = MaybeUninit::<sys::SYSTEM_INFO>::zeroed();
            sys::GetSystemInfo(info.as_mut_ptr());
            info.assume_init()
        };
        let highest = info.lpMaximumApplicationAddress as usize;
        let page_size = if info.dwPageSize > 0 {
            info.dwPageSize as usize
        } else {
            MemConfig::DEFAULT.page_size()
        };
        let alloc_granularity = if info.dwAllocationGranularity > 0 {
            info.dwAllocationGranularity as usize
        } else {
            MemConfig::DEFAULT.alloc_granularity()
        };
        let va_bits = if highest > 0 {
            // The page map covers at most `MemConfig::DEFAULT.virtual_address_bits()`;
            // a wider user address space (57-bit linear addresses) is used only up to that.
            ((usize::BITS - highest.leading_zeros()) as usize)
                .min(MemConfig::DEFAULT.virtual_address_bits())
        } else {
            MemConfig::DEFAULT.virtual_address_bits()
        };
        MemConfig::new(page_size, alloc_granularity, va_bits).with_can_decommit(true)
    }

    unsafe fn alloc(req: OsAllocRequest) -> Result<OsAlloc, OsError> {
        let size = req.size.get();
        let flags = match req.commit {
            CommitMode::Commit => sys::MEM_RESERVE | sys::MEM_COMMIT,
            CommitMode::ReserveOnly => sys::MEM_RESERVE,
        };
        let alloc_at = |addr: *mut c_void, numa_node: Option<u8>| -> Option<NonNull<u8>> {
            let p = match numa_node {
                Some(node) => {
                    // SAFETY: `GetCurrentProcess` returns a pseudo-handle; `VirtualAllocExNuma`
                    // treats `addr` as a placement hint and prefers physical memory on `node`.
                    unsafe {
                        sys::VirtualAllocExNuma(
                            sys::GetCurrentProcess(),
                            addr,
                            size,
                            flags,
                            sys::PAGE_READWRITE,
                            u32::from(node),
                        )
                    }
                }
                None => {
                    // SAFETY: `VirtualAlloc` treats the address as a placement request.
                    unsafe { sys::VirtualAlloc(addr, size, flags, sys::PAGE_READWRITE) }
                }
            };
            NonNull::new(p.cast::<u8>())
        };
        let try_with_hint = |numa_node: Option<u8>| {
            req.hint
                .and_then(|hint| alloc_at(hint.as_ptr().cast::<c_void>(), numa_node))
                .or_else(|| alloc_at(ptr::null_mut(), numa_node))
        };
        let ptr = match req.numa_node {
            Some(node) => try_with_hint(Some(node)).or_else(|| try_with_hint(None)),
            None => try_with_hint(None),
        }
        .ok_or_else(last_error)?;
        Ok(OsAlloc {
            ptr,
            is_large: false,
            is_zero: true,
        })
    }

    unsafe fn free(addr: NonNull<u8>, _size: usize) -> Result<(), OsError> {
        let _preserve = PreserveLastError::enter();
        let raw = addr.as_ptr().cast::<c_void>();
        // SAFETY: `addr` is, or lies just inside, a region `alloc` reserved.
        let Err(err) = win32_ok(unsafe { sys::VirtualFree(raw, 0, sys::MEM_RELEASE) }) else {
            return Ok(());
        };
        if err.code() == sys::ERROR_INVALID_ADDRESS as c_int {
            // The OS layer's aligned fallback can hand back a pointer just
            // inside the reserved region; release the region from its base.
            let mut info = MaybeUninit::<sys::MEMORY_BASIC_INFORMATION>::zeroed();
            if unsafe {
                sys::VirtualQuery(
                    raw,
                    info.as_mut_ptr(),
                    size_of::<sys::MEMORY_BASIC_INFORMATION>(),
                )
            } != 0
            {
                let base = unsafe { info.assume_init() }.AllocationBase;
                if !base.is_null() && base < raw && (raw as usize) - (base as usize) < 4 * MIB {
                    return win32_ok(unsafe { sys::VirtualFree(base, 0, sys::MEM_RELEASE) });
                }
            }
        }
        Err(err)
    }

    unsafe fn commit(start: NonNull<u8>, size: usize) -> Result<CommitOutcome, OsError> {
        // SAFETY: the range lies in a region `alloc` reserved.
        let p = unsafe {
            sys::VirtualAlloc(
                start.as_ptr().cast::<c_void>(),
                size,
                sys::MEM_COMMIT,
                sys::PAGE_READWRITE,
            )
        };
        if p.is_null() {
            Err(last_error())
        } else {
            // Committing pages that were already committed does not zero them.
            Ok(CommitOutcome { is_zero: false })
        }
    }

    unsafe fn decommit(start: NonNull<u8>, size: usize) -> Result<DecommitOutcome, OsError> {
        if size == 0 {
            return Ok(DecommitOutcome {
                needs_recommit: false,
            });
        }
        let _preserve = PreserveLastError::enter();
        // SAFETY: the range lies in a region `alloc` reserved.
        win32_ok(unsafe {
            sys::VirtualFree(start.as_ptr().cast::<c_void>(), size, sys::MEM_DECOMMIT)
        })
        .map(|()| DecommitOutcome {
            needs_recommit: true,
        })
    }

    unsafe fn reset(start: NonNull<u8>, size: usize) -> Result<(), OsError> {
        let _preserve = PreserveLastError::enter();
        // SAFETY: the range is committed memory of a region `alloc` reserved.
        let p = unsafe {
            sys::VirtualAlloc(
                start.as_ptr().cast::<c_void>(),
                size,
                sys::MEM_RESET,
                sys::PAGE_READWRITE,
            )
        };
        if p.is_null() {
            Err(last_error())
        } else {
            Ok(())
        }
    }

    unsafe fn protect(start: NonNull<u8>, size: usize, access: PageAccess) -> Result<(), OsError> {
        let _preserve = PreserveLastError::enter();
        let protection = match access {
            PageAccess::NoAccess => sys::PAGE_NOACCESS,
            PageAccess::ReadWrite => sys::PAGE_READWRITE,
        };
        let mut previous = 0;
        // SAFETY: the range is committed memory of a region `alloc` reserved.
        win32_ok(unsafe {
            sys::VirtualProtect(
                start.as_ptr().cast::<c_void>(),
                size,
                protection,
                &raw mut previous,
            )
        })
    }
}

// SAFETY: Windows loader `DLL_THREAD_DETACH` tears threads down before TLS
// reclamation; `SwitchToThread` never allocates or unwinds.
unsafe impl rimalloc_core::Threads for Os {
    // The loader's thread-detach callback below tears a thread down; there is
    // no per-thread hook to arm.

    unsafe fn exit_hook_install(_on_exit: unsafe extern "C" fn(*mut c_void)) {
        #[cfg(not(miri))]
        tls::allocate_hot_indices();
    }

    unsafe fn exit_hook_arm(_token: Option<NonNull<c_void>>) {}

    fn yield_now() {
        // SAFETY: `SwitchToThread` has no preconditions.
        let _ = unsafe { sys::SwitchToThread() };
    }

    #[cfg(not(miri))]
    #[inline]
    fn is_in_threadpool() -> bool {
        // SAFETY: the TEB is live for the calling thread.
        !unsafe { sys::teb_thread_pool_data() }.is_null()
    }
}

#[cfg(not(miri))]
fn numa_node() -> usize {
    let mut processor = sys::PROCESSOR_NUMBER::default();
    // SAFETY: `GetCurrentProcessorNumberEx` writes `processor` in userspace
    // and does not alter `LastError`.
    unsafe { sys::GetCurrentProcessorNumberEx(&raw mut processor) };
    let idx = usize::from(processor.Group) * 64 + usize::from(processor.Number);
    if let Some(node) = CPU_TO_NODE.get(idx) {
        return node;
    }
    let _preserve = PreserveLastError::enter();
    let mut node = 0_u16;
    // SAFETY: `GetNumaProcessorNodeEx` reads `processor` and writes `node`.
    if unsafe { sys::GetNumaProcessorNodeEx(&raw const processor, &raw mut node) } == 0 {
        return 0;
    }
    // The system reports an unknown node as 0xffff.
    if node == u16::MAX {
        return 0;
    }
    CPU_TO_NODE.set(idx, usize::from(node));
    usize::from(node)
}

#[cfg(not(miri))]
fn numa_nodes() -> NumaNodeMask {
    let _preserve = PreserveLastError::enter();
    let mut highest = 0_u32;
    // SAFETY: the call writes the one `u32` it is given.
    if unsafe { sys::GetNumaHighestNodeNumber(&raw mut highest) } == 0 || highest == 0 {
        return NumaNodeMask::SINGLE_ZERO;
    }
    let max_node = highest.min(u32::from(u8::MAX)) as u16;
    let mut mask = NumaNodeMask::EMPTY;
    for node in 0..=max_node {
        let mut affinity = sys::GROUP_AFFINITY::default();
        // SAFETY: `affinity` is writable storage for one `GROUP_AFFINITY`.
        if unsafe { sys::GetNumaNodeProcessorMaskEx(node, &raw mut affinity) } != 0
            && affinity.Mask != 0
        {
            mask.set(node as u8);
        }
    }
    mask
}

#[cfg(not(miri))]
fn process_info(mut pinfo: ProcessInfo) -> ProcessInfo {
    // SAFETY: the system fills in the structures it is given.
    unsafe {
        let process = sys::GetCurrentProcess();
        let mut creation = sys::FILETIME::default();
        let mut exit = sys::FILETIME::default();
        let mut kernel = sys::FILETIME::default();
        let mut user = sys::FILETIME::default();
        if sys::GetProcessTimes(
            process,
            &raw mut creation,
            &raw mut exit,
            &raw mut kernel,
            &raw mut user,
        ) != 0
        {
            pinfo.utime = filetime_ms(user);
            pinfo.stime = filetime_ms(kernel);
        }
        let mut counters = sys::PROCESS_MEMORY_COUNTERS {
            cb: size_of::<sys::PROCESS_MEMORY_COUNTERS>() as u32,
            ..Default::default()
        };
        if sys::K32GetProcessMemoryInfo(process, &raw mut counters, counters.cb) != 0 {
            pinfo.current_rss = counters.WorkingSetSize;
            pinfo.peak_rss = counters.PeakWorkingSetSize;
            pinfo.current_commit = counters.PagefileUsage;
            pinfo.peak_commit = counters.PeakPagefileUsage;
            pinfo.page_faults = counters.PageFaultCount as usize;
        }
    }
    pinfo
}

#[cfg(not(miri))]
/// Calls `GetEnvironmentVariableA` into `dst[..cap]`:
/// - `Ok(None)` when the variable is unset;
/// - `Ok(Some(n))` when the full `n`-byte value (with `n < cap`) was copied;
/// - `Err(needed)` when the variable is set and requires `needed` bytes
///   (including the trailing NUL).
///
/// # Safety
/// `dst` must be writable for `cap` bytes.
unsafe fn get_env_into(name: &CStr, dst: *mut u8, cap: u32) -> Result<Option<usize>, usize> {
    // SAFETY: `SetLastError` and `GetLastError` have no preconditions;
    // `name` is nul-terminated and `dst` is writable for `cap` bytes.
    unsafe {
        sys::SetLastError(0);
        let len = sys::GetEnvironmentVariableA(name.as_ptr(), dst.cast::<c_char>(), cap);
        let err = sys::GetLastError();
        if len == 0 {
            // Only `err == 0` indicates an explicitly empty variable; any
            // Win32 error (including `ERROR_ENVVAR_NOT_FOUND`) is treated
            // as missing rather than a truthy empty string.
            if err == 0 { Ok(Some(0)) } else { Ok(None) }
        } else if len < cap {
            Ok(Some(len as usize))
        } else {
            Err(len as usize)
        }
    }
}

#[cfg(not(miri))]
#[cold]
#[inline(never)]
fn getenv_exact_fit(name: &CStr, result: &mut [u8]) -> Result<Option<usize>, ()> {
    // Win32 environment variables are at most 32,767 characters plus NUL.
    const MAX_ENV_BUF: usize = 32_768;
    if result.len() >= MAX_ENV_BUF {
        return Err(());
    }
    let mut buf = [0u8; MAX_ENV_BUF];
    let cap = (result.len() + 1) as u32;
    // SAFETY: `buf` is writable for `cap <= MAX_ENV_BUF` bytes.
    match unsafe { get_env_into(name, buf.as_mut_ptr(), cap) } {
        Ok(Some(n)) => {
            result[..n].copy_from_slice(&buf[..n]);
            Ok(Some(n))
        }
        Ok(None) => Ok(None),
        Err(_) => Err(()),
    }
}

// SAFETY: Win32 services never allocate from this allocator or unwind.
unsafe impl rimalloc_core::Services for Os {
    #[cfg(not(miri))]
    const NUMA: NumaOps = NumaOps {
        current_node: numa_node,
        nodes: numa_nodes,
        ..NumaOps::SINGLE_NODE
    };

    fn abort() -> ! {
        // SAFETY: ends the calling process.
        unsafe {
            let _ = sys::TerminateProcess(sys::GetCurrentProcess(), 3);
        }
        loop {
            core::hint::spin_loop();
        }
    }

    #[cfg(not(miri))]
    fn clock_now_ms() -> Option<u64> {
        use core::sync::atomic::AtomicI64;
        static FREQUENCY: AtomicI64 = AtomicI64::new(0);
        let _preserve = PreserveLastError::enter();
        // SAFETY: both calls write the one `i64` they are given.
        unsafe {
            let mut frequency = FREQUENCY.load(Ordering::Relaxed);
            if frequency == 0 {
                if sys::QueryPerformanceFrequency(&raw mut frequency) == 0 || frequency <= 0 {
                    return None;
                }
                FREQUENCY.store(frequency, Ordering::Relaxed);
            }
            let mut count = 0;
            if sys::QueryPerformanceCounter(&raw mut count) == 0 {
                return None;
            }
            let count = u64::try_from(count).ok()?;
            let freq = frequency as u64;
            Some(
                (count / freq)
                    .saturating_mul(1000)
                    .saturating_add((count % freq) * 1000 / freq),
            )
        }
    }

    #[cfg(not(miri))]
    fn random_buf(buf: &mut [u8]) -> bool {
        if buf.is_empty() {
            return true;
        }
        // `ProcessPrng` is imported directly from `bcryptprimitives.dll`, so
        // the PE loader initializes it before `.CRT$XLB` / `DllMain` run and
        // calling it never takes the loader lock dynamically.
        // SAFETY: `buf` is writable for `buf.len()` bytes.
        unsafe { sys::ProcessPrng(buf.as_mut_ptr(), buf.len()) != 0 }
    }

    fn write_stderr(bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let _preserve = PreserveLastError::enter();
        // SAFETY: `bytes` is readable for `bytes.len()` bytes.
        unsafe {
            let handle = sys::GetStdHandle(sys::STD_ERROR_HANDLE);
            if handle.is_null() || handle == sys::INVALID_HANDLE_VALUE {
                return;
            }
            let mut remaining = bytes;
            while !remaining.is_empty() {
                let chunk = u32::try_from(remaining.len()).unwrap_or(u32::MAX);
                let mut written = 0;
                if sys::WriteFile(
                    handle,
                    remaining.as_ptr(),
                    chunk,
                    &raw mut written,
                    ptr::null_mut(),
                ) == 0
                    || written == 0
                {
                    return;
                }
                remaining = remaining.get(written as usize..).unwrap_or(&[]);
            }
        }
    }

    #[cfg(not(miri))]
    fn getenv(name: &CStr, result: &mut [u8]) -> Result<Option<usize>, ()> {
        let _last_error = PreserveLastError::enter();
        // `GetEnvironmentVariableA` needs 1 extra byte in `lpBuffer` for a
        // trailing NUL (`nSize == value_len + 1`). Probe through a small stack
        // buffer for short slices (including `&mut []` and 64-byte option
        // buffers), and fall back to `getenv_exact_fit` only on an exact-fit
        // `result.len() >= 129` boundary hit.
        let mut scratch = [0u8; 129];
        if result.len() < scratch.len() {
            // SAFETY: `scratch` is writable for `result.len() + 1 <= 129` bytes.
            return match unsafe {
                get_env_into(name, scratch.as_mut_ptr(), (result.len() + 1) as u32)
            } {
                Ok(Some(n)) => {
                    result[..n].copy_from_slice(&scratch[..n]);
                    Ok(Some(n))
                }
                Ok(None) => Ok(None),
                Err(_) => Err(()),
            };
        }
        let cap = u32::try_from(result.len()).unwrap_or(u32::MAX);
        // SAFETY: `result` is writable for `cap <= result.len()` bytes.
        match unsafe { get_env_into(name, result.as_mut_ptr(), cap) } {
            Ok(found) => Ok(found),
            Err(needed) if needed == result.len() + 1 => getenv_exact_fit(name, result),
            Err(_) => Err(()),
        }
    }
}

/// Returns true if the PE image at `module` has `IMAGE_FILE_DLL` set.
///
/// # Safety
///
/// `module` must be null or the base address of a loaded PE image whose DOS
/// and NT file headers are readable.
#[cfg(any(not(miri), test))]
unsafe fn module_is_dll(module: *const c_void) -> bool {
    if module.is_null() {
        return false;
    }
    let base = module.cast::<u8>();
    // SAFETY: valid PE images start with `IMAGE_DOS_HEADER` (64 bytes), with
    // `e_magic` at 0 and `e_lfanew` at 0x3c.
    unsafe {
        let dos_magic = u16::from_le(base.cast::<u16>().read_unaligned());
        if dos_magic != sys::IMAGE_DOS_SIGNATURE {
            return false;
        }
        let lfanew = i32::from_le(base.add(0x3c).cast::<i32>().read_unaligned());
        if lfanew < 0 {
            return false;
        }
        let nt = base.add(lfanew as usize);
        let nt_sig = u32::from_le(nt.cast::<u32>().read_unaligned());
        if nt_sig != sys::IMAGE_NT_SIGNATURE {
            return false;
        }
        // `IMAGE_FILE_HEADER.Characteristics` sits 18 bytes past the 4-byte PE
        // signature (offset 22 from `IMAGE_NT_HEADERS`).
        let characteristics = u16::from_le(nt.add(22).cast::<u16>().read_unaligned());
        (characteristics & sys::IMAGE_FILE_DLL) == sys::IMAGE_FILE_DLL
    }
}

#[cfg(not(miri))]
fn current_module_is_dll() -> bool {
    let mut module = ptr::null_mut();
    // SAFETY: passes a function address in this image and a writable out-ptr.
    let ok = unsafe {
        sys::GetModuleHandleExA(
            sys::GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS
                | sys::GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            (current_module_is_dll as *const ()).cast::<c_char>(),
            &raw mut module,
        )
    };
    ok != 0 && unsafe { module_is_dll(module.cast_const()) }
}

// The loader calls the entries of the image's TLS callback table, which
// exists for images with a TLS directory, for process and thread attach and
// detach. As upstream does, attach is taken from an early entry (`.CRT$XLB`),
// before other initializers, and detach from a late one (`.CRT$XLY`), after
// thread-local destructors. In a DLL, TLS `DLL_PROCESS_DETACH` runs *before*
// CRT `atexit` and static destructors, so DLL process detach is deferred to an
// `atexit` handler registered from `.CRT$XIB`.

#[cfg(not(miri))]
extern "C" fn crt_done() {
    // SAFETY: invoked once at DLL unload after static destructors.
    unsafe { crate::pal::process_detach() };
}

#[cfg(not(miri))]
extern "C" fn crt_init() -> c_int {
    if current_module_is_dll() {
        // SAFETY: `crt_done` is a plain C-ABI function of this image.
        let _ = unsafe { sys::atexit(crt_done) };
    }
    0
}

#[cfg(not(miri))]
unsafe extern "system" fn loader_attach(_module: *mut c_void, reason: u32, _reserved: *mut c_void) {
    // Make the linker keep the TLS directory.
    core::hint::black_box(&raw const sys::_tls_used);
    if reason == sys::DLL_PROCESS_ATTACH {
        // SAFETY: the loader calls this once, before any other thread runs.
        unsafe { crate::pal::process_attach() };
    }
}

#[cfg(not(miri))]
unsafe extern "system" fn loader_detach(module: *mut c_void, reason: u32, _reserved: *mut c_void) {
    // SAFETY: the loader serializes these notifications; thread detach runs on
    // the exiting thread.
    unsafe {
        match reason {
            sys::DLL_PROCESS_DETACH if !module_is_dll(module.cast_const()) => {
                crate::pal::process_detach();
            }
            sys::DLL_THREAD_DETACH => {
                rimalloc_core::Allocator::<crate::pal::ActivePal>::new().thread_exit();
            }
            _ => {}
        }
    }
}

#[cfg(not(miri))]
#[used]
#[unsafe(link_section = ".CRT$XLB")]
pub(crate) static PROCESS_ATTACH: unsafe extern "system" fn(*mut c_void, u32, *mut c_void) =
    loader_attach;

#[cfg(not(miri))]
#[used]
#[unsafe(link_section = ".CRT$XLY")]
pub(crate) static PROCESS_DETACH: unsafe extern "system" fn(*mut c_void, u32, *mut c_void) =
    loader_detach;

#[cfg(not(miri))]
#[used]
#[unsafe(link_section = ".CRT$XIB")]
pub(crate) static CRT_INIT: extern "C" fn() -> c_int = crt_init;

#[cfg(test)]
mod tests {
    use super::{module_is_dll, sys};

    #[test]
    fn pe_header_dll_detection_handles_exe_dll_and_invalid_headers() {
        assert!(!unsafe { module_is_dll(core::ptr::null()) });

        let mut image = [0u8; 128];
        // Invalid DOS magic -> false.
        assert!(!unsafe { module_is_dll(image.as_ptr().cast()) });

        // Valid DOS header pointing to NT header at offset 0x40.
        image[0..2].copy_from_slice(&sys::IMAGE_DOS_SIGNATURE.to_le_bytes());
        image[0x3c..0x40].copy_from_slice(&0x40_i32.to_le_bytes());
        image[0x40..0x44].copy_from_slice(&sys::IMAGE_NT_SIGNATURE.to_le_bytes());
        // EXE characteristics (IMAGE_FILE_DLL clear) -> false.
        image[0x40 + 22..0x40 + 24].copy_from_slice(&0x0022_u16.to_le_bytes());
        assert!(!unsafe { module_is_dll(image.as_ptr().cast()) });

        // DLL characteristics (IMAGE_FILE_DLL set) -> true.
        image[0x40 + 22..0x40 + 24]
            .copy_from_slice(&(0x0022_u16 | sys::IMAGE_FILE_DLL).to_le_bytes());
        assert!(unsafe { module_is_dll(image.as_ptr().cast()) });
    }
}
