//! x86-64: an AVX2 copy, `rep stosb` fills, and RIP-relative access to
//! statics.

use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::AtomicUsize;

#[path = "x86_64/memcpy.rs"]
mod memcpy;

pub use memcpy::_mi_memcpy;

/// The address of an unmangled `static` given hidden visibility, as a
/// `*mut u8`. On ELF this is one RIP-relative `lea`, where the compiler would
/// load the address from the GOT.
#[cfg(all(target_os = "linux", not(miri)))]
macro_rules! static_addr {
    ($static:path) => {{
        let address: *mut u8;
        // SAFETY: a RIP-relative address calculation that accesses no memory.
        unsafe {
            core::arch::asm!(
                "lea {address}, [rip + {symbol}]",
                address = lateout(reg) address,
                symbol = sym $static,
                options(nomem, nostack, preserves_flags)
            );
        }
        address
    }};
}
#[cfg(not(all(target_os = "linux", not(miri))))]
macro_rules! static_addr {
    ($static:path) => {
        core::ptr::addr_of!($static).cast::<u8>().cast_mut()
    };
}
pub(crate) use static_addr;

/// The value of an unmangled `usize` static given hidden visibility.
#[cfg(all(target_os = "linux", not(miri)))]
macro_rules! static_load_usize {
    ($static:path) => {{
        let value: usize;
        // SAFETY: a RIP-relative load of an initialized `usize` static.
        unsafe {
            core::arch::asm!(
                "mov {value}, qword ptr [rip + {symbol}]",
                value = lateout(reg) value,
                symbol = sym $static,
                options(nostack, readonly, preserves_flags)
            );
        }
        value
    }};
}
#[cfg(all(not(target_os = "linux"), not(miri)))]
macro_rules! static_load_usize {
    ($static:path) => {
        $static.load(core::sync::atomic::Ordering::Relaxed)
    };
}

