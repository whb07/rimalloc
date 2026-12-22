//! Unix libc allocator override exports and Linux x86-64 fast-path assembly
//! stubs.
//!
//! `build.rs` sets `rimalloc_export_libc_aliases` and `rimalloc_c_malloc_fast` based on
//! target and Cargo features. macOS interposition in `macos_interpose.c` calls
//! the libmalloc originals, so it exports none of these symbols.

// Keep the fast override entrypoints on the validated cache-line layout. The
// sized-delete stubs below remove an extra Rust call frame; this pad avoids
// regressing Redis while preserving the larson win from the stubs. Anchor the
// block to a cache line so unrelated code-size changes cannot shift `free` and
// `malloc` off that layout (`free` at line offset 32, `malloc` at offset 0).
#[cfg(rimalloc_c_malloc_fast)]
mod c_fast_aliases {
    use crate::pal::ActivePal as P;
    use core::ffi::c_void;

    // The fast x86-64 assembly entry stubs below and in `src/raw/cxx.rs`
    // operate directly on unencoded freelists and hardcoded struct offsets.
    // Fail at compile time if any configuration or layout assumption drifts.
    const _: () = {
        use rimalloc_core::__raw::config::{ENCODE_FREELIST, PADDING_ENABLED, STATS_ENABLED};
        use rimalloc_core::__raw::internal::{DEBUG_MODE, GUARDED_MODE, TRACK_ENABLED};
        use rimalloc_core::__raw::page::offsets as page;
        use rimalloc_core::__raw::thread_heap::ThreadHeap;
        assert!(!DEBUG_MODE, "rimalloc_c_malloc_fast requires !DEBUG_MODE");
        assert!(
            !ENCODE_FREELIST,
            "rimalloc_c_malloc_fast requires unencoded freelists"
        );
        assert!(
            !PADDING_ENABLED,
            "rimalloc_c_malloc_fast requires !PADDING_ENABLED"
        );
        assert!(
            !STATS_ENABLED,
            "rimalloc_c_malloc_fast requires !STATS_ENABLED"
        );
        // `build.rs` decides on this crate's features, but these are the
        // core's: Cargo unifies features, so another package can turn them on
        // there. The stubs skip guarded sampling and tracking calls.
        assert!(
            !GUARDED_MODE,
            "rimalloc_c_malloc_fast requires rimalloc-core without `guarded`"
        );
        assert!(
            !TRACK_ENABLED,
            "rimalloc_c_malloc_fast requires rimalloc-core without `track-*`"
        );
        assert!(ThreadHeap::PAGES_FREE_DIRECT_OFFSET == 0xf8);
        assert!(page::XTHREAD_ID == 0x0);
        assert!(page::FREE == 0x8);
        assert!(page::USED == 0x10);
        assert!(page::RETIRE_EXPIRE == 0x16);
        assert!(page::FREE_IS_ZERO == 0x17);
        assert!(page::XTHREAD_FREE == 0x20);
        assert!(page::BLOCK_SIZE == 0x28);
        // `sub/add word ptr [page + 0x10]`: `used` is two bytes wide.
        assert!(page::CAPACITY == 0x12);
    };

    // Values the assembly (here and in `_Znwm`) spells as literals.
    const _: () = {
        use core::mem::size_of;
        use rimalloc_core::__raw::arena::ARENA_SLICE_SHIFT;
        use rimalloc_core::__raw::block::{Block, ThreadFreeWord};
        use rimalloc_core::__raw::config::{INTPTR_SIZE, PAGE_FLAG_MASK, SMALL_SIZE_MAX};
        use rimalloc_core::__raw::page_map::{PAGE_MAP_SUB_SHIFT, SubmapSlot, TopSlot};
        // Page-map lookup in `free`: `shr 29`, `shr 16`, `and 0x1fff`, and
        // 8-byte top-level and submap entries.
        assert!(ARENA_SLICE_SHIFT == 16);
        assert!(PAGE_MAP_SUB_SHIFT + ARENA_SLICE_SHIFT == 29);
        assert!((1usize << PAGE_MAP_SUB_SHIFT) - 1 == 0x1fff);
        assert!(size_of::<TopSlot>() == 8 && size_of::<SubmapSlot>() == 8);
        // `cmp rsi, 1024` and `shr rax, 3`, the word index into `pages_free_direct`.
        assert!(SMALL_SIZE_MAX == 1024);
        assert!(INTPTR_SIZE == 8);
        // `cmp rdx, 3` / `test dl, 3`: the page-flag bits of the thread-id word.
        assert!(PAGE_FLAG_MASK == 3);
        // `or rcx, 1` / `and r8, -2` / `test al, 1`: the thread-free owner bit.
        assert!(ThreadFreeWord::OWNED_BIT == 1);
        // `mov qword ptr [rsi], rax`: a free block's link is its first word.
        assert!(Block::NEXT_OFFSET == 0);
    };

