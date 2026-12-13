//! Passes the linker what the allocator's build script prepared for a shared
//! library: Cargo applies a build script's linker arguments only to its own
//! package, and this package is the one that is linked.

use std::env;

fn main() {
    // rustc's bundled lld, where the allocator found the system linker
    // unsuitable.
    if let Ok(dir) = env::var("DEP_RIMALLOC_LLD_DIR") {
        println!("cargo:rustc-cdylib-link-arg=-B{dir}");
        println!("cargo:rustc-cdylib-link-arg=-fuse-ld=lld");
    }
    // The symbols a shared library exports.
    if let Ok(script) = env::var("DEP_RIMALLOC_VERSION_SCRIPT") {
        println!("cargo:rustc-cdylib-link-arg=-Wl,--undefined-version");
        println!("cargo:rustc-cdylib-link-arg=-Wl,--version-script={script}");
    }
}
