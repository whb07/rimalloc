//! Static tracepoints for rare events, so that `bpftrace`, `perf`, SystemTap or `gdb` can follow a
//! running program from outside: `benchmarks/trace.bt` is an example.
//!
//! A probe is one `nop` and a note in the file that says where it is and which registers hold its
//! arguments, in the format of SystemTap's `<sys/sdt.h>`. A tracer replaces the `nop` while it is
//! attached. That costs about a microsecond for each event, far more than most allocations, so the
//! fast paths have no probes.
//!
//! The names and arguments are what scripts rely on: add to them rather than change them.

#[cfg(all(rimalloc_inspect, target_arch = "x86_64"))]
macro_rules! register {
    ($arg:ident) => {
        concat!("8@%{", stringify!($arg), "}")
    };
}
#[cfg(all(rimalloc_inspect, target_arch = "aarch64"))]
macro_rules! register {
    ($arg:ident) => {
        concat!("8@{", stringify!($arg), "}")
    };
}

macro_rules! probes {
    ($($(#[$doc:meta])* $name:ident($first:ident $(, $arg:ident)*);)*) => {$(
        $(#[$doc])*
        #[inline(always)]
        // Tracers find out from `_.stapsdt.base` whether a file was moved after it was linked. C code
        // defines it as well, so it must have this name. `R` keeps it: nothing in memory refers to it.
        #[allow(named_asm_labels)]
        pub(crate) fn $name($first: usize $(, $arg: usize)*) {
            // SAFETY: the only instruction is a `nop`, and the rest goes to sections of its own.
            #[cfg(all(
                rimalloc_inspect,
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))]
            unsafe {
                core::arch::asm!(
                    "990: nop",
                    ".pushsection .note.stapsdt, \"\", %note",
                    ".balign 4",
                    ".4byte 992f - 991f, 994f - 993f, 3",
                    "991: .asciz \"stapsdt\"",
                    "992: .balign 4",
                    "993: .8byte 990b, _.stapsdt.base, 0",
                    ".asciz \"rimalloc\"",
                    concat!(".asciz \"", stringify!($name), "\""),
                    concat!(".ascii \"", register!($first), "\""),
                    $(concat!(".ascii \" ", register!($arg), "\""),)*
                    ".byte 0",
                    "994: .balign 4",
                    ".popsection",
                    ".ifndef _.stapsdt.base",
                    ".pushsection .stapsdt.base, \"aGR\", %progbits, .stapsdt.base, comdat",
                    ".weak _.stapsdt.base",
                    ".hidden _.stapsdt.base",
                    "_.stapsdt.base: .space 1",
                    ".size _.stapsdt.base, 1",
                    ".popsection",
                    ".endif",
                    $first = in(reg) $first,
                    $($arg = in(reg) $arg,)*
                    options(nomem, nostack, preserves_flags),
                );
            }
            #[cfg(not(all(
                rimalloc_inspect,
                any(target_arch = "x86_64", target_arch = "aarch64")
            )))]
            let _ = ($first $(, $arg)*);
        }
    )*};
}

probes! {
    /// A thread got a new page of `bytes`, for blocks of `block_size`. `start` is its first block.
    page_new(start, block_size, bytes);
    /// A page is empty and goes back to its arena or the system.
    page_free(start, block_size);
    /// A page has no owner any more: it is full, or its thread ended. `used` of the `reserved` blocks
    /// that fit in it are in use.
    page_abandon(start, block_size, used, reserved);
    /// A thread takes over an abandoned page: because it needs one (`on_free` is 0), or because it
    /// freed a block in it (1).
    page_reclaim(start, block_size, used, on_free);
    /// A new arena can be used.
    arena_new(start, bytes);
    /// Free memory goes back to the system, between these two, in the thread that hits them.
    purge_begin(start, bytes);
    purge_end(start, bytes);
    /// The program uses enough memory for huge pages: they are requested, and what is in use is
    /// converted, between these two, in the thread that hits them.
    huge_pages_begin(arenas);
    huge_pages_end(arenas);
    /// The allocator reports an error: 0 is memory corruption or a double free, 1 a wrong argument,
    /// 2 a size that is too large, 3 no memory, and 4 something that it can work around.
    error(kind);
}
