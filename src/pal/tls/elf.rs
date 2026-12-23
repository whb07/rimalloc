//! ELF thread-local storage, defined and accessed in assembly.
//!
//! Stable Rust has no `#[thread_local]`, so this module writes what that
//! attribute produces: one object in the thread-local data section, read and
//! written relative to the thread pointer with the initial-exec model. Nothing
//! here allocates or calls into the C library, on any thread, at any time.

use core::arch::{asm, global_asm};
use core::num::NonZeroUsize;

use rimalloc_core::{HostHooks, ThreadSlot};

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
    theap_empty = sym rimalloc_core::__raw::init::THEAP_EMPTY,
    thread_locals_empty = sym rimalloc_core::__raw::thread_local::THREAD_LOCALS_EMPTY,
);

pub(crate) struct Tls;

pub(crate) const HOOKS: HostHooks = HostHooks::NONE;

// SAFETY: initial-exec ELF TLS moves raw words without allocating, locking,
// or unwinding; the thread pointer is unique per live thread and pointer-aligned.
unsafe impl rimalloc_core::Tls for Tls {
    const INIT_AS_NULL: bool = false;

    #[inline(always)]
    fn get<const SLOT: usize>() -> *mut u8 {
        const {
            assert!(SLOT < ThreadSlot::COUNT, "ThreadSlot index out of range");
        }
        let value: *mut u8;
        // SAFETY: the linker resolves the block's offset from the thread
        // pointer, the architecture's thread pointer register addresses the
        // calling thread's TLS block, and `SLOT` is within the block.
        unsafe {
            #[cfg(target_arch = "x86_64")]
            asm!(
                "mov {offset}, qword ptr [rip + __rimalloc_tls_v1@GOTTPOFF]",
                "mov {value}, qword ptr fs:[{offset} + {slot}]",
                offset = out(reg) _,
                value = lateout(reg) value,
                slot = const SLOT * 8,
                options(nostack, preserves_flags, readonly),
            );
            // Slot 0 (the thread heap, read by every `malloc`) needs no add:
            // one register-offset load, as C's initial-exec access.
            #[cfg(target_arch = "aarch64")]
            if SLOT == 0 {
                asm!(
                    "adrp {offset}, :gottprel:__rimalloc_tls_v1",
                    "ldr {offset}, [{offset}, :gottprel_lo12:__rimalloc_tls_v1]",
                    "mrs {tp}, tpidr_el0",
                    "ldr {value}, [{tp}, {offset}]",
                    offset = out(reg) _,
                    tp = out(reg) _,
                    value = lateout(reg) value,
                    options(nostack, preserves_flags, readonly),
                );
            } else {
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
            #[cfg(target_arch = "riscv64")]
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

    #[inline(always)]
    fn set<const SLOT: usize>(value: *mut u8) {
        const {
            assert!(SLOT < ThreadSlot::COUNT, "ThreadSlot index out of range");
        }
        // SAFETY: as in `get`; the block belongs to the calling thread.
        unsafe {
            #[cfg(target_arch = "x86_64")]
            asm!(
                "mov {offset}, qword ptr [rip + __rimalloc_tls_v1@GOTTPOFF]",
                "mov qword ptr fs:[{offset} + {slot}], {value}",
                offset = out(reg) _,
                value = in(reg) value,
                slot = const SLOT * 8,
                options(nostack, preserves_flags),
            );
            #[cfg(target_arch = "aarch64")]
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
            #[cfg(target_arch = "riscv64")]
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

    /// The thread pointer (on x86-64 psABI, the TCB's own address at `fs:0`).
    #[inline(always)]
    fn thread_id() -> NonZeroUsize {
        let tid: usize;
        // SAFETY: reading the thread pointer yields the aligned, non-null
        // thread control block address for the calling thread.
        unsafe {
            #[cfg(target_arch = "x86_64")]
            asm!(
                "mov {tid}, qword ptr fs:[0]",
                tid = out(reg) tid,
                options(nostack, preserves_flags, readonly),
            );
            #[cfg(target_arch = "aarch64")]
            asm!(
                "mrs {tid}, tpidr_el0",
                tid = out(reg) tid,
                options(nomem, nostack, preserves_flags),
            );
            #[cfg(target_arch = "riscv64")]
            asm!(
                "mv {tid}, tp",
                tid = out(reg) tid,
                options(nomem, nostack, preserves_flags),
            );
            NonZeroUsize::new_unchecked(tid)
        }
    }
}