    #[cold]
    #[inline(never)]
    extern "C" fn calloc_overflow_slow() -> *mut c_void {
        rimalloc_core::__raw::options::error_message::<P>(
            rimalloc_core::__raw::scalar::DiagnosticError::Overflow,
            format_args!("calloc allocation request overflow\n"),
        );
        crate::pal::set_errno(crate::pal::ENOMEM);
        core::ptr::null_mut()
    }

    #[cold]
    #[inline(never)]
    unsafe extern "C" fn page_retire_c(page: *mut rimalloc_core::__raw::page::Page) {
        unsafe { rimalloc_core::__raw::page::retire_page::<P>(page) };
    }

    #[cold]
    #[inline(never)]
    unsafe extern "C" fn try_collect_remote_free_list_c(
        page: *mut rimalloc_core::__raw::page::Page,
        mt_free: *mut rimalloc_core::__raw::block::Block,
    ) {
        unsafe { rimalloc_core::__raw::free::try_collect_remote_free_list::<P>(page, mt_free) };
    }

    #[cold]
    #[inline(never)]
    unsafe extern "C" fn free_generic_local_c(
        page: *mut rimalloc_core::__raw::page::Page,
        p: *mut c_void,
    ) {
        unsafe { rimalloc_core::__raw::free::free_generic_local::<P>(page, p) };
    }

    #[cold]
    #[inline(never)]
    unsafe extern "C" fn free_generic_remote_c(
        page: *mut rimalloc_core::__raw::page::Page,
        p: *mut c_void,
    ) {
        unsafe { rimalloc_core::__raw::free::free_generic_remote::<P>(page, p) };
    }

    /// The assembly's allocation miss target. It inlines the generic path's
    /// body rather than calling `malloc_generic`, so a miss costs no extra
    /// call layer even though `errno` must be set after it here.
    #[inline(never)]
    unsafe extern "C" fn malloc_generic_c_slow(
        theap: *mut rimalloc_core::__raw::thread_heap::ThreadHeap,
        size: usize,
        zero: bool,
    ) -> *mut c_void {
        match unsafe {
            rimalloc_core::__raw::page::malloc_generic_entry::<P>(
                rimalloc_core::__raw::thread_heap::ThreadHeapPtr::new(theap),
                size,
                zero,
            )
        } {
            Some(block) => block.as_c_void(),
            None => crate::raw::errno_alloc::oom_null(),
        }
    }

