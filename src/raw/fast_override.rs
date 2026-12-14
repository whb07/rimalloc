//! Entry stubs of the fast C override build (`mi_c_malloc_fast`: the Linux
//! x86-64 release `interpose` artifact). They are hand-written so no Rust
//! prologue runs before the allocator reaches the thread heap.

use core::mem::offset_of;

// The fast x86-64 assembly entry stubs in `src/raw/macros.rs` operate directly
// on unencoded freelists and hardcoded struct offsets. Fail at compile time if
// any configuration or layout assumption drifts.
const _: () = {
    use crate::internal::MI_DEBUG;
    use crate::types::{MI_ENCODE_FREELIST, MI_PADDING, MI_STAT, mi_page_t, mi_theap_t};
    assert!(MI_DEBUG == 0, "mi_c_malloc_fast requires MI_DEBUG == 0");
    assert!(
        MI_ENCODE_FREELIST == 0,
        "mi_c_malloc_fast requires unencoded freelists"
    );
    assert!(MI_PADDING == 0, "mi_c_malloc_fast requires MI_PADDING == 0");
    assert!(MI_STAT == 0, "mi_c_malloc_fast requires MI_STAT == 0");
    assert!(offset_of!(mi_theap_t, pages_free_direct) == 0x110);
    assert!(offset_of!(mi_page_t, xthread_id) == 0x0);
    assert!(offset_of!(mi_page_t, free) == 0x8);
    assert!(offset_of!(mi_page_t, used) == 0x10);
    assert!(offset_of!(mi_page_t, retire_expire) == 0x16);
    assert!(offset_of!(mi_page_t, free_is_zero) == 0x17);
    assert!(offset_of!(mi_page_t, xthread_free) == 0x20);
    assert!(offset_of!(mi_page_t, block_size) == 0x28);
};

core::arch::global_asm!(
    // Global + hidden so other codegen units of the crate can call it without
    // exporting a symbol from the linked library.
    ".globl __rimalloc_padding_shrink",
    ".hidden __rimalloc_padding_shrink",
    ".type __rimalloc_padding_shrink,@function",
    "__rimalloc_padding_shrink:",
    "ret",
    ".size __rimalloc_padding_shrink, .-__rimalloc_padding_shrink",
);
