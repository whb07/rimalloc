//! Windows: thread-local slots read from the thread environment block, a slim
//! reader/writer lock, and Win32 for everything else.
//!
//! Large and huge OS pages and `VirtualAlloc2` aligned placement are not
//! implemented; the OS layer aligns by over-reserving, as upstream does on a
//! system without `VirtualAlloc2`.

#[cfg(not(miri))]
#[path = "../lock/srw.rs"]
mod lock;
#[cfg(miri)]
#[path = "../lock/spin.rs"]
mod lock;
#[path = "../sys/windows.rs"]
pub(crate) mod sys;
#[cfg(not(miri))]
#[path = "../tls/windows_teb.rs"]
mod tls;
#[cfg(miri)]
#[path = "../tls/std_tls.rs"]
mod tls;

use core::ffi::{CStr, c_char, c_int, c_void};
use core::mem::MaybeUninit;
use core::ptr;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::os::_mi_os_get_aligned_hint;
use crate::pal::contract::{self, mi_os_mem_config_t};
use crate::bits::MI_MiB;
use crate::types::{mi_msecs_t, mi_process_info_t, mi_theap_t};

pub(crate) use lock::Lock;
pub use sys::c_wchar;
pub(crate) use sys::{EAGAIN, EFAULT, EINVAL, ENOMEM, EOVERFLOW};
pub(crate) use tls::Tls;

#[cfg(miri)]
#[inline]
fn relax() {
    core::hint::spin_loop();
}

/// The calling thread's last Win32 error as the nonzero status of a failed
/// primitive.
fn last_error() -> c_int {
    // SAFETY: `GetLastError` has no preconditions.
    match unsafe { sys::GetLastError() } {
        0 => sys::ERROR_INVALID_PARAMETER as c_int,
        error => error as c_int,
    }
}

/// Saves and restores the calling thread's Win32 `LastError` across operations
/// reachable from `free()` (`free`, `decommit`, `reset`, `protect`, `out_stderr`).
struct PreserveLastError(sys::DWORD);

