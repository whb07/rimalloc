//! x86-64: an AVX2 copy, `rep stosb` fills, and RIP-relative access to
//! statics.

use core::ffi::c_void;
use core::ptr;

#[path = "x86_64/memcpy.rs"]
mod memcpy;

pub use memcpy::_mi_memcpy;

/// The address of an unmangled `static` declared with `hidden_static!`, as a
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
                options(nostack, preserves_flags)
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

/// The value of a `usize` static declared with `hidden_static!`.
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
#[cfg(not(all(target_os = "linux", not(miri))))]
macro_rules! static_load_usize {
    ($static:path) => {
        // SAFETY: reads an initialized `usize` static by value.
        unsafe { $static }
    };
}

/// Gives the unmangled static named here hidden visibility, which is what lets
/// `static_addr!` address it RIP-relative in a shared object.
#[cfg(target_os = "linux")]
macro_rules! hidden_static {
    ($name:literal) => {
        core::arch::global_asm!(concat!(".hidden ", $name));
    };
}
#[cfg(not(target_os = "linux"))]
macro_rules! hidden_static {
    ($name:literal) => {};
}
pub(crate) use hidden_static;

/// Defines a `static mut` that `static_addr!` addresses RIP-relative: unmangled
/// and hidden on ELF, an ordinary static elsewhere.
#[cfg(target_os = "linux")]
macro_rules! pic_static {
    ($(#[$meta:meta])* $vis:vis static mut $name:ident: $ty:ty = $init:expr;) => {
        $(#[$meta])*
        #[unsafe(no_mangle)]
        $vis static mut $name: $ty = $init;
        core::arch::global_asm!(concat!(".hidden ", stringify!($name)));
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

/// Highest virtual address bits of a user-space pointer: x86-64 canonical
/// user addresses end at 47 bits.
pub(crate) const MAX_VABITS: usize = 47;

/// The longest fill `rep stosb` should handle: zero until `cpu_init` finds a
/// CPU with fast short `rep stosb`. The C ABI fast paths read it by name.
#[unsafe(no_mangle)]
pub(crate) static mut _mi_cpu_stosb_max: usize = 0;
hidden_static!("_mi_cpu_stosb_max");

/// Detects CPU features the fast paths use. Called once, during process
/// initialization, before any other thread runs allocator code.
pub(crate) fn cpu_init() {
    #[cfg(not(miri))]
    {
        use core::arch::x86_64::__cpuid_count;
        // SAFETY: CPUID is available on every x86-64 CPU; any leaf and subleaf
        // is defined and accesses no memory.
        let (vendor, leaf7, leaf7_1) =
            unsafe { (__cpuid_count(0, 0), __cpuid_count(7, 0), __cpuid_count(7, 1)) };
        let amd = vendor.ecx == 0x444d_4163;
        let fsrm = (leaf7.edx & (1 << 4)) != 0;
        let fsrs = (leaf7_1.ebx & (1 << 11)) != 0;
        if fsrs || (amd && fsrm) {
            // SAFETY: process initialization is single-threaded here; the
            // threshold is published before allocator readers proceed.
            unsafe { _mi_cpu_stosb_max = 127 };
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
/// `dst..dst + n` must be valid for writes.
#[inline]
pub unsafe fn _mi_memset(dst: *mut c_void, val: i32, n: usize) {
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
    #[cfg(target_os = "linux")]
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
    #[cfg(not(target_os = "linux"))]
    unsafe {
        let table = base.add(TABLE_OFFSET).cast::<*mut u8>().read();
        if table.is_null() {
            base.add(index << SHIFT)
        } else {
            table.add(index * ELEMENT_SIZE)
        }
    }
}