    core::arch::global_asm!(
        ".p2align 6",
        ".fill 0x20,1,0x90",
        ".globl free",
        ".type free,@function",
        ".p2align 4",
        "free:",
        "endbr64",
        // No null test: the page map finds no page for null (`EMPTY_TOP`
        // before initialization), and the page test below returns.
        "mov rax, qword ptr [rip + {page_map}]",
        "mov rdx, rdi",
        "mov rsi, rdi",
        "shr rdx, 29",
        "mov rdx, qword ptr [rax + rdx*8]",
        "mov rax, rdi",
        "shr rax, 16",
        "and eax, 0x1fff",
        "mov rdi, qword ptr [rdx + rax*8]",
        "test rdi, rdi",
        "je 3f",
        "mov rax, qword ptr fs:[0]",
        "mov rdx, qword ptr [rdi]",
        "cmp rdx, rax",
        "jne 2f",
        "mov rax, qword ptr [rdi + 0x8]",
        "mov qword ptr [rsi], rax",
        "mov qword ptr [rdi + 0x8], rsi",
        "mov byte ptr [rdi + 0x17], 0",
        "sub word ptr [rdi + 0x10], 1",
        "je 7f",
        "3:",
        "ret",
        "7:",
        "cmp byte ptr [rdi + 0x16], 0",
        "jne 3b",
        "jmp {retire}",
        "2:",
        "xor rdx, rax",
        "cmp rdx, 3",
        "jbe 5f",
        "test dl, 3",
        "jne 6f",
        "mov rcx, rsi",
        "mov rax, qword ptr [rdi + 0x20]",
        "lea rdx, [rdi + 0x20]",
        "or rcx, 1",
        "4:",
        "mov r8, rax",
        "and r8, -2",
        "mov qword ptr [rsi], r8",
        "lock cmpxchg qword ptr [rdx], rcx",
        "jne 4b",
        "test al, 1",
        "jne 3b",
        "jmp {collect_mt}",
        "5:",
        "jmp {generic_local}",
        "6:",
        "jmp {generic_mt}",
        ".size free, .-free",
        ".globl _ZdlPv",
        ".type _ZdlPv,@function",
        ".set _ZdlPv, free",
        ".globl _ZdaPv",
        ".type _ZdaPv,@function",
        ".set _ZdaPv, free",
        ".globl __libc_free",
        ".type __libc_free,@function",
        ".set __libc_free, free",
        // Sized delete ignores the size in release builds; aliasing directly to
        // `free` avoids an extra jump on every C++ sized or aligned delete.
        ".globl _ZdlPvm",
        ".type _ZdlPvm,@function",
        ".set _ZdlPvm, free",
        ".globl _ZdaPvm",
        ".type _ZdaPvm,@function",
        ".set _ZdaPvm, free",
        ".globl _ZdlPvmSt11align_val_t",
        ".type _ZdlPvmSt11align_val_t,@function",
        ".set _ZdlPvmSt11align_val_t, free",
        ".globl _ZdaPvmSt11align_val_t",
        ".type _ZdaPvmSt11align_val_t,@function",
        ".set _ZdaPvmSt11align_val_t, free",
        // 5 bytes more than before the null test went, so `malloc` and all
        // after it keep their addresses.
        ".fill 0x525,1,0x90",
        ".p2align 6",
        ".globl malloc",
        ".type malloc,@function",
        ".p2align 4",
        "malloc:",
        "endbr64",
        "mov rax, qword ptr [rip + __rimalloc_tls_v1@GOTTPOFF]",
        "mov rsi, rdi",
        "mov rdi, qword ptr fs:[rax]",
        "cmp rsi, 1024",
        "ja .Lrimalloc_malloc_slow",
        "lea rax, [rsi + 7]",
        "shr rax, 3",
        "mov rdx, qword ptr [rdi + rax*8 + 0xf8]",
        "mov rax, qword ptr [rdx + 0x8]",
        "test rax, rax",
        "je .Lrimalloc_malloc_slow",
        "mov rcx, qword ptr [rax]",
        "add word ptr [rdx + 0x10], 1",
        "mov qword ptr [rdx + 0x8], rcx",
        "mov qword ptr [rax], 0",
        "ret",
        ".Lrimalloc_malloc_slow:",
        "xor ecx, ecx",
        "xor edx, edx",
        "jmp {malloc_generic}",
        ".size malloc, .-malloc",
        ".globl __libc_malloc",
        ".type __libc_malloc,@function",
        ".set __libc_malloc, malloc",
        ".globl calloc",
        ".type calloc,@function",
        ".p2align 4",
        "calloc:",
        "endbr64",
        "mov rdx, qword ptr [rip + __rimalloc_tls_v1@GOTTPOFF]",
        "mov rax, rdi",
        "mov rdi, qword ptr fs:[rdx]",
        "cmp rax, 1",
        "je .Lrimalloc_calloc_total",
        "mul rsi",
        "mov rsi, rax",
        "jo .Lrimalloc_calloc_overflow",
        ".Lrimalloc_calloc_total:",
        "cmp rsi, 1024",
        "ja .Lrimalloc_calloc_slow",
        "lea rax, [rsi + 7]",
        "shr rax, 3",
        "mov rax, qword ptr [rdi + rax*8 + 0xf8]",
        "mov r8, qword ptr [rax + 0x8]",
        "test r8, r8",
        "je .Lrimalloc_calloc_slow",
        "mov rdx, qword ptr [r8]",
        "add word ptr [rax + 0x10], 1",
        "cmp byte ptr [rax + 0x17], 0",
        "mov rsi, qword ptr [rax + 0x28]",
        "mov qword ptr [rax + 0x8], rdx",
        "je .Lrimalloc_calloc_zero",
        "mov qword ptr [r8], 0",
        "mov rax, r8",
        "ret",
        ".Lrimalloc_calloc_slow:",
        "xor ecx, ecx",
        "mov edx, 1",
        "jmp {malloc_generic}",
        ".Lrimalloc_calloc_overflow:",
        "jmp {calloc_overflow}",
        ".Lrimalloc_calloc_zero:",
        "mov rdi, r8",
        // The core's zero-fill kernel, by its hidden entry symbol: a `sym`
        // path would need the kernel exported from `rimalloc-core`, which
        // sends every Rust call to it through the GOT.
        "jmp __rimalloc_memzero",
        ".size calloc, .-calloc",
        ".globl __libc_calloc",
        ".type __libc_calloc,@function",
        ".set __libc_calloc, calloc",
        page_map = sym rimalloc_core::__raw::page_map::PAGE_MAP,
        retire = sym page_retire_c,
        collect_mt = sym try_collect_remote_free_list_c,
        generic_local = sym free_generic_local_c,
        generic_mt = sym free_generic_remote_c,
        malloc_generic = sym malloc_generic_c_slow,
        calloc_overflow = sym calloc_overflow_slow,
    );
}

