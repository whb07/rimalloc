//! ELF thread-local storage, defined and accessed in assembly.
//!
//! Stable Rust has no `#[thread_local]`, so this module writes what that
//! attribute produces: one object in the thread-local data section, read and
//! written relative to the thread pointer with the initial-exec model. Nothing
//! here allocates or calls into the C library, on any thread, at any time.

use core::arch::{asm, global_asm};
use core::ffi::c_void;

use crate::pal::contract::{self, ThreadSlot};
use crate::types::ThreadId;

const _: () = assert!(ThreadSlot::COUNT <= 8 && size_of::<usize>() == 8);
const _: () = assert!(ThreadSlot::THEAP_DEFAULT == 0 && ThreadSlot::THEAP_CACHED == 1);
const _: () = assert!(ThreadSlot::THEAP_MAIN == 2 && ThreadSlot::THREAD_LOCALS == 3);

// The block: eight words, aligned as a pointer is. A stricter alignment than
// the process's static thread-local area has (16 bytes on aarch64 glibc)
// makes the loader refuse to `dlopen` a library that holds this block. The
// heap and thread-local-table slots start at their empty sentinels so the
// allocation fast path needs no null check. The symbol is global so accessors inlined into other crates can
// name it, hidden so it never leaves the linked image, and versioned because
// its layout is shared with the C ABI fast-path assembly (slot 0 at offset 0).
global_asm!(
    ".pushsection .tdata.__rimalloc_tls_v1,\"awT\",%progbits",
    ".globl __rimalloc_tls_v1",
    ".hidden __rimalloc_tls_v1",
    ".type __rimalloc_tls_v1,%tls_object",
    ".size __rimalloc_tls_v1,64",
    ".p2align 3",
    "__rimalloc_tls_v1:",
    ".quad {theap_empty}",
    ".quad {theap_empty}",
    ".quad 0",
    ".quad {thread_locals_empty}",
    ".quad 0",
    ".quad 0",
    ".quad 0",
    ".quad 0",
    ".popsection",
    theap_empty = sym crate::allocator::init::_mi_theap_empty,
    thread_locals_empty = sym crate::allocator::threadlocal::mi_thread_locals_empty,
);

pub(crate) struct Tls;

impl contract::Tls for Tls {
    const INIT_AS_NULL: bool = false;

    #[cfg(target_arch = "x86_64")]
    #[inline(always)]
    fn get<const SLOT: usize>() -> *mut c_void {
        const {
            assert!(SLOT < ThreadSlot::COUNT, "ThreadSlot index out of range");
        }
        let value: *mut c_void;
        // SAFETY: the linker resolves the block's offset from the thread
        // pointer, FS is the thread pointer, and `SLOT` is within the block.
        unsafe {
            asm!(
                "mov {offset}, qword ptr [rip + __rimalloc_tls_v1@GOTTPOFF]",
                "mov {value}, qword ptr fs:[{offset} + {slot}]",
                offset = out(reg) _,
                value = lateout(reg) value,
                slot = const SLOT * 8,
                options(nostack, preserves_flags, readonly),
            );
        }
        value
    }

    #[cfg(target_arch = "x86_64")]
    #[inline(always)]
    fn set<const SLOT: usize>(value: *mut c_void) {
        const {
            assert!(SLOT < ThreadSlot::COUNT, "ThreadSlot index out of range");
        }
        // SAFETY: as in `get`; the block belongs to the calling thread.
        unsafe {
            asm!(
                "mov {offset}, qword ptr [rip + __rimalloc_tls_v1@GOTTPOFF]",
                "mov qword ptr fs:[{offset} + {slot}], {value}",
                offset = out(reg) _,
                value = in(reg) value,
                slot = const SLOT * 8,
                options(nostack, preserves_flags),
            );
        }
    }

    /// The thread pointer: the x86-64 psABI stores the thread control block's
    /// own address at `fs:0` on every C library.
    #[cfg(target_arch = "x86_64")]
    #[inline(always)]
    fn thread_id() -> ThreadId {
        let tid: usize;
        // SAFETY: `fs:0` is readable on every thread and holds the aligned,
        // non-null thread control block address.
        unsafe {
            asm!(
                "mov {tid}, qword ptr fs:[0]",
                tid = out(reg) tid,
                options(nostack, preserves_flags, readonly),
            );
            ThreadId::new_unchecked(tid)
        }
    }

