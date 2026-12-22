//! Bare-metal AArch64 (`aarch64-unknown-none`) kernel test for `rimalloc` on
//! QEMU's `virt` machine.
//!
//! Boots at EL1 with zero OS, enables FP/SIMD and a minimal Stage-1 identity-
//! mapped MMU (Normal Inner-Shareable WB-WA RAM so ARMv8 exclusive atomics
//! `ldxr`/`stxr` are architecturally valid on real silicon), zeros `.bss`,
//! donates a 4 MiB RAM region to `rimalloc`, exercises `alloc::{Box, Vec,
//! String, BTreeMap}`, over-aligned and large-object allocations, and lock-free
//! `try_alloc_atomic` / `try_free_atomic`, then exits QEMU cleanly via ARM64
//! semihosting.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use core::alloc::{GlobalAlloc, Layout};
use core::arch::{asm, global_asm};
use core::panic::PanicInfo;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicUsize, Ordering};

use rimalloc_core::parts::{
    ContextTls, FixedRegion, ManualExit, SingleThreaded, SpinLock, ThreadContext,
    ThreadContextSource,
};
use rimalloc_core::{Allocator, LockWord, Pal, RawLock, Services, Stats};

static LOCK_ENTERS: AtomicUsize = AtomicUsize::new(0);
static LOCK_EXITS: AtomicUsize = AtomicUsize::new(0);

/// The shipped spin lock, counting acquisitions and releases so the test can
/// check that they balance and that the atomic entry points take none.
struct CountingLock;

// SAFETY: forwards to `SpinLock`; the counters are plain atomics.
unsafe impl RawLock for CountingLock {
    fn lock(word: &LockWord) {
        SpinLock::<ManualExit>::lock(word);
        LOCK_ENTERS.fetch_add(1, Ordering::Relaxed);
    }
    fn try_lock(word: &LockWord) -> bool {
        let locked = SpinLock::<ManualExit>::try_lock(word);
        if locked {
            LOCK_ENTERS.fetch_add(1, Ordering::Relaxed);
        }
        locked
    }
    unsafe fn unlock(word: &LockWord) {
        LOCK_EXITS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: forwarded from the caller, which holds `word`.
        unsafe { SpinLock::<ManualExit>::unlock(word) }
    }
}

struct VirtCtx;

// SAFETY: single-core bare-metal kernel with one static ThreadContext and no
// interrupting allocator calls.
unsafe impl ThreadContextSource for VirtCtx {
    fn current() -> NonNull<ThreadContext> {
        // SAFETY: single thread of execution, no re-entrant IRQ allocations.
        unsafe { SingleThreaded::thread_context() }
    }
}

struct VirtServices;

// SAFETY: `uart_write` and `semihosting_exit` never allocate or unwind.
unsafe impl Services for VirtServices {
    fn abort() -> ! {
        uart_writeln("FAIL: rimalloc aborted");
        semihosting_exit(1)
    }

    fn write_stderr(msg: &[u8]) {
        uart_write(b"[rimalloc] ");
        uart_write(msg);
    }
}

struct VirtPal;

// SAFETY: single-core bare-metal kernel with one static ThreadContext; the
// donated 4 MiB heap lives inside `[0x4000_0000, 0x4200_0000)`.
unsafe impl Pal for VirtPal {
    type Tls = ContextTls<VirtCtx>;
    type Memory = FixedRegion<0x4000_0000, 25, { 2 << 20 }>;
    type Lock = CountingLock;
    type Threads = ManualExit;
    type Services = VirtServices;
}

#[global_allocator]
static GLOBAL: Allocator<VirtPal> = Allocator::new();

/// QEMU `virt` PL011 UART0 base address.
const UART0_DR: *mut u8 = 0x0900_0000 as *mut u8;

fn uart_write(bytes: &[u8]) {
    for &b in bytes {
        // SAFETY: QEMU `virt` PL011 UART0 data register accepts raw byte writes.
        unsafe { UART0_DR.write_volatile(b) };
    }
}

fn uart_writeln(s: &str) {
    uart_write(s.as_bytes());
    uart_write(b"\n");
}

/// Exits QEMU using ARM64 semihosting `SYS_EXIT_EXTENDED` (0x20).
fn semihosting_exit(code: usize) -> ! {
    let params: [usize; 2] = [0x20026, code]; // ADP_Stopped_ApplicationExit
    // SAFETY: ARM64 semihosting trap handled by QEMU (`-semihosting-config`).
    unsafe {
        asm!(
            "hlt #0xf000",
            in("x0") 0x20usize,
            in("x1") params.as_ptr(),
            options(noreturn)
        );
    }
}

#[inline(always)]
fn read_sctlr_el1() -> usize {
    let sctlr: usize;
    // SAFETY: reading SCTLR_EL1 at EL1 is side-effect-free.
    unsafe { asm!("mrs {}, sctlr_el1", out(reg) sctlr, options(nomem, nostack, preserves_flags)) };
    sctlr
}