/// Defines a `static mut` that `static_addr!` addresses RIP-relative: hidden
/// with a crate-private link name on ELF, an ordinary static elsewhere.
#[cfg(target_os = "linux")]
macro_rules! pic_static {
    ($(#[$meta:meta])* $vis:vis static mut $name:ident: $ty:ty = $init:expr;) => {
        $(#[$meta])*
        #[unsafe(export_name = concat!("__rimalloc_", stringify!($name)))]
        $vis static mut $name: $ty = $init;
        core::arch::global_asm!(concat!(".hidden __rimalloc_", stringify!($name)));
    };
}
#[cfg(not(target_os = "linux"))]
macro_rules! pic_static {
    ($(#[$meta:meta])* $vis:vis static mut $name:ident: $ty:ty = $init:expr;) => {
        $(#[$meta])*
        $vis static mut $name: $ty = $init;
    };
}
pub(crate) use pic_static;

/// The longest fill `rep stosb` should handle: zero until `cpu_init` finds a
/// CPU with fast short `rep stosb`. On Linux the x86-64 fast paths address it
/// RIP-relative with hidden visibility.
#[allow(non_upper_case_globals)]
#[cfg_attr(target_os = "linux", unsafe(export_name = "__rimalloc_cpu_stosb_max"))]
pub(crate) static _mi_cpu_stosb_max: AtomicUsize = AtomicUsize::new(0);
#[cfg(target_os = "linux")]
core::arch::global_asm!(".hidden __rimalloc_cpu_stosb_max");

/// Decides from CPUID register values whether short `rep stosb` is fast.
///
/// - AMD Zen 3+: `vendor.ecx == "cAMD"` (`0x444d_4163`) and FSRM
///   (`CPUID.(EAX=7, ECX=0):EDX[4]`).
/// - Intel Sapphire Rapids+ / FSRS: `CPUID.(EAX=7, ECX=1):EAX[11]`.
#[cfg(any(test, not(any(miri, mi_pal = "hooks", target_os = "none"))))]
#[inline]
const fn should_enable_stosb(
    max_basic_leaf: u32,
    vendor_ecx: u32,
    leaf7_max_subleaf: u32,
    leaf7_edx: u32,
    leaf7_1_eax: u32,
) -> bool {
    if max_basic_leaf < 7 {
        return false;
    }
    let amd = vendor_ecx == 0x444d_4163;
    let fsrm = (leaf7_edx & (1 << 4)) != 0;
    let fsrs = leaf7_max_subleaf >= 1 && (leaf7_1_eax & (1 << 11)) != 0;
    fsrs || (amd && fsrm)
}

/// Detects CPU features the fast paths use. Called once during process
/// initialization.
pub(crate) fn cpu_init() {
    // With no OS the embedder owns the CPU's feature state: nothing is probed.
    #[cfg(not(any(miri, mi_pal = "hooks", target_os = "none")))]
    {
        use core::arch::x86_64::__cpuid_count;
        // SAFETY: CPUID is available on every x86-64 CPU; leaf 0 reports the
        // highest supported basic leaf, and leaves 7/0 and 7/1 are queried
        // only when supported.
        let vendor = unsafe { __cpuid_count(0, 0) };
        let (leaf7_max_subleaf, leaf7_edx, leaf7_1_eax) = if vendor.eax >= 7 {
            let leaf7 = unsafe { __cpuid_count(7, 0) };
            let leaf7_1_eax = if leaf7.eax >= 1 {
                unsafe { __cpuid_count(7, 1) }.eax
            } else {
                0
            };
            (leaf7.eax, leaf7.edx, leaf7_1_eax)
        } else {
            (0, 0, 0)
        };
        if should_enable_stosb(
            vendor.eax,
            vendor.ecx,
            leaf7_max_subleaf,
            leaf7_edx,
            leaf7_1_eax,
        ) {
            _mi_cpu_stosb_max.store(127, core::sync::atomic::Ordering::Relaxed);
        }
    }
}

#[cfg(not(miri))]
#[inline]
fn stosb_max() -> usize {
    static_load_usize!(_mi_cpu_stosb_max)
}

/// # Safety
/// `dst..dst + n` must be valid for writes.
#[cfg(not(miri))]
#[inline]
unsafe fn rep_stosb(dst: *mut c_void, val: u8, n: usize) {
    unsafe {
        core::arch::asm!(
            "rep stosb",
            inout("rdi") dst => _,
            inout("rcx") n => _,
            in("al") val,
            options(nostack, preserves_flags),
        );
    }
}

/// # Safety
/// For `n > 0`, `dst..dst + n` must be valid for writes. For `n == 0`, `dst` is
/// not accessed and may be null or dangling.
#[inline]
pub unsafe fn _mi_memset(dst: *mut c_void, val: i32, n: usize) {
    if n == 0 {
        return;
    }
    unsafe {
        #[cfg(not(miri))]
        if n <= stosb_max() {
            rep_stosb(dst, val as u8, n);
            return;
        }
        ptr::write_bytes(dst.cast::<u8>(), val as u8, n);
    }
}

/// The element `index` of the array whose address is stored `TABLE_OFFSET`
/// bytes into `base`, or, if that address is null, the address `index <<
/// SHIFT` bytes into `base` itself. Elements are `ELEMENT_SIZE` bytes.
///
/// # Safety
/// `base + TABLE_OFFSET` must hold a readable pointer, and the selected
/// address must lie in the allocation it is derived from.
#[inline(always)]
pub(crate) unsafe fn table_or_inline_element<
    const TABLE_OFFSET: usize,
    const ELEMENT_SIZE: usize,
    const SHIFT: u32,
>(
    base: *mut u8,
    index: usize,
) -> *mut u8 {
    #[cfg(all(target_os = "linux", not(miri)))]
    {
        let address: usize;
        // SAFETY: the caller keeps the pointer at `base + TABLE_OFFSET`
        // readable; the selected address is computed, not dereferenced.
        unsafe {
            core::arch::asm!(
                "mov {address}, qword ptr [{base} + {table_offset}]",
                "test {address}, {address}",
                "je 2f",
                "imul {index}, {index}, {element_size}",
                "add {address}, {index}",
                "jmp 3f",
                "2:",
                "shl {index}, {shift}",
                "lea {address}, [{base} + {index}]",
                "3:",
                base = in(reg) base,
                index = inout(reg) index => _,
                address = out(reg) address,
                table_offset = const TABLE_OFFSET,
                element_size = const ELEMENT_SIZE,
                shift = const SHIFT,
                options(nostack, readonly)
            );
        }
        address as *mut u8
    }
    #[cfg(not(all(target_os = "linux", not(miri))))]
    unsafe {
        let table = base.add(TABLE_OFFSET).cast::<*mut u8>().read();
        if table.is_null() {
            base.add(index << SHIFT)
        } else {
            table.add(index * ELEMENT_SIZE)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::should_enable_stosb;

    #[test]
    fn cpuid_stosb_respects_leaf_bounds_and_fsrs_eax_bit11() {
        const AMD_ECX: u32 = 0x444d_4163;
        const INTEL_ECX: u32 = 0x6c65_746e;
        const FSRM: u32 = 1 << 4;
        const FSRS: u32 = 1 << 11;

        // Basic leaf < 7 must never enable short `rep stosb` even with all bits set.
        assert!(!should_enable_stosb(6, AMD_ECX, 1, u32::MAX, u32::MAX));
        assert!(!should_enable_stosb(0, INTEL_ECX, 1, u32::MAX, u32::MAX));

        // Intel with FSRS (leaf 7, subleaf 1, EAX[11]) enables stosb only when subleaf 1 exists.
        assert!(!should_enable_stosb(7, INTEL_ECX, 0, FSRM, FSRS));
        assert!(should_enable_stosb(7, INTEL_ECX, 1, 0, FSRS));
        assert!(!should_enable_stosb(7, INTEL_ECX, 1, FSRM, 0));

        // AMD with FSRM enables stosb even without subleaf 1.
        assert!(should_enable_stosb(7, AMD_ECX, 0, FSRM, 0));
        assert!(!should_enable_stosb(7, AMD_ECX, 0, 0, 0));
    }
}
