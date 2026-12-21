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
            use rimalloc_core::__raw::init::{InterposedAlloc, interposed_alloc};
            let state = interposed_alloc();
            if state != InterposedAlloc::Allocator {
                let p = unsafe { crate::raw::bootstrap::malloc(size) };
                if !p.is_null() || state == InterposedAlloc::AfterDestroy {
                    return p;
                }
            }
        }
        rimalloc_core::__raw::alloc::malloc::<P>(size)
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
            use rimalloc_core::__raw::init::{InterposedAlloc, interposed_alloc};
            let state = interposed_alloc();
            if state != InterposedAlloc::Allocator {
                if alignment <= 16 && alignment.is_power_of_two() {
                    let p = unsafe { crate::raw::bootstrap::malloc(size) };
                    if !p.is_null() || state == InterposedAlloc::AfterDestroy {
                        return p;
                    }
                } else if state == InterposedAlloc::AfterDestroy {
                    return core::ptr::null_mut();
                }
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

    #[inline(always)]
    unsafe fn free_bootstrap_if_live(p: *mut c_void) -> bool {
        #[cfg(all(rimalloc_export_libc_aliases, not(rimalloc_no_bootstrap)))]
        if crate::raw::bootstrap::any_live()
            && unsafe { rimalloc_core::__raw::page_map::lookup_registered::<P, _>(p) }.is_none()
            && unsafe { crate::raw::bootstrap::free(p) }
        {
            return true;
        }
        let _ = p;
        false
    }

    #[cfg(not(rimalloc_c_malloc_fast))]
    mod non_fast {
        use super::free_bootstrap_if_live;
        use crate::pal::ActivePal as P;
        use core::ffi::c_void;

        /// # Safety
        /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
        #[unsafe(export_name = "_ZdlPv")]
        pub unsafe extern "C" fn cxx_delete(p: *mut c_void) {
            if !unsafe { free_bootstrap_if_live(p) } {
                unsafe { rimalloc_core::__raw::free::free::<P>(p) };
            }
        }

        /// # Safety
        /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
        #[unsafe(export_name = "_ZdaPv")]
        pub unsafe extern "C" fn cxx_delete_array(p: *mut c_void) {
            if !unsafe { free_bootstrap_if_live(p) } {
                unsafe { rimalloc_core::__raw::free::free::<P>(p) };
            }
        }

        /// # Safety
        /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
        #[unsafe(export_name = "_ZdlPvm")]
        pub unsafe extern "C" fn cxx_delete_sized(p: *mut c_void, n: usize) {
            if !unsafe { free_bootstrap_if_live(p) } {
                unsafe { rimalloc_core::__raw::free::free_size::<P>(p, n) };
            }
        }

        /// # Safety
        /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
        #[unsafe(export_name = "_ZdaPvm")]
        pub unsafe extern "C" fn cxx_delete_array_sized(p: *mut c_void, n: usize) {
            if !unsafe { free_bootstrap_if_live(p) } {
                unsafe { rimalloc_core::__raw::free::free_size::<P>(p, n) };
            }
        }

        /// # Safety
        /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
        #[unsafe(export_name = "_ZdlPvmSt11align_val_t")]
        pub unsafe extern "C" fn cxx_delete_sized_aligned(p: *mut c_void, n: usize, al: usize) {
            if !unsafe { free_bootstrap_if_live(p) } {
                unsafe { rimalloc_core::__raw::free::free_size_aligned::<P>(p, n, al) };
            }
        }

        /// # Safety
        /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
        #[unsafe(export_name = "_ZdaPvmSt11align_val_t")]
        pub unsafe extern "C" fn cxx_delete_array_sized_aligned(
            p: *mut c_void,
            n: usize,
            al: usize,
        ) {
            if !unsafe { free_bootstrap_if_live(p) } {
                unsafe { rimalloc_core::__raw::free::free_size_aligned::<P>(p, n, al) };
            }
        }
    }

    /// # Safety
    /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
    #[unsafe(export_name = "_ZdlPvSt11align_val_t")]
    pub unsafe extern "C" fn cxx_delete_aligned(p: *mut c_void, al: usize) {
        if !unsafe { free_bootstrap_if_live(p) } {
            unsafe { rimalloc_core::__raw::free::free_aligned::<P>(p, al) };
        }
    }

    /// # Safety
    /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
    #[unsafe(export_name = "_ZdaPvSt11align_val_t")]
    pub unsafe extern "C" fn cxx_delete_array_aligned(p: *mut c_void, al: usize) {
        if !unsafe { free_bootstrap_if_live(p) } {
            unsafe { rimalloc_core::__raw::free::free_aligned::<P>(p, al) };
        }
    }

    /// # Safety
    /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
    #[unsafe(export_name = "_ZdlPvRKSt9nothrow_t")]
    pub unsafe extern "C" fn cxx_delete_nothrow(p: *mut c_void, _tag: NothrowTag) {
        if !unsafe { free_bootstrap_if_live(p) } {
            unsafe { rimalloc_core::__raw::free::free::<P>(p) };
        }
    }

    /// # Safety
    /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
    #[unsafe(export_name = "_ZdaPvRKSt9nothrow_t")]
    pub unsafe extern "C" fn cxx_delete_array_nothrow(p: *mut c_void, _tag: NothrowTag) {
        if !unsafe { free_bootstrap_if_live(p) } {
            unsafe { rimalloc_core::__raw::free::free::<P>(p) };
        }
    }

    /// # Safety
    /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
    #[unsafe(export_name = "_ZdlPvSt11align_val_tRKSt9nothrow_t")]
    pub unsafe extern "C" fn cxx_delete_aligned_nothrow(
        p: *mut c_void,
        al: usize,
        _tag: NothrowTag,
    ) {
        if !unsafe { free_bootstrap_if_live(p) } {
            unsafe { rimalloc_core::__raw::free::free_aligned::<P>(p, al) };
        }
    }

    /// # Safety
    /// This compatibility wrapper has the same safety contract as the C/C++/libc allocation API it forwards to.
    #[unsafe(export_name = "_ZdaPvSt11align_val_tRKSt9nothrow_t")]
    pub unsafe extern "C" fn cxx_delete_array_aligned_nothrow(
        p: *mut c_void,
        al: usize,
        _tag: NothrowTag,
    ) {
        if !unsafe { free_bootstrap_if_live(p) } {
            unsafe { rimalloc_core::__raw::free::free_aligned::<P>(p, al) };
        }
    }
}