global_asm!(
    r#"
.section .text.boot, "ax"
.global _start
_start:
    // Enable FP/SIMD at EL1 (CPACR_EL1.FPEN = 0b11) for compiler vector ops.
    mov x0, #(3 << 20)
    msr cpacr_el1, x0
    isb

    // Enable Stage-1 EL1 identity-mapped MMU so RAM (0x4000_0000..0x8000_0000)
    // is Normal Inner-Shareable Write-Back Cacheable (required by ARMv8-A for
    // `ldxr`/`stxr` exclusive atomics on real silicon) and 0x0000_0000..0x4000_0000
    // (PL011 UART0) is Device-nGnRnE.
    // MAIR_EL1: Attr0 = 0x00 (Device-nGnRnE), Attr1 = 0xFF (Normal WB-WA).
    mov x0, #0xff00
    msr mair_el1, x0

    // TCR_EL1: T0SZ=25 (39-bit VA, L1 1 GiB blocks), 4 KiB granule (TG0=0),
    // IRGN0=WB-WA (1), ORGN0=WB-WA (1), SH0=Inner-Shareable (3), EPD1=1, IPS=40-bit (2).
    ldr x0, =0x0000000200803519
    msr tcr_el1, x0

    adrp x0, __boot_l1_table
    add x0, x0, :lo12:__boot_l1_table
    msr ttbr0_el1, x0
    tlbi vmalle1
    dsb ish
    isb

    mrs x0, sctlr_el1
    orr x0, x0, #(1 << 0)   // M: enable Stage-1 MMU
    orr x0, x0, #(1 << 2)   // C: enable data cache
    orr x0, x0, #(1 << 12)  // I: enable instruction cache
    orr x0, x0, #(1 << 1)   // A: fault on unaligned accesses (the target is strict-align)
    msr sctlr_el1, x0
    isb

    // Install an EL1 exception vector table (`VBAR_EL1`) so any unexpected
    // synchronous/alignment/MMU fault fails fast via semihosting exit(1)
    // instead of looping silently in QEMU.
    adrp x0, __exception_vectors
    add x0, x0, :lo12:__exception_vectors
    msr vbar_el1, x0
    isb

    // Set up kernel stack.
    ldr x0, =__stack_top
    mov sp, x0

    // Zero .bss.
    ldr x0, =__bss_start
    ldr x1, =__bss_end
1:
    cmp x0, x1
    b.hs 2f
    str xzr, [x0], #8
    b 1b
2:
    bl kmain
3:
    wfe
    b 3b

.balign 2048
__exception_vectors:
    .rept 16
    b __unhandled_el1_exception
    .balign 128
    .endr

__unhandled_el1_exception:
    bl el1_fault_abort
    b 3b

.section .rodata.boot_tables, "a"
.balign 4096
__boot_l1_table:
    // Entry 0: 0x0000_0000..0x3FFF_FFFF — 1 GiB Device-nGnRnE block (UXN|PXN|AF|Attr0|Block)
    .quad 0x0060000000000401
    // Entry 1: 0x4000_0000..0x7FFF_FFFF — 1 GiB Normal WB-WA Inner-Shareable block (AF|SH=3|Attr1|Block)
    .quad 0x0000000040000705
    .fill 510, 8, 0
"#
);

unsafe extern "C" {
    static mut __heap_start: u8;
    static mut __heap_end: u8;
}

#[unsafe(no_mangle)]
extern "C" fn el1_fault_abort() -> ! {
    uart_writeln("FAIL: unhandled EL1 exception");
    semihosting_exit(1)
}