#[cfg(all(
    target_family = "unix",
    not(miri),
    any(all(test, not(rimalloc_c_malloc_fast)), rimalloc_export_libc_aliases)
))]
mod unix_alloc {
    use core::ffi::c_void;

    #[cfg(not(rimalloc_no_bootstrap))]
    use crate::raw::bootstrap;
    #[cfg(not(rimalloc_no_bootstrap))]
    use crate::raw::errno_alloc::oom_null;
    use crate::raw::errno_alloc::{alloc_malloc_errno, finish_alloc};

    #[cfg(not(rimalloc_no_bootstrap))]
    #[cold]
    #[inline(never)]
    pub(super) fn bootstrap_alloc_cold(
        state: rimalloc_core::__raw::init::InterposedAlloc,
        alloc: impl FnOnce() -> *mut c_void,
    ) -> Option<*mut c_void> {
        let p = alloc();
        if !p.is_null() {
            Some(p)
        } else if state == rimalloc_core::__raw::init::InterposedAlloc::BeforeAttach {
            // The bootstrap table is full, which the loader's own few
            // allocations never do: the allocator can initialize by now.
            None
        } else {
            Some(oom_null())
        }
    }

    /// `malloc` while the main allocator cannot serve it: from the bootstrap
    /// allocator, or from the main allocator once the bootstrap table is full.
    ///
    /// A tail call, so the export it is reached from saves no registers: a
    /// call the export continued after would give its fast path a frame.
    #[cfg(not(rimalloc_no_bootstrap))]
    #[cold]
    #[inline(never)]
    unsafe fn unix_malloc_bootstrap(
        state: rimalloc_core::__raw::init::InterposedAlloc,
        size: usize,
    ) -> *mut c_void {
        match bootstrap_alloc_cold(state, || unsafe { bootstrap::malloc(size) }) {
            Some(p) => p,
            None => alloc_malloc_errno(size),
        }
    }

    // `always`: each export (`malloc`, `__libc_malloc`) should carry the fast
    // path itself. Left to `#[inline]`, the extra caller in `realloc` keeps this
    // out of line and every export becomes a jump to it.
    #[inline(always)]
    pub(super) unsafe fn unix_malloc(size: usize) -> *mut c_void {
        #[cfg(not(rimalloc_no_bootstrap))]
        {
            use rimalloc_core::__raw::init::{InterposedAlloc, interposed_alloc};
            let state = interposed_alloc();
            if state != InterposedAlloc::Allocator {
                return unsafe { unix_malloc_bootstrap(state, size) };
            }
        }
        alloc_malloc_errno(size)
    }

