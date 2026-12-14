/* Linker script for QEMU AArch64 `virt` machine (RAM at 0x4000_0000). */
ENTRY(_start)

SECTIONS {
    . = 0x40080000;

    .text : {
        KEEP(*(.text.boot))
        *(.text .text.*)
    }

    .rodata : ALIGN(4096) {
        *(.rodata .rodata.*)
    }

    .data : ALIGN(4096) {
        *(.data .data.*)
    }

    .bss (NOLOAD) : ALIGN(4096) {
        __bss_start = .;
        *(.bss .bss.*)
        *(COMMON)
        . = ALIGN(16);
        __bss_end = .;
    }

    .stack (NOLOAD) : ALIGN(16) {
        . += 0x20000; /* 128 KiB kernel stack */
        __stack_top = .;
    }

    /* 4 MiB static heap region aligned to 64 KiB for rimalloc::hooks::add_region */
    .heap (NOLOAD) : ALIGN(65536) {
        __heap_start = .;
        . += 0x400000;
        __heap_end = .;
    }

    /DISCARD/ : {
        *(.eh_frame*)
        *(.comment*)
    }
}
