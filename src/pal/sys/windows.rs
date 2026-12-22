//! Declarations of the Win32 facts the PAL uses. No other file declares an OS
//! symbol, constant or layout for this backend.
//! `sys_windows.rs` checks them against the `windows-sys` crate.

// Win32 spells its names this way.
#![allow(non_camel_case_types, non_snake_case, non_upper_case_globals)]
#![allow(clippy::upper_case_acronyms)]
#![cfg_attr(miri, allow(dead_code))]

use core::ffi::{c_char, c_int, c_void};

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
compile_error!("src/pal/sys/windows.rs has no bindings for this architecture");

pub(crate) type BOOL = i32;
pub(crate) type DWORD = u32;
pub(crate) type HANDLE = *mut c_void;

// The C runtime's `errno` values, which the allocator reports errors with.
#[cfg(any(test, rimalloc_errno))]
pub(crate) const ENOMEM: c_int = 12;
#[cfg(any(test, rimalloc_errno))]
pub(crate) const EINVAL: c_int = 22;

pub(crate) const ERROR_INVALID_PARAMETER: DWORD = 87;
pub(crate) const ERROR_INVALID_ADDRESS: DWORD = 487;

pub(crate) const MEM_COMMIT: DWORD = 0x1000;
pub(crate) const MEM_RESERVE: DWORD = 0x2000;
pub(crate) const MEM_DECOMMIT: DWORD = 0x4000;
pub(crate) const MEM_RELEASE: DWORD = 0x8000;
pub(crate) const MEM_RESET: DWORD = 0x8_0000;
pub(crate) const PAGE_NOACCESS: DWORD = 0x01;
pub(crate) const PAGE_READWRITE: DWORD = 0x04;

pub(crate) const STD_ERROR_HANDLE: DWORD = -12_i32 as DWORD;
pub(crate) const INVALID_HANDLE_VALUE: HANDLE = core::ptr::without_provenance_mut(usize::MAX);
pub(crate) const TLS_OUT_OF_INDEXES: DWORD = DWORD::MAX;

pub(crate) const DLL_PROCESS_DETACH: DWORD = 0;
pub(crate) const DLL_PROCESS_ATTACH: DWORD = 1;
pub(crate) const DLL_THREAD_DETACH: DWORD = 3;

pub(crate) const IMAGE_DOS_SIGNATURE: u16 = 0x5a4d;
pub(crate) const IMAGE_NT_SIGNATURE: u32 = 0x0000_4550;
pub(crate) const IMAGE_FILE_DLL: u16 = 0x2000;
pub(crate) const GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT: DWORD = 0x0000_0002;
pub(crate) const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: DWORD = 0x0000_0004;