    #[inline]
    pub(super) unsafe fn unix_realloc(p: *mut c_void, newsize: usize) -> *mut c_void {
        unsafe {
            if p.is_null() {
                return unix_malloc(newsize);
            }
            #[cfg(not(rimalloc_no_bootstrap))]
            if let Some(oldsize) = bootstrap::usable_size(p) {
                let newp = unix_malloc(newsize);
                if !newp.is_null() {
                    core::ptr::copy_nonoverlapping(
                        p.cast::<u8>(),
                        newp.cast::<u8>(),
                        core::cmp::min(oldsize, newsize),
                    );
                    let _ = bootstrap::free(p);
                }
                return newp;
            }
            let newp = rimalloc_core::__raw::alloc::realloc_with_usable::<crate::pal::ActivePal>(
                p,
                newsize,
                rimalloc_core::__raw::layout::Zeroed::No,
                rimalloc_core::__raw::layout::ShrinkPolicy::MayShrink,
            )
            .map_or(
                core::ptr::null_mut(),
                rimalloc_core::__raw::layout::ReallocOutcome::as_c_void,
            );
            finish_alloc(newp)
        }
    }

    // Not `always`: `free`, `cfree` and `__libc_free` share one copy. Inlined
    // into each, the copies cost alloc-testN about 4% on aarch64 for the one
    // branch they save.
    #[inline]
    pub(super) unsafe fn unix_free(p: *mut c_void) {
        // Null needs no test: see `route_free_inline`.
        unsafe {
            #[cfg(not(rimalloc_no_bootstrap))]
            if bootstrap::any_live() {
                return unix_free_bootstrap(p);
            }
            rimalloc_core::__raw::free::route_free_inline::<crate::pal::ActivePal>(p);
        }
    }

    /// `free` while some bootstrap block is live. A tail call, as for
    /// [`unix_malloc_bootstrap`].
    ///
    /// The page map is asked first: a block it knows is the allocator's, and
    /// bootstrap blocks are mappings of their own. A process that keeps a
    /// bootstrap block for good then pays a page-map lookup per `free`, not a
    /// scan of the bootstrap table.
    #[cfg(not(rimalloc_no_bootstrap))]
    #[cold]
    #[inline(never)]
    unsafe fn unix_free_bootstrap(p: *mut c_void) {
        unsafe {
            if rimalloc_core::__raw::page_map::lookup_registered::<crate::pal::ActivePal, _>(p)
                .is_none()
                && bootstrap::free(p)
            {
                return;
            }
            rimalloc_core::__raw::free::free::<crate::pal::ActivePal>(p);
        }
    }

    #[inline]
    pub(super) unsafe fn unix_reallocf(p: *mut c_void, newsize: usize) -> *mut c_void {
        unsafe {
            let newp = unix_realloc(p, newsize);
            if newp.is_null() && !p.is_null() {
                unix_free(p);
            }
            newp
        }
    }
}

#[cfg(all(not(miri), rimalloc_export_libc_aliases))]
mod libc_aliases {
    use core::ffi::{c_int, c_void};

    use super::unix_alloc::{unix_free, unix_realloc, unix_reallocf};

    #[cfg(not(rimalloc_c_malloc_fast))]
    mod non_fast {
        use core::ffi::c_void;

        #[cfg(not(rimalloc_no_bootstrap))]
        use crate::raw::bootstrap;

        #[cfg(not(rimalloc_no_bootstrap))]
        use super::super::unix_alloc::bootstrap_alloc_cold;
        use super::super::unix_alloc::{unix_free, unix_malloc};

        /// `calloc` while the main allocator cannot serve it; see
        /// `unix_malloc_bootstrap`.
        #[cfg(not(rimalloc_no_bootstrap))]
        #[cold]
        #[inline(never)]
        unsafe fn unix_calloc_bootstrap(
            state: rimalloc_core::__raw::init::InterposedAlloc,
            count: usize,
            size: usize,
        ) -> *mut c_void {
            match bootstrap_alloc_cold(state, || unsafe { bootstrap::calloc(count, size) }) {
                Some(p) => p,
                None => crate::raw::errno_alloc::alloc_calloc_errno(count, size),
            }
        }

        // `always`, as for `unix_malloc`.
        #[inline(always)]
        pub(super) unsafe fn unix_calloc(count: usize, size: usize) -> *mut c_void {
            #[cfg(not(rimalloc_no_bootstrap))]
            {
                use rimalloc_core::__raw::init::{InterposedAlloc, interposed_alloc};
                let state = interposed_alloc();
                if state != InterposedAlloc::Allocator {
                    return unsafe { unix_calloc_bootstrap(state, count, size) };
                }
            }
            crate::raw::errno_alloc::alloc_calloc_errno(count, size)
        }