#[unsafe(no_mangle)]
extern "C" fn kmain() -> ! {
    uart_writeln("rimalloc bare-metal aarch64 kernel starting...");

    // Verify Stage-1 MMU is active (Normal memory for exclusive atomics).
    assert_eq!(read_sctlr_el1() & 1, 1, "Stage-1 EL1 MMU must be enabled");

    // Pre-fill the 4 MiB static RAM region with non-zero poison (`0xA5`) before
    // donating it with `is_zero = false` so `alloc_zeroed` and
    // `try_alloc_zeroed_atomic` genuinely prove dirty-RAM zeroing rather than
    // relying on QEMU's zero-initialized guest RAM.
    let heap_start = core::ptr::addr_of_mut!(__heap_start);
    let heap_len = core::ptr::addr_of!(__heap_end) as usize - heap_start as usize;
    assert_eq!(heap_len, 4 << 20);
    unsafe { heap_start.write_bytes(0xA5, heap_len) };
    let donated = unsafe { GLOBAL.add_region(NonNull::new_unchecked(heap_start), heap_len, false) };
    assert!(donated, "failed to donate 4 MiB kernel heap");

    // 1. Box, Vec, String, and BTreeMap via #[global_allocator].
    let boxed = Box::new(0xDEAD_BEEF_CAFE_BABEu64);
    assert_eq!(*boxed, 0xDEAD_BEEF_CAFE_BABEu64);

    let mut vec = Vec::new();
    for i in 0u64..1024 {
        vec.push(i * i);
    }
    assert_eq!(vec.len(), 1024);
    assert_eq!(vec[1000], 1_000_000);

    let mut greeting = String::from("rimalloc");
    greeting.push_str(" on bare-metal aarch64");
    assert_eq!(greeting.as_str(), "rimalloc on bare-metal aarch64");

    let mut map = BTreeMap::new();
    for i in 0u32..128 {
        map.insert(i, i.wrapping_mul(37));
    }
    assert_eq!(map.get(&42), Some(&(42 * 37)));
    drop(map);
    drop(greeting);
    drop(vec);
    drop(boxed);

    // Growing a zeroed block zeroes a tail that starts and ends unaligned.
    for (old, new) in [(33, 101), (7, 41), (101, 205), (1001, 1500), (3001, 5003)] {
        let old_layout = Layout::from_size_align(old, 1).unwrap();
        let new_layout = Layout::from_size_align(new, 1).unwrap();
        let p = NonNull::new(unsafe { GLOBAL.alloc_zeroed(old_layout) }).unwrap();
        let grown = unsafe { GLOBAL.grow_zeroed(p, old_layout, new_layout) }
            .unwrap()
            .cast::<u8>();
        let bytes = unsafe { core::slice::from_raw_parts(grown.as_ptr(), new) };
        assert!(bytes.iter().all(|&b| b == 0), "grown tail not zeroed");
        unsafe { GLOBAL.dealloc(grown.as_ptr(), new_layout) };
    }

    // 2. Over-aligned allocations (64 B, 256 B, 4 KiB) and large object in (84.7 KiB, 512 KiB].
    for align in [64usize, 256, 4096] {
        let layout = Layout::from_size_align(align * 2, align).unwrap();
        let ptr = unsafe { GLOBAL.alloc_zeroed(layout) };
        assert!(!ptr.is_null(), "aligned alloc failed");
        assert_eq!(ptr as usize % align, 0, "misaligned block");
        let slice = unsafe { core::slice::from_raw_parts(ptr, layout.size()) };
        assert!(slice.iter().all(|&b| b == 0), "alloc_zeroed not zeroed");
        unsafe { GLOBAL.dealloc(ptr, layout) };
    }
    let large_layout = Layout::from_size_align(256 * 1024, 16).unwrap();
    let large_ptr = unsafe { GLOBAL.alloc_zeroed(large_layout) };
    assert!(
        !large_ptr.is_null(),
        "256 KiB alloc in 4 MiB bare-metal heap failed"
    );
    assert!(
        unsafe { core::slice::from_raw_parts(large_ptr, 256 * 1024) }
            .iter()
            .all(|&b| b == 0)
    );
    unsafe { GLOBAL.dealloc(large_ptr, large_layout) };

    // 3. Lock-free `try_alloc_atomic` / `try_alloc_zeroed_atomic` / `try_free_atomic`.
    let small = Layout::from_size_align(64, 16).unwrap();
    let anchor = unsafe { GLOBAL.alloc(small) };
    assert!(!anchor.is_null());
    let enters_before = LOCK_ENTERS.load(Ordering::Relaxed);
    assert!(
        enters_before > 0,
        "the allocator took no lock: the counter is dead"
    );

    let atomic_p = unsafe { GLOBAL.try_alloc_atomic(small) }.expect("try_alloc_atomic hit");
    assert_eq!(atomic_p.as_ptr() as usize % 16, 0);
    let atomic_z =
        unsafe { GLOBAL.try_alloc_zeroed_atomic(small) }.expect("try_alloc_zeroed_atomic hit");
    let zbytes = unsafe { core::slice::from_raw_parts(atomic_z.as_ptr(), 64) };
    assert!(zbytes.iter().all(|&b| b == 0));
    assert!(unsafe { GLOBAL.try_free_atomic(atomic_p) });
    assert!(unsafe { GLOBAL.try_free_atomic(atomic_z) });
    // Final live block on the page fails closed so retirement stays off the atomic path.
    assert!(!unsafe { GLOBAL.try_free_atomic(NonNull::new_unchecked(anchor)) });
    assert_eq!(
        LOCK_ENTERS.load(Ordering::Relaxed),
        enters_before,
        "the atomic entry points must take zero locks"
    );
    unsafe { GLOBAL.dealloc(anchor, small) };

    // 4. `Stats::capture::<VirtPal>()` reports the donated arena and active thread.
    let snap = Stats::capture::<VirtPal>();
    assert!(snap.reserved_bytes > 0);
    assert!(snap.committed_bytes >= snap.reserved_bytes);
    assert!(snap.arena_count >= 1);
    assert!(snap.pages_active >= 1);
    assert!(snap.active_threads >= 1);

    // Every lock taken was released.
    assert_eq!(
        LOCK_ENTERS.load(Ordering::Relaxed),
        LOCK_EXITS.load(Ordering::Relaxed)
    );

    uart_writeln("OK: rimalloc bare-metal aarch64 kernel test passed");
    semihosting_exit(0)
}

struct UartWriter;

impl core::fmt::Write for UartWriter {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        uart_write(s.as_bytes());
        Ok(())
    }
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    use core::fmt::Write as _;
    let _ = writeln!(UartWriter, "PANIC: {info}");
    semihosting_exit(1)
}
