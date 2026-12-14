//! Links the shared library with what the allocator's build script prepared:
//! Cargo applies a build script's linker arguments only to its own package,
//! and this package is the one that is linked.

use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    // Whether the allocator links the standard library, which then supplies
    // the panic handler. The allocator knows; this crate's own feature list
    // would only know what was asked for through it.
    println!("cargo:rustc-check-cfg=cfg(allocator_std)");
    if env::var_os("DEP_RIMALLOC_STD").is_some() {
        println!("cargo:rustc-cfg=allocator_std");
    }

    // Strict Mach-O symbol export list on Apple targets.
    if let Some(apple_exports) = env::var_os("DEP_RIMALLOC_APPLE_EXPORTS") {
        let apple_exports = PathBuf::from(apple_exports);
        println!(
            "cargo:rustc-cdylib-link-arg=-Wl,-exported_symbols_list,{}",
            apple_exports.display()
        );
        return;
    }

    // Strict ELF version script on Linux targets.
    let Some(script) = env::var_os("DEP_RIMALLOC_VERSION_SCRIPT") else {
        return;
    };
    let script = PathBuf::from(script);
    // GNU ld on non-x86_64 Linux rejects this export script next to the one
    // rustc passes for a cdylib, and cannot read the bitcode-only objects of an
    // LTO build. Rust's bundled lld handles both on Linux; Android NDK and
    // FreeBSD already drive their own lld directly and must not have the host
    // sysroot's `gcc-ld` injected.
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux")
        && env::var("CARGO_CFG_TARGET_ARCH").as_deref() != Ok("x86_64")
    {
        let sysroot = Command::new(env::var_os("RUSTC").expect("RUSTC"))
            .args(["--print", "sysroot"])
            .output()
            .expect("failed to query the rustc sysroot");
        let gcc_ld = PathBuf::from(String::from_utf8_lossy(&sysroot.stdout).trim())
            .join("lib/rustlib")
            .join(env::var("HOST").expect("HOST"))
            .join("bin/gcc-ld");
        if gcc_ld.join("ld.lld").is_file() {
            println!("cargo:rustc-cdylib-link-arg=-B{}", gcc_ld.display());
            println!("cargo:rustc-cdylib-link-arg=-fuse-ld=lld");
        }
    }
    println!("cargo:rustc-cdylib-link-arg=-Wl,--undefined-version");
    println!(
        "cargo:rustc-cdylib-link-arg=-Wl,--version-script={}",
        script.display()
    );
}
