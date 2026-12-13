//! Checks every fact in `sys/windows.rs` against the `windows-sys` crate
//! (PAL_SPEC.md gate G7). The checks are constant assertions, so building the
//! tests for a Windows target verifies them.

use core::mem::{align_of, offset_of, size_of};

use windows_sys::Win32::Foundation as foundation;
use windows_sys::Win32::Security::Cryptography as cryptography;
use windows_sys::Win32::System::Console as console;
use windows_sys::Win32::System::Kernel as kernel;
use windows_sys::Win32::System::Memory as memory;
use windows_sys::Win32::System::ProcessStatus as process_status;
use windows_sys::Win32::System::SystemInformation as system_information;
use windows_sys::Win32::System::SystemServices as system_services;
use windows_sys::Win32::System::Threading as threading;

use crate::pal::backend::sys;

const _: () = {
    assert!(sys::ERROR_INVALID_PARAMETER == foundation::ERROR_INVALID_PARAMETER);
    assert!(sys::ERROR_INVALID_ADDRESS == foundation::ERROR_INVALID_ADDRESS);
    assert!(sys::MAX_PATH == foundation::MAX_PATH as usize);

    assert!(sys::MEM_COMMIT == memory::MEM_COMMIT);
    assert!(sys::MEM_RESERVE == memory::MEM_RESERVE);
    assert!(sys::MEM_DECOMMIT == memory::MEM_DECOMMIT);
    assert!(sys::MEM_RELEASE == memory::MEM_RELEASE);
    assert!(sys::MEM_RESET == memory::MEM_RESET);
    assert!(sys::PAGE_NOACCESS == memory::PAGE_NOACCESS);
    assert!(sys::PAGE_READWRITE == memory::PAGE_READWRITE);

    assert!(sys::STD_ERROR_HANDLE == console::STD_ERROR_HANDLE);
    assert!(sys::TLS_OUT_OF_INDEXES == threading::TLS_OUT_OF_INDEXES);
    assert!(
        sys::BCRYPT_USE_SYSTEM_PREFERRED_RNG == cryptography::BCRYPT_USE_SYSTEM_PREFERRED_RNG
    );
    assert!(sys::DLL_PROCESS_DETACH == system_services::DLL_PROCESS_DETACH);
    assert!(sys::DLL_PROCESS_ATTACH == system_services::DLL_PROCESS_ATTACH);
    assert!(sys::DLL_THREAD_DETACH == system_services::DLL_THREAD_DETACH);

    assert!(size_of::<sys::BOOL>() == size_of::<windows_sys::core::BOOL>());
    assert!(size_of::<sys::HANDLE>() == size_of::<foundation::HANDLE>());
    assert!(size_of::<sys::c_wchar>() == 2);

    assert!(
        size_of::<sys::SYSTEM_INFO>() == size_of::<system_information::SYSTEM_INFO>()
            && align_of::<sys::SYSTEM_INFO>() == align_of::<system_information::SYSTEM_INFO>()
    );
    assert!(
        offset_of!(sys::SYSTEM_INFO, dwPageSize)
            == offset_of!(system_information::SYSTEM_INFO, dwPageSize)
    );
    assert!(
        offset_of!(sys::SYSTEM_INFO, lpMaximumApplicationAddress)
            == offset_of!(system_information::SYSTEM_INFO, lpMaximumApplicationAddress)
    );
    assert!(
        offset_of!(sys::SYSTEM_INFO, dwAllocationGranularity)
            == offset_of!(system_information::SYSTEM_INFO, dwAllocationGranularity)
    );

    assert!(
        size_of::<sys::MEMORY_BASIC_INFORMATION>()
            == size_of::<memory::MEMORY_BASIC_INFORMATION>()
            && align_of::<sys::MEMORY_BASIC_INFORMATION>()
                == align_of::<memory::MEMORY_BASIC_INFORMATION>()
    );
    assert!(
        offset_of!(sys::MEMORY_BASIC_INFORMATION, AllocationBase)
            == offset_of!(memory::MEMORY_BASIC_INFORMATION, AllocationBase)
    );

    assert!(
        size_of::<sys::FILETIME>() == size_of::<foundation::FILETIME>()
            && align_of::<sys::FILETIME>() == align_of::<foundation::FILETIME>()
    );

    assert!(
        size_of::<sys::PROCESS_MEMORY_COUNTERS>()
            == size_of::<process_status::PROCESS_MEMORY_COUNTERS>()
            && align_of::<sys::PROCESS_MEMORY_COUNTERS>()
                == align_of::<process_status::PROCESS_MEMORY_COUNTERS>()
    );
    assert!(
        offset_of!(sys::PROCESS_MEMORY_COUNTERS, PageFaultCount)
            == offset_of!(process_status::PROCESS_MEMORY_COUNTERS, PageFaultCount)
    );
    assert!(
        offset_of!(sys::PROCESS_MEMORY_COUNTERS, PeakWorkingSetSize)
            == offset_of!(process_status::PROCESS_MEMORY_COUNTERS, PeakWorkingSetSize)
    );
    assert!(
        offset_of!(sys::PROCESS_MEMORY_COUNTERS, WorkingSetSize)
            == offset_of!(process_status::PROCESS_MEMORY_COUNTERS, WorkingSetSize)
    );
    assert!(
        offset_of!(sys::PROCESS_MEMORY_COUNTERS, PagefileUsage)
            == offset_of!(process_status::PROCESS_MEMORY_COUNTERS, PagefileUsage)
    );
    assert!(
        offset_of!(sys::PROCESS_MEMORY_COUNTERS, PeakPagefileUsage)
            == offset_of!(process_status::PROCESS_MEMORY_COUNTERS, PeakPagefileUsage)
    );

    assert!(
        size_of::<sys::PROCESSOR_NUMBER>() == size_of::<kernel::PROCESSOR_NUMBER>()
            && align_of::<sys::PROCESSOR_NUMBER>() == align_of::<kernel::PROCESSOR_NUMBER>()
    );
    assert!(
        size_of::<sys::SRWLOCK>() == size_of::<threading::SRWLOCK>()
            && align_of::<sys::SRWLOCK>() == align_of::<threading::SRWLOCK>()
    );
};

/// The offsets `tls::windows_teb` reads are the documented `TEB` layout:
/// 64 direct TLS slots, then, after the fields between them, the pointer to
/// the expansion slots.
#[test]
fn teb_offsets_are_consistent() {
    assert_eq!(sys::TLS_DIRECT_SLOTS, 64);
    assert_eq!(sys::TLS_EXPANSION_SLOTS, 1024);
    assert_eq!(sys::TEB_TLS_SLOTS, 0x1480);
    assert_eq!(sys::TEB_TLS_EXPANSION_SLOTS, 0x1780);
    assert_eq!(
        sys::TEB_TLS_SLOTS + 64 * size_of::<usize>(),
        0x1680,
        "the direct slots end before the expansion pointer"
    );
    assert!(!sys::teb().is_null());
    assert_eq!(
        sys::INVALID_HANDLE_VALUE as usize,
        foundation::INVALID_HANDLE_VALUE as usize
    );
}