        /// # Safety
        /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
        #[unsafe(export_name = "malloc")]
        pub unsafe extern "C" fn unix_malloc_export(size: usize) -> *mut c_void {
            unsafe { unix_malloc(size) }
        }

        /// # Safety
        /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
        #[unsafe(export_name = "calloc")]
        pub unsafe extern "C" fn unix_calloc_export(count: usize, size: usize) -> *mut c_void {
            unsafe { unix_calloc(count, size) }
        }

        /// # Safety
        /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
        #[unsafe(export_name = "free")]
        pub unsafe extern "C" fn unix_free_export(p: *mut c_void) {
            unsafe { unix_free(p) }
        }
    }

    #[inline]
    unsafe fn unix_malloc_size(p: *const c_void) -> usize {
        unsafe {
            #[cfg(not(rimalloc_no_bootstrap))]
            if let Some(size) = crate::raw::bootstrap::usable_size(p) {
                return size;
            }
            rimalloc_core::__raw::free::usable_size::<crate::pal::ActivePal>(p)
        }
    }

    /// # Safety
    /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
    #[unsafe(export_name = "realloc")]
    pub unsafe extern "C" fn unix_realloc_export(p: *mut c_void, newsize: usize) -> *mut c_void {
        unsafe { unix_realloc(p, newsize) }
    }

    /// # Safety
    /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
    #[unsafe(export_name = "reallocf")]
    pub unsafe extern "C" fn unix_reallocf_export(p: *mut c_void, newsize: usize) -> *mut c_void {
        unsafe { unix_reallocf(p, newsize) }
    }

    /// # Safety
    /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
    #[unsafe(export_name = "malloc_size")]
    pub unsafe extern "C" fn unix_malloc_size_export(p: *const c_void) -> usize {
        unsafe { unix_malloc_size(p) }
    }

    /// # Safety
    /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
    #[unsafe(export_name = "malloc_good_size")]
    pub unsafe extern "C" fn unix_malloc_good_size_export(size: usize) -> usize {
        rimalloc_core::__raw::page::bins::rounded_alloc_size::<crate::pal::ActivePal>(size)
    }

    /// # Safety
    /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
    #[unsafe(export_name = "malloc_usable_size")]
    pub unsafe extern "C" fn unix_malloc_usable_size_export(p: *const c_void) -> usize {
        unsafe { unix_malloc_size(p) }
    }

    /// # Safety
    /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
    #[unsafe(export_name = "valloc")]
    pub unsafe extern "C" fn unix_valloc_export(size: usize) -> *mut c_void {
        unsafe { crate::raw::posix::valloc(size) }
    }

    /// # Safety
    /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
    #[unsafe(export_name = "posix_memalign")]
    pub unsafe extern "C" fn unix_posix_memalign_export(
        p: *mut *mut c_void,
        alignment: usize,
        size: usize,
    ) -> c_int {
        unsafe { crate::raw::posix::posix_memalign(p, alignment, size) }
    }

    /// # Safety
    /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
    #[unsafe(export_name = "aligned_alloc")]
    pub unsafe extern "C" fn unix_aligned_alloc_export(
        alignment: usize,
        size: usize,
    ) -> *mut c_void {
        unsafe { crate::raw::posix::memalign(alignment, size) }
    }

    /// # Safety
    /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
    #[unsafe(export_name = "cfree")]
    pub unsafe extern "C" fn unix_cfree_export(p: *mut c_void) {
        unsafe { unix_free(p) }
    }

    /// # Safety
    /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
    #[unsafe(export_name = "pvalloc")]
    pub unsafe extern "C" fn unix_pvalloc_export(size: usize) -> *mut c_void {
        unsafe { crate::raw::posix::pvalloc(size) }
    }

    /// # Safety
    /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
    #[unsafe(export_name = "memalign")]
    pub unsafe extern "C" fn unix_memalign_export(alignment: usize, size: usize) -> *mut c_void {
        unsafe { crate::raw::posix::memalign(alignment, size) }
    }

    /// # Safety
    /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
    #[unsafe(export_name = "reallocarray")]
    pub unsafe extern "C" fn unix_reallocarray_export(
        p: *mut c_void,
        count: usize,
        size: usize,
    ) -> *mut c_void {
        unsafe {
            match count.checked_mul(size) {
                Some(total) => unix_realloc(p, total),
                None => crate::raw::errno_alloc::oom_null(),
            }
        }
    }

