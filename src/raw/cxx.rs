//! C++ `operator new` / `operator delete` override exports and C++ shim bridge
//! (`rimalloc_export_cxx_aliases`).

mod cxx_shim_bridge {
    use crate::pal::ActivePal as P;
    use core::ffi::c_void;

    /// # Safety
    /// Forwards to `malloc` (or the Unix bootstrap allocator on platforms such
    /// as Android where `interpose` retains a bootstrap path before attach or
    /// after destructive teardown).
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn __rimalloc_cxx_malloc(size: usize) -> *mut c_void {
        #[cfg(all(rimalloc_export_libc_aliases, not(rimalloc_no_bootstrap)))]
        {
            unsafe { crate::raw::libc_unix::unix_alloc::unix_malloc(size) }
        }
        #[cfg(not(all(rimalloc_export_libc_aliases, not(rimalloc_no_bootstrap))))]
        {
            rimalloc_core::__raw::alloc::malloc::<P>(size)
        }
    }

    /// # Safety
    /// Forwards to `alloc_aligned` (respecting the bootstrap allocator on
    /// platforms that retain one when `alignment <= 16`).
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn __rimalloc_cxx_malloc_aligned(
        size: usize,
        alignment: usize,
    ) -> *mut c_void {
        #[cfg(all(rimalloc_export_libc_aliases, not(rimalloc_no_bootstrap)))]
        {
            use crate::raw::libc_unix::unix_alloc::bootstrap_alloc_cold;
            use rimalloc_core::__raw::init::{InterposedAlloc, interposed_alloc};
            let state = interposed_alloc();
            if state != InterposedAlloc::Allocator
                && let Some(p) = bootstrap_alloc_cold(state, || {
                    // Bootstrap blocks are aligned to 16 bytes.
                    if alignment <= 16 && alignment.is_power_of_two() {
                        unsafe { crate::raw::bootstrap::malloc(size) }
                    } else {
                        core::ptr::null_mut()
                    }
                })
            {
                return p;
            }
        }
        unsafe { rimalloc_core::__raw::alloc::aligned::alloc_aligned::<P>(size, alignment) }
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    core::arch::global_asm!(
        ".hidden __rimalloc_cxx_malloc",
        ".hidden __rimalloc_cxx_malloc_aligned",
    );
}

#[cfg(rimalloc_c_malloc_fast)]
mod cxx_fast_new {
    use core::ffi::c_void;

    unsafe extern "C" {
        fn __rimalloc_cxx_new_slow(size: usize) -> *mut c_void;
    }

    /// # Safety
    /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
    #[unsafe(naked)]
    #[unsafe(export_name = "_Znwm")]
    pub unsafe extern "C" fn cxx_new_fast_64(_size: usize) -> *mut c_void {
        core::arch::naked_asm!(
            "endbr64",
            "mov rax, qword ptr [rip + __rimalloc_tls_v1@GOTTPOFF]",
            "mov rsi, rdi",
            "mov rdi, qword ptr fs:[rax]",
            "cmp rsi, 1024",
            "ja 2f",
            "lea rax, [rsi + 7]",
            "shr rax, 3",
            "mov rdx, qword ptr [rdi + rax*8 + 0xf8]",
            "mov rax, qword ptr [rdx + 0x8]",
            "test rax, rax",
            "je 2f",
            "mov rcx, qword ptr [rax]",
            "add word ptr [rdx + 0x10], 1",
            "mov qword ptr [rdx + 0x8], rcx",
            "mov qword ptr [rax], 0",
            "ret",
            "2:",
            "mov rdi, rsi",
            "jmp {new_slow}",
            new_slow = sym __rimalloc_cxx_new_slow,
        );
    }

    core::arch::global_asm!(".globl _Znam", ".type _Znam,@function", ".set _Znam, _Znwm",);
}

mod cxx_delete_aliases {
    use crate::pal::ActivePal as P;
    use core::ffi::c_void;

    type NothrowTag = *mut c_void;

    macro_rules! cxx_delete_exports {
        ($(
            $(#[$meta:meta])*
            $export:literal => fn $name:ident($p:ident $(, $arg:ident : $ty:ty)*) $(with _ : $tag:ty)? => $free_fn:ident;
        )*) => {$(
            $(#[$meta])*
            /// # Safety
            /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
            #[unsafe(export_name = $export)]
            pub unsafe extern "C" fn $name($p: *mut c_void $(, $arg: $ty)* $(, _: $tag)?) {
                #[cfg(all(rimalloc_export_libc_aliases, not(rimalloc_no_bootstrap)))]
                if crate::raw::bootstrap::any_live() {
                    #[cold]
                    #[inline(never)]
                    unsafe fn slow($p: *mut c_void $(, $arg: $ty)*) {
                        unsafe {
                            if !crate::raw::bootstrap::free_if_bootstrap($p) {
                                rimalloc_core::__raw::free::$free_fn::<P>($p $(, $arg)*);
                            }
                        }
                    }
                    return unsafe { slow($p $(, $arg)*) };
                }
                unsafe { rimalloc_core::__raw::free::$free_fn::<P>($p $(, $arg)*) };
            }
        )*};
    }

    cxx_delete_exports! {
        #[cfg(not(rimalloc_c_malloc_fast))]
        "_ZdlPv" => fn cxx_delete(p) => free;
        #[cfg(not(rimalloc_c_malloc_fast))]
        "_ZdaPv" => fn cxx_delete_array(p) => free;
        #[cfg(not(rimalloc_c_malloc_fast))]
        "_ZdlPvm" => fn cxx_delete_sized(p, n: usize) => free_size;
        #[cfg(not(rimalloc_c_malloc_fast))]
        "_ZdaPvm" => fn cxx_delete_array_sized(p, n: usize) => free_size;
        #[cfg(not(rimalloc_c_malloc_fast))]
        "_ZdlPvmSt11align_val_t" => fn cxx_delete_sized_aligned(p, n: usize, al: usize) => free_size_aligned;
        #[cfg(not(rimalloc_c_malloc_fast))]
        "_ZdaPvmSt11align_val_t" => fn cxx_delete_array_sized_aligned(p, n: usize, al: usize) => free_size_aligned;
        "_ZdlPvSt11align_val_t" => fn cxx_delete_aligned(p, al: usize) => free_aligned;
        "_ZdaPvSt11align_val_t" => fn cxx_delete_array_aligned(p, al: usize) => free_aligned;
        "_ZdlPvRKSt9nothrow_t" => fn cxx_delete_nothrow(p) with _: NothrowTag => free;
        "_ZdaPvRKSt9nothrow_t" => fn cxx_delete_array_nothrow(p) with _: NothrowTag => free;
        "_ZdlPvSt11align_val_tRKSt9nothrow_t" => fn cxx_delete_aligned_nothrow(p, al: usize) with _: NothrowTag => free_aligned;
        "_ZdaPvSt11align_val_tRKSt9nothrow_t" => fn cxx_delete_array_aligned_nothrow(p, al: usize) with _: NothrowTag => free_aligned;
    }
}
