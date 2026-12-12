//! Architectures with no hand-written fast paths: the compiler's copy and
//! fill, and ordinary access to statics.

use core::ffi::c_void;
use core::ptr;

/// Highest virtual address bits of a user-space pointer.
pub(crate) const MAX_VABITS: usize = 48;

/// Detects CPU features the fast paths use. There are none here.
#[inline]
pub(crate) fn cpu_init() {}

/// # Safety
/// For `n > 0`, `src` must point to `n` initialized readable bytes and `dst` to
/// `n` writable bytes; the regions must be disjoint. No alignment is required.
/// For `n == 0`, neither pointer is accessed and each may be null or dangling.
#[inline]
pub unsafe fn _mi_memcpy(dst: *mut c_void, src: *const c_void, n: usize) -> *mut c_void {
    // SAFETY: the caller provides the initialized source and disjoint writable
    // destination ranges required by copy_nonoverlapping.
    unsafe { ptr::copy_nonoverlapping(src.cast::<u8>(), dst.cast::<u8>(), n) };
    dst
}

/// # Safety
/// `dst..dst + n` must be valid for writes.
#[inline]
pub unsafe fn _mi_memset(dst: *mut c_void, val: i32, n: usize) {
    unsafe { ptr::write_bytes(dst.cast::<u8>(), val as u8, n) };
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
    unsafe {
        let table = base.add(TABLE_OFFSET).cast::<*mut u8>().read();
        if table.is_null() {
            base.add(index << SHIFT)
        } else {
            table.add(index * ELEMENT_SIZE)
        }
    }
}

/// The address of a `static`, as a `*mut u8`.
macro_rules! static_addr {
    ($static:path) => {
        core::ptr::addr_of!($static).cast::<u8>().cast_mut()
    };
}
pub(crate) use static_addr;

/// Declares that `static_addr!` will be used on the unmangled static named
/// here. Nothing to do on this architecture.
macro_rules! hidden_static {
    ($name:literal) => {};
}
pub(crate) use hidden_static;

/// Defines a `static mut` that `static_addr!` addresses. An ordinary static on
/// this architecture.
macro_rules! pic_static {
    ($(#[$meta:meta])* $vis:vis static mut $name:ident: $ty:ty = $init:expr;) => {
        $(#[$meta])*
        $vis static mut $name: $ty = $init;
    };
}
pub(crate) use pic_static;