impl PreserveLastError {
    #[inline]
    fn enter() -> Self {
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

/// True while `loader_attach` holds the Windows PEB loader lock.
static IN_LOADER_LOCK: AtomicBool = AtomicBool::new(false);

fn filetime_ms(time: sys::FILETIME) -> mi_msecs_t {
    // A `FILETIME` counts 100-nanosecond intervals.
    let ticks = (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    (ticks / 10_000) as mi_msecs_t
}

pub(crate) struct Os;

impl contract::Memory for Os {
    unsafe fn mem_init(config: *mut mi_os_mem_config_t) {
        // Anchor this CGU's loader/CRT callback tables so multi-CGU `rlib` and
        // `staticlib` links always pull in the `.drectve` `/INCLUDE:` entries.
        #[cfg(not(miri))]
        {
            core::hint::black_box(&raw const PROCESS_ATTACH);
            core::hint::black_box(&raw const PROCESS_DETACH);
            core::hint::black_box(&raw const CRT_INIT);
        }
        if config.is_null() {
            return;
        }
        // SAFETY: the caller keeps the nonnull `config` writable, and the
        // system fills in the information structures it is given.
        unsafe {
            let mut info = MaybeUninit::<sys::SYSTEM_INFO>::zeroed();
            sys::GetSystemInfo(info.as_mut_ptr());
            let info = info.assume_init();
            if info.dwPageSize > 0 {
                (*config).page_size = info.dwPageSize as usize;
            }
            if info.dwAllocationGranularity > 0 {
                (*config).alloc_granularity = info.dwAllocationGranularity as usize;
            }
            let highest = info.lpMaximumApplicationAddress as usize;
            if highest > 0 {
                (*config).virtual_address_bits = (usize::BITS - highest.leading_zeros()) as usize;
            }
            let mut memory_kib = 0_u64;
            if sys::GetPhysicallyInstalledSystemMemory(&raw mut memory_kib) != 0 {
                (*config).physical_memory_in_kib =
                    usize::try_from(memory_kib).unwrap_or(usize::MAX);
            }
            (*config).large_page_size = 0;
            (*config).has_overcommit = false;
            (*config).has_partial_free = false;
            (*config).has_virtual_reserve = true;
            (*config).has_transparent_huge_pages = false;
        }
    }

    unsafe fn alloc(
        hint_addr: *mut c_void,
        size: usize,
        try_alignment: usize,
        commit: bool,
        _allow_large: bool,
        is_large: *mut bool,
        is_zero: *mut bool,
        addr: *mut *mut c_void,
    ) -> c_int {
        let flags = if commit {
            sys::MEM_RESERVE | sys::MEM_COMMIT
        } else {
            sys::MEM_RESERVE
        };
        // SAFETY: `VirtualAlloc` treats the address as a placement request;
        // the caller keeps the nonnull out-pointers writable.
        unsafe {
            let mut p = ptr::null_mut();
            if hint_addr.is_null() && try_alignment > 1 {
                let hint = _mi_os_get_aligned_hint(try_alignment, size);
                if !hint.is_null() {
                    p = sys::VirtualAlloc(hint, size, flags, sys::PAGE_READWRITE);
                }
            }
            if p.is_null() {
                p = sys::VirtualAlloc(hint_addr, size, flags, sys::PAGE_READWRITE);
            }
            if p.is_null() && !hint_addr.is_null() {
                p = sys::VirtualAlloc(ptr::null_mut(), size, flags, sys::PAGE_READWRITE);
            }
            if !is_large.is_null() {
                *is_large = false;
            }
            if !is_zero.is_null() {
                *is_zero = true;
            }
            if !addr.is_null() {
                *addr = p;
            }
            if p.is_null() { last_error() } else { 0 }
        }
    }

    unsafe fn free(addr: *mut c_void, _size: usize) -> c_int {
        let _preserve = PreserveLastError::enter();
        // SAFETY: `addr` is, or lies just inside, a region `alloc` reserved.
        unsafe {
            if sys::VirtualFree(addr, 0, sys::MEM_RELEASE) != 0 {
                return 0;
            }
            let mut error = last_error();
            if error == sys::ERROR_INVALID_ADDRESS as c_int {
                // The OS layer's aligned fallback can hand back a pointer just
                // inside the reserved region; release the region from its base.
                let mut info = MaybeUninit::<sys::MEMORY_BASIC_INFORMATION>::zeroed();
                if sys::VirtualQuery(
                    addr,
                    info.as_mut_ptr(),
                    size_of::<sys::MEMORY_BASIC_INFORMATION>(),
                ) != 0
                {
                    let base = info.assume_init().AllocationBase;
                    if !base.is_null()
                        && base < addr
                        && (addr as usize) - (base as usize) < 4 * MI_MiB
                    {
                        error = if sys::VirtualFree(base, 0, sys::MEM_RELEASE) != 0 {
                            0
                        } else {
                            last_error()
                        };
                    }
                }
            }
            error
        }
    }

    unsafe fn commit(start: *mut c_void, size: usize, is_zero: *mut bool) -> c_int {
        // SAFETY: the range lies in a region `alloc` reserved.
        unsafe {
            if !is_zero.is_null() {
                // Committing pages that were already committed does not zero them.
                *is_zero = false;
            }
            if sys::VirtualAlloc(start, size, sys::MEM_COMMIT, sys::PAGE_READWRITE).is_null() {
                last_error()
            } else {
                0
            }
        }
    }

    unsafe fn decommit(start: *mut c_void, size: usize, needs_recommit: *mut bool) -> c_int {
        if size == 0 {
            if !needs_recommit.is_null() {
                // SAFETY: the caller keeps the nonnull `needs_recommit` writable.
                unsafe { *needs_recommit = false };
            }
            return 0;
        }
        let _preserve = PreserveLastError::enter();
        // SAFETY: the range lies in a region `alloc` reserved.
        unsafe {
            if !needs_recommit.is_null() {
                *needs_recommit = true;
            }
            if sys::VirtualFree(start, size, sys::MEM_DECOMMIT) != 0 {
                0
            } else {
                last_error()
            }
        }
    }

    unsafe fn reset(start: *mut c_void, size: usize) -> c_int {
        let _preserve = PreserveLastError::enter();
        // SAFETY: the range is committed memory of a region `alloc` reserved.
        let p = unsafe { sys::VirtualAlloc(start, size, sys::MEM_RESET, sys::PAGE_READWRITE) };
        if p.is_null() { last_error() } else { 0 }
    }

    unsafe fn reuse(_start: *mut c_void, _size: usize) -> c_int {
        0
    }

    unsafe fn protect(start: *mut c_void, size: usize, protect: bool) -> c_int {
        let _preserve = PreserveLastError::enter();
        let protection = if protect {
            sys::PAGE_NOACCESS
        } else {
            sys::PAGE_READWRITE
        };
        let mut previous = 0;
        // SAFETY: the range is committed memory of a region `alloc` reserved.
        if unsafe { sys::VirtualProtect(start, size, protection, &raw mut previous) } != 0 {
            0
        } else {
            last_error()
        }
    }

    unsafe fn alloc_huge_os_pages(
        _hint_addr: *mut c_void,
        _size: usize,
        _numa_node: c_int,
        is_zero: *mut bool,
        addr: *mut *mut c_void,
    ) -> c_int {
        // SAFETY: the caller keeps the nonnull out-pointers writable.
        unsafe {
            if !is_zero.is_null() {
                *is_zero = false;
            }
            if !addr.is_null() {
                *addr = ptr::null_mut();
            }
        }
        sys::ENOMEM
    }
}

impl contract::Threads for Os {
    // The loader's thread-detach callback below tears a thread down; there is
    // no per-thread hook to arm.

    unsafe fn exit_hook_install() {
        #[cfg(not(miri))]
        tls::Tls::init_hot_slots();
    }

    unsafe fn exit_hook_remove() {}

    unsafe fn exit_hook_arm(_theap: *mut mi_theap_t) {}

    fn yield_now() {
        // SAFETY: `SwitchToThread` has no preconditions.
        let _ = unsafe { sys::SwitchToThread() };
    }

    fn is_in_threadpool() -> bool {
        #[cfg(miri)]
        {
            false
        }
        #[cfg(not(miri))]
        {
            // SAFETY: the TEB is live for the calling thread and holds a pointer
            // at this offset.
            unsafe {
                !sys::teb()
                    .add(sys::TEB_THREAD_POOL_DATA)
                    .cast::<*mut c_void>()
                    .read()
                    .is_null()
            }
        }
    }
}

impl contract::Services for Os {
    /// The system's generator can take loader and heap locks.
    const RANDOM_BUF_DURING_HEAP_INIT: bool = false;

    fn abort() -> ! {
        // SAFETY: ends the calling process.
        unsafe {
            let _ = sys::TerminateProcess(sys::GetCurrentProcess(), 3);
        }
        loop {
            core::hint::spin_loop();
        }
    }

    fn clock_now_ms() -> Option<mi_msecs_t> {
        #[cfg(miri)]
        {
            None
        }
        #[cfg(not(miri))]
        {
            use core::sync::atomic::AtomicI64;
            static FREQUENCY: AtomicI64 = AtomicI64::new(0);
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
                Some((count / frequency) * 1000 + (count % frequency) * 1000 / frequency)
            }
        }
    }

    fn random_buf_ready() -> bool {
        !IN_LOADER_LOCK.load(Ordering::Acquire)
    }

    unsafe fn random_buf(buf: *mut c_void, buf_len: usize) -> bool {
        // Never invoke `BCryptGenRandom` while holding the PEB loader lock:
        // its first call dynamically loads `bcryptprimitives.dll`.
        if IN_LOADER_LOCK.load(Ordering::Acquire) {
            return false;
        }
        let Ok(len) = u32::try_from(buf_len) else {
            return false;
        };
        // SAFETY: the caller keeps `buf` writable for `buf_len` bytes.
        unsafe {
            sys::BCryptGenRandom(
                ptr::null_mut(),
                buf.cast::<u8>(),
                len,
                sys::BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            ) >= 0
        }
    }

    unsafe fn out_stderr(msg: *const c_char) {
        if msg.is_null() {
            return;
        }
        let _preserve = PreserveLastError::enter();
        // SAFETY: the caller passes a nul-terminated string.
        unsafe {
            let handle = sys::GetStdHandle(sys::STD_ERROR_HANDLE);
            if handle.is_null() || handle == sys::INVALID_HANDLE_VALUE {
                return;
            }
            let bytes = CStr::from_ptr(msg).to_bytes();
            let mut offset = 0;
            while offset < bytes.len() {
                let chunk = u32::try_from(bytes.len() - offset).unwrap_or(u32::MAX);
                let mut written = 0;
                if sys::WriteFile(
                    handle,
                    bytes.as_ptr().add(offset),
                    chunk,
                    &raw mut written,
                    ptr::null_mut(),
                ) == 0
                    || written == 0
                {
                    return;
                }
                offset += written as usize;
            }
        }
    }

    fn is_stdio_stream(stream: *mut c_void) -> bool {
        if stream.is_null() {
            return false;
        }
        // SAFETY: UCRT's `__acrt_iob_func(1)` / `(2)` return `stdout` / `stderr`.
        unsafe { stream == sys::__acrt_iob_func(1) || stream == sys::__acrt_iob_func(2) }
    }

    fn set_errno(err: c_int) {
        // SAFETY: UCRT's `_errno()` returns this thread's writable errno slot.
        let slot = unsafe { sys::_errno() };
        if !slot.is_null() {
            // SAFETY: checked non-null above.
            unsafe { *slot = err };
        }
    }

    unsafe fn c_getenv(name: *const c_char) -> *const c_char {
        // SAFETY: the caller passes a nul-terminated name.
        unsafe { sys::getenv(name) }
    }

    unsafe fn getenv(name: *const c_char, result: *mut c_char, result_size: usize) -> bool {
        #[cfg(miri)]
        {
            let _ = (name, result, result_size);
            false
        }
        #[cfg(not(miri))]
        {
            if name.is_null() || result.is_null() || result_size == 0 {
                return false;
            }
            let size = u32::try_from(result_size).unwrap_or(u32::MAX);
            // SAFETY: `name` is nul-terminated and `result` is writable for
            // `result_size` bytes.
            unsafe {
                *result = 0;
                let len = sys::GetEnvironmentVariableA(name, result, size);
                len > 0 && len < size
            }
        }
    }

    fn numa_node() -> usize {
        let mut processor = sys::PROCESSOR_NUMBER::default();
        let mut node = 0_u16;
        // SAFETY: both calls write the structures they are given.
        unsafe {
            sys::GetCurrentProcessorNumberEx(&raw mut processor);
            if sys::GetNumaProcessorNodeEx(&raw const processor, &raw mut node) == 0 {
                return 0;
            }
        }
        // The system reports an unknown node as 0xffff.
        if node == u16::MAX { 0 } else { usize::from(node) }
    }

    fn numa_node_count() -> usize {
        let mut highest = 0_u32;
        // SAFETY: the call writes the one `u32` it is given.
        if unsafe { sys::GetNumaHighestNodeNumber(&raw mut highest) } == 0 {
            return 1;
        }
        highest as usize + 1
    }

    unsafe fn process_info(pinfo: *mut mi_process_info_t) {
        if pinfo.is_null() {
            return;
        }
        // SAFETY: the caller keeps the nonnull `pinfo` writable; the system
        // fills in the structures it is given.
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
                (*pinfo).utime = filetime_ms(user);
                (*pinfo).stime = filetime_ms(kernel);
            }
            let mut counters = sys::PROCESS_MEMORY_COUNTERS {
                cb: size_of::<sys::PROCESS_MEMORY_COUNTERS>() as u32,
                ..Default::default()
            };
            if sys::K32GetProcessMemoryInfo(process, &raw mut counters, counters.cb) != 0 {
                (*pinfo).current_rss = counters.WorkingSetSize;
                (*pinfo).peak_rss = counters.PeakWorkingSetSize;
                (*pinfo).current_commit = counters.PagefileUsage;
                (*pinfo).peak_commit = counters.PeakPagefileUsage;
                (*pinfo).page_faults = counters.PageFaultCount as usize;
            }
        }
    }