    #[cfg(target_os = "linux")]
    mod linux_libc {
        use core::ffi::{c_int, c_void};

        use super::super::unix_alloc::{unix_free, unix_realloc};

        /// # Safety
        /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
        #[cfg(not(rimalloc_c_malloc_fast))]
        #[unsafe(export_name = "__libc_malloc")]
        pub unsafe extern "C" fn linux_libc_malloc_export(size: usize) -> *mut c_void {
            unsafe { super::super::unix_alloc::unix_malloc(size) }
        }

        /// # Safety
        /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
        #[cfg(not(rimalloc_c_malloc_fast))]
        #[unsafe(export_name = "__libc_calloc")]
        pub unsafe extern "C" fn linux_libc_calloc_export(
            count: usize,
            size: usize,
        ) -> *mut c_void {
            unsafe { super::non_fast::unix_calloc(count, size) }
        }

        /// # Safety
        /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
        #[unsafe(export_name = "__libc_realloc")]
        pub unsafe extern "C" fn linux_libc_realloc_export(
            p: *mut c_void,
            size: usize,
        ) -> *mut c_void {
            unsafe { unix_realloc(p, size) }
        }

        /// # Safety
        /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
        #[cfg(not(rimalloc_c_malloc_fast))]
        #[unsafe(export_name = "__libc_free")]
        pub unsafe extern "C" fn linux_libc_free_export(p: *mut c_void) {
            unsafe { unix_free(p) }
        }

        /// # Safety
        /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
        #[unsafe(export_name = "__libc_cfree")]
        pub unsafe extern "C" fn linux_libc_cfree_export(p: *mut c_void) {
            unsafe { unix_free(p) }
        }

        /// # Safety
        /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
        #[unsafe(export_name = "__libc_valloc")]
        pub unsafe extern "C" fn linux_libc_valloc_export(size: usize) -> *mut c_void {
            unsafe { crate::raw::posix::valloc(size) }
        }

        /// # Safety
        /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
        #[unsafe(export_name = "__libc_pvalloc")]
        pub unsafe extern "C" fn linux_libc_pvalloc_export(size: usize) -> *mut c_void {
            unsafe { crate::raw::posix::pvalloc(size) }
        }

        /// # Safety
        /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
        #[unsafe(export_name = "__libc_memalign")]
        pub unsafe extern "C" fn linux_libc_memalign_export(
            alignment: usize,
            size: usize,
        ) -> *mut c_void {
            unsafe { crate::raw::posix::memalign(alignment, size) }
        }

        /// # Safety
        /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
        #[unsafe(export_name = "__posix_memalign")]
        pub unsafe extern "C" fn linux_posix_memalign_export(
            p: *mut *mut c_void,
            alignment: usize,
            size: usize,
        ) -> c_int {
            unsafe { crate::raw::posix::posix_memalign(p, alignment, size) }
        }
    }
}

#[cfg(all(test, target_family = "unix", not(miri), not(rimalloc_no_bootstrap)))]
mod tests {
    use crate::raw::bootstrap;

    use super::unix_alloc::{unix_free, unix_realloc, unix_reallocf};

    #[test]
    fn unix_wrappers_can_realloc_and_free_bootstrap_allocations_after_init() {
        let _guard = bootstrap::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        unsafe {
            rimalloc_core::__raw::init::process_init::<crate::pal::ActivePal>();

            let p = bootstrap::malloc(8);
            assert!(!p.is_null());
            for i in 0..8 {
                p.cast::<u8>().add(i).write(i as u8);
            }

            let q = unix_realloc(p, 32);
            assert!(!q.is_null());
            assert!(!bootstrap::contains(p));
            for i in 0..8 {
                assert_eq!(q.cast::<u8>().add(i).read(), i as u8);
            }
            unix_free(q);

            // `reallocf(p, 0)` on a bootstrap allocation must allocate a fresh
            // minimum-sized block and release `p` once without double-freeing.
            let p0 = bootstrap::malloc(16);
            assert!(!p0.is_null());
            let q0 = unix_reallocf(p0, 0);
            assert!(!q0.is_null());
            assert!(!bootstrap::contains(p0));
            unix_free(q0);
        }
    }
}