    #[cfg(target_arch = "aarch64")]
    #[inline(always)]
    fn get<const SLOT: usize>() -> *mut c_void {
        const {
            assert!(SLOT < ThreadSlot::COUNT, "ThreadSlot index out of range");
        }
        let value: *mut c_void;
        // SAFETY: the linker resolves the block's offset from the thread
        // pointer, TPIDR_EL0 is the thread pointer, and `SLOT` is within the
        // block.
        unsafe {
            asm!(
                "adrp {offset}, :gottprel:__rimalloc_tls_v1",
                "ldr {offset}, [{offset}, :gottprel_lo12:__rimalloc_tls_v1]",
                "mrs {tp}, tpidr_el0",
                "add {tp}, {tp}, {offset}",
                "ldr {value}, [{tp}, #{slot}]",
                offset = out(reg) _,
                tp = out(reg) _,
                value = lateout(reg) value,
                slot = const SLOT * 8,
                options(nostack, preserves_flags, readonly),
            );
        }
        value
    }

    #[cfg(target_arch = "aarch64")]
    #[inline(always)]
    fn set<const SLOT: usize>(value: *mut c_void) {
        const {
            assert!(SLOT < ThreadSlot::COUNT, "ThreadSlot index out of range");
        }
        // SAFETY: as in `get`; the block belongs to the calling thread.
        unsafe {
            asm!(
                "adrp {offset}, :gottprel:__rimalloc_tls_v1",
                "ldr {offset}, [{offset}, :gottprel_lo12:__rimalloc_tls_v1]",
                "mrs {tp}, tpidr_el0",
                "add {tp}, {tp}, {offset}",
                "str {value}, [{tp}, #{slot}]",
                offset = out(reg) _,
                tp = out(reg) _,
                value = in(reg) value,
                slot = const SLOT * 8,
                options(nostack, preserves_flags),
            );
        }
    }

    /// The thread pointer.
    #[cfg(target_arch = "aarch64")]
    #[inline(always)]
    fn thread_id() -> ThreadId {
        let tid: usize;
        // SAFETY: reading the thread pointer register has no preconditions and
        // yields the aligned, non-null thread control block address.
        unsafe {
            asm!(
                "mrs {tid}, tpidr_el0",
                tid = out(reg) tid,
                options(nomem, nostack, preserves_flags),
            );
            ThreadId::new_unchecked(tid)
        }
    }

    #[cfg(target_arch = "riscv64")]
    #[inline(always)]
    fn get<const SLOT: usize>() -> *mut c_void {
        const {
            assert!(SLOT < ThreadSlot::COUNT, "ThreadSlot index out of range");
        }
        let value: *mut c_void;
        // SAFETY: the linker resolves the block's offset from the thread
        // pointer, `tp` is the thread pointer, and `SLOT` is within the block.
        unsafe {
            asm!(
                "la.tls.ie {offset}, __rimalloc_tls_v1",
                "add {offset}, {offset}, tp",
                "ld {value}, {slot}({offset})",
                offset = out(reg) _,
                value = lateout(reg) value,
                slot = const SLOT * 8,
                options(nostack, preserves_flags, readonly),
            );
        }
        value
    }

    #[cfg(target_arch = "riscv64")]
    #[inline(always)]
    fn set<const SLOT: usize>(value: *mut c_void) {
        const {
            assert!(SLOT < ThreadSlot::COUNT, "ThreadSlot index out of range");
        }
        // SAFETY: as in `get`; the block belongs to the calling thread.
        unsafe {
            asm!(
                "la.tls.ie {offset}, __rimalloc_tls_v1",
                "add {offset}, {offset}, tp",
                "sd {value}, {slot}({offset})",
                offset = out(reg) _,
                value = in(reg) value,
                slot = const SLOT * 8,
                options(nostack, preserves_flags),
            );
        }
    }

    /// The thread pointer.
    #[cfg(target_arch = "riscv64")]
    #[inline(always)]
    fn thread_id() -> ThreadId {
        let tid: usize;
        // SAFETY: reading the thread pointer register has no preconditions and
        // yields the aligned, non-null thread control block address.
        unsafe {
            asm!(
                "mv {tid}, tp",
                tid = out(reg) tid,
                options(nomem, nostack, preserves_flags),
            );
            ThreadId::new_unchecked(tid)
        }
    }
}
