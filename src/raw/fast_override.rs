//! Entry stubs of the fast C override build (`mi_c_malloc_fast`: the Linux
//! x86-64 release `interpose` artifact). They are hand-written so no Rust
//! prologue runs before the allocator reaches the thread heap.

use core::ffi::c_void;
use core::mem::offset_of;

// The fast x86-64 assembly entry stubs in `src/raw/macros.rs` operate directly
// on unencoded freelists and hardcoded struct offsets. Fail at compile time if
// any configuration or layout assumption drifts.
const _: () = {
    use crate::internal::MI_DEBUG;
    use crate::types::{
        MI_ENCODE_FREELIST, MI_PADDING, MI_STAT, mi_page_t, mi_theap_t,
    };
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
    // Global, so that other codegen units of the crate can call it.
    ".globl _mi_padding_shrink",
    ".hidden _mi_padding_shrink",
    ".type _mi_padding_shrink,@function",
    "_mi_padding_shrink:",
    "ret",
    ".size _mi_padding_shrink, .-_mi_padding_shrink",
);

core::arch::global_asm!(
    ".globl mi_free_size",
    ".type mi_free_size,@function",
    ".p2align 4",
    "mi_free_size:",
    "endbr64",
    "jmp mi_free",
    ".size mi_free_size, .-mi_free_size",
    ".globl mi_free_size_aligned",
    ".type mi_free_size_aligned,@function",
    ".p2align 4",
    "mi_free_size_aligned:",
    "endbr64",
    "jmp mi_free_size",
    ".size mi_free_size_aligned, .-mi_free_size_aligned",
    ".globl mi_free_aligned",
    ".type mi_free_aligned,@function",
    ".p2align 4",
    "mi_free_aligned:",
    "endbr64",
    "jmp mi_free",
    ".size mi_free_aligned, .-mi_free_aligned",
);

/// # Safety
/// `alignment` must be valid for aligned allocation. Returned memory must be released through this
/// allocator.
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_malloc_aligned(_size: usize, _alignment: usize) -> *mut c_void {
    core::arch::naked_asm!(
        "endbr64",
        "mov rax, qword ptr [rip + __rimalloc_tls_v1@GOTTPOFF]",
        "mov rdx, rsi",
        "mov rsi, rdi",
        "mov rdi, qword ptr fs:[rax]",
        "jmp {target}",
        target = sym crate::allocator::aligned::mi_theap_malloc_aligned,
    );
}