    unsafe fn realpath(name: *const c_char, resolved: *mut c_char) -> *mut c_char {
        // SAFETY: the caller sized `resolved` from `path_max`.
        let len = unsafe {
            sys::GetFullPathNameA(name, sys::MAX_PATH as u32, resolved, ptr::null_mut())
        };
        // A path that does not fit is reported as the size it needs.
        if len == 0 || len as usize >= sys::MAX_PATH {
            ptr::null_mut()
        } else {
            resolved
        }
    }

    fn path_max() -> isize {
        sys::MAX_PATH as isize
    }
}

/// Returns true if the PE image at `module` has `IMAGE_FILE_DLL` set.
///
/// # Safety
///
/// `module` must be null or the base address of a loaded PE image whose DOS
/// and NT file headers are readable.
unsafe fn module_is_dll(module: *const c_void) -> bool {
    if module.is_null() {
        return false;
    }
    let base = module.cast::<u8>();
    // SAFETY: valid PE images start with `IMAGE_DOS_HEADER` (64 bytes), with
    // `e_magic` at 0 and `e_lfanew` at 0x3c.
    unsafe {
        let dos_magic = u16::from_le_bytes([base.read(), base.add(1).read()]);
        if dos_magic != sys::IMAGE_DOS_SIGNATURE {
            return false;
        }
        let lfanew = i32::from_le_bytes([
            base.add(0x3c).read(),
            base.add(0x3d).read(),
            base.add(0x3e).read(),
            base.add(0x3f).read(),
        ]);
        if lfanew < 0 {
            return false;
        }
        let nt = base.add(lfanew as usize);
        let nt_sig = u32::from_le_bytes([nt.read(), nt.add(1).read(), nt.add(2).read(), nt.add(3).read()]);
        if nt_sig != sys::IMAGE_NT_SIGNATURE {
            return false;
        }
        // `IMAGE_FILE_HEADER.Characteristics` sits 18 bytes past the 4-byte PE
        // signature (offset 22 from `IMAGE_NT_HEADERS`).
        let characteristics = u16::from_le_bytes([nt.add(22).read(), nt.add(23).read()]);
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
    unsafe { crate::pal::mi_process_detach() };
}

#[cfg(not(miri))]
extern "C" fn crt_init() -> c_int {
    if current_module_is_dll() {
        // SAFETY: `crt_done` is a plain C-ABI function of this image.
        let _ = unsafe { sys::atexit(crt_done) };
    } else {
        // In an EXE, `.CRT$XIB` runs on the main thread after the PEB loader
        // lock has been released and before `main`, so `BCryptGenRandom` is now
        // safe to reseed `theap_main.random`.
        // SAFETY: `loader_attach` already ran process initialization.
        unsafe { crate::allocator::init::_mi_reinit_main_random_if_weak() };
    }
    0
}

#[cfg(not(miri))]
unsafe extern "system" fn loader_attach(_module: *mut c_void, reason: u32, _reserved: *mut c_void) {
    // Make the linker keep the TLS directory.
    core::hint::black_box(&raw const sys::_tls_used);
    if reason == sys::DLL_PROCESS_ATTACH {
        IN_LOADER_LOCK.store(true, Ordering::Release);
        // SAFETY: the loader calls this once, before any other thread runs.
        unsafe { crate::pal::mi_process_attach() };
        IN_LOADER_LOCK.store(false, Ordering::Release);
    }
}

#[cfg(not(miri))]
unsafe extern "system" fn loader_detach(module: *mut c_void, reason: u32, _reserved: *mut c_void) {
    // SAFETY: the loader serializes these notifications; thread detach runs on
    // the exiting thread.
    unsafe {
        match reason {
            sys::DLL_PROCESS_DETACH if !module_is_dll(module.cast_const()) => {
                crate::pal::mi_process_detach();
            }
            sys::DLL_THREAD_DETACH => crate::internal::_mi_thread_done(ptr::null_mut()),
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
        image[0x40 + 22..0x40 + 24].copy_from_slice(&(0x0022_u16 | sys::IMAGE_FILE_DLL).to_le_bytes());
        assert!(unsafe { module_is_dll(image.as_ptr().cast()) });
    }
}