/// Offsets into the thread environment block, the same on x64 and ARM64:
/// `TlsSlots[64]` and the pointer to the 1024 expansion slots.
pub(crate) const TEB_TLS_SLOTS: usize = 0x1480;
pub(crate) const TEB_TLS_EXPANSION_SLOTS: usize = 0x1780;
pub(crate) const TLS_DIRECT_SLOTS: DWORD = 64;
/// `TEB.ThreadPoolData`, non-null on a thread-pool worker.
pub(crate) const TEB_THREAD_POOL_DATA: usize = 0x1778;
pub(crate) const TLS_EXPANSION_SLOTS: DWORD = 1024;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct SYSTEM_INFO {
    pub(crate) wProcessorArchitecture: u16,
    pub(crate) wReserved: u16,
    pub(crate) dwPageSize: DWORD,
    pub(crate) lpMinimumApplicationAddress: *mut c_void,
    pub(crate) lpMaximumApplicationAddress: *mut c_void,
    pub(crate) dwActiveProcessorMask: usize,
    pub(crate) dwNumberOfProcessors: DWORD,
    pub(crate) dwProcessorType: DWORD,
    pub(crate) dwAllocationGranularity: DWORD,
    pub(crate) wProcessorLevel: u16,
    pub(crate) wProcessorRevision: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct MEMORY_BASIC_INFORMATION {
    pub(crate) BaseAddress: *mut c_void,
    pub(crate) AllocationBase: *mut c_void,
    pub(crate) AllocationProtect: DWORD,
    pub(crate) PartitionId: u16,
    pub(crate) RegionSize: usize,
    pub(crate) State: DWORD,
    pub(crate) Protect: DWORD,
    pub(crate) Type: DWORD,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct FILETIME {
    pub(crate) dwLowDateTime: DWORD,
    pub(crate) dwHighDateTime: DWORD,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PROCESS_MEMORY_COUNTERS {
    pub(crate) cb: DWORD,
    pub(crate) PageFaultCount: DWORD,
    pub(crate) PeakWorkingSetSize: usize,
    pub(crate) WorkingSetSize: usize,
    pub(crate) QuotaPeakPagedPoolUsage: usize,
    pub(crate) QuotaPagedPoolUsage: usize,
    pub(crate) QuotaPeakNonPagedPoolUsage: usize,
    pub(crate) QuotaNonPagedPoolUsage: usize,
    pub(crate) PagefileUsage: usize,
    pub(crate) PeakPagefileUsage: usize,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PROCESSOR_NUMBER {
    pub(crate) Group: u16,
    pub(crate) Number: u8,
    pub(crate) Reserved: u8,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct GROUP_AFFINITY {
    pub(crate) Mask: usize,
    pub(crate) Group: u16,
    pub(crate) Reserved: [u16; 3],
}

/// An `SRWLOCK`: one pointer-sized word, zero when unlocked.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct SRWLOCK {
    pub(crate) Ptr: *mut c_void,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    pub(crate) fn GetLastError() -> DWORD;
    pub(crate) fn SetLastError(err: DWORD);
    pub(crate) fn GetModuleHandleExA(
        flags: DWORD,
        module_name: *const c_char,
        module: *mut *mut c_void,
    ) -> BOOL;
    pub(crate) fn GetSystemInfo(info: *mut SYSTEM_INFO);

    pub(crate) fn VirtualAlloc(
        addr: *mut c_void,
        size: usize,
        allocation_type: DWORD,
        protect: DWORD,
    ) -> *mut c_void;
    pub(crate) fn VirtualAllocExNuma(
        process: HANDLE,
        addr: *mut c_void,
        size: usize,
        allocation_type: DWORD,
        protect: DWORD,
        preferred: DWORD,
    ) -> *mut c_void;
    pub(crate) fn VirtualFree(addr: *mut c_void, size: usize, free_type: DWORD) -> BOOL;
    pub(crate) fn VirtualQuery(
        addr: *const c_void,
        info: *mut MEMORY_BASIC_INFORMATION,
        length: usize,
    ) -> usize;
    pub(crate) fn VirtualProtect(
        addr: *mut c_void,
        size: usize,
        new_protect: DWORD,
        old_protect: *mut DWORD,
    ) -> BOOL;

    pub(crate) fn TlsAlloc() -> DWORD;
    pub(crate) fn TlsFree(index: DWORD) -> BOOL;
    pub(crate) fn TlsSetValue(index: DWORD, value: *mut c_void) -> BOOL;

    pub(crate) fn AcquireSRWLockExclusive(lock: *mut SRWLOCK);
    pub(crate) fn TryAcquireSRWLockExclusive(lock: *mut SRWLOCK) -> u8;
    pub(crate) fn ReleaseSRWLockExclusive(lock: *mut SRWLOCK);

    pub(crate) fn SwitchToThread() -> BOOL;
    pub(crate) fn QueryPerformanceCounter(count: *mut i64) -> BOOL;
    pub(crate) fn QueryPerformanceFrequency(frequency: *mut i64) -> BOOL;

    pub(crate) fn GetStdHandle(std_handle: DWORD) -> HANDLE;
    pub(crate) fn WriteFile(
        file: HANDLE,
        buffer: *const u8,
        bytes_to_write: DWORD,
        bytes_written: *mut DWORD,
        overlapped: *mut c_void,
    ) -> BOOL;
    pub(crate) fn GetEnvironmentVariableA(
        name: *const c_char,
        buffer: *mut c_char,
        size: DWORD,
    ) -> DWORD;

    pub(crate) fn GetCurrentProcess() -> HANDLE;
    pub(crate) fn TerminateProcess(process: HANDLE, exit_code: u32) -> BOOL;
    pub(crate) fn GetProcessTimes(
        process: HANDLE,
        creation_time: *mut FILETIME,
        exit_time: *mut FILETIME,
        kernel_time: *mut FILETIME,
        user_time: *mut FILETIME,
    ) -> BOOL;
    pub(crate) fn K32GetProcessMemoryInfo(
        process: HANDLE,
        counters: *mut PROCESS_MEMORY_COUNTERS,
        size: DWORD,
    ) -> BOOL;

    pub(crate) fn GetCurrentProcessorNumberEx(processor: *mut PROCESSOR_NUMBER);
    pub(crate) fn GetNumaProcessorNodeEx(
        processor: *const PROCESSOR_NUMBER,
        node: *mut u16,
    ) -> BOOL;
    pub(crate) fn GetNumaHighestNodeNumber(highest_node: *mut u32) -> BOOL;
    pub(crate) fn GetNumaNodeProcessorMaskEx(node: u16, mask: *mut GROUP_AFFINITY) -> BOOL;
}

#[link(name = "bcryptprimitives", kind = "raw-dylib")]
unsafe extern "system" {
    pub(crate) fn ProcessPrng(data: *mut u8, len: usize) -> BOOL;
}

unsafe extern "C" {
    /// UCRT thread-local `errno` slot.
    #[cfg(any(test, rimalloc_errno))]
    pub(crate) fn _errno() -> *mut c_int;
    /// Registers a process-exit callback in the current module's CRT table.
    pub(crate) fn atexit(func: extern "C" fn()) -> c_int;

    /// The image's TLS directory. Referring to it makes the linker emit the
    /// directory, without which the loader runs no TLS callbacks.
    pub(crate) static _tls_used: u8;
}

/// The thread environment block of the calling thread.
#[inline(always)]
pub(crate) fn teb() -> *mut u8 {
    let teb: *mut u8;
    #[cfg(target_arch = "x86_64")]
    // SAFETY: `gs:[0x30]` holds the TEB's own address (`NT_TIB.Self`).
    unsafe {
        core::arch::asm!(
            "mov {teb}, qword ptr gs:[0x30]",
            teb = out(reg) teb,
            options(nostack, preserves_flags, readonly),
        );
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: Windows reserves `x18` for the TEB pointer.
    unsafe {
        core::arch::asm!(
            "mov {teb}, x18",
            teb = out(reg) teb,
            options(nomem, nostack, preserves_flags),
        );
    }
    teb
}

/// Reads `TEB.ThreadPoolData` for the calling thread.
///
/// # Safety
///
/// The calling thread must have a live TEB.
#[inline(always)]
pub(crate) unsafe fn teb_thread_pool_data() -> *mut c_void {
    // SAFETY: `TEB_THREAD_POOL_DATA` is a pointer-sized slot in the live TEB.
    unsafe { teb().add(TEB_THREAD_POOL_DATA).cast::<*mut c_void>().read() }
}
