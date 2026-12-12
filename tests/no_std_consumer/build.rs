fn main() {
    // A static musl link resolves archives left to right, and rustc links
    // `compiler_builtins` last; on aarch64 it needs `getauxval` from libc.
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("musl") {
        println!("cargo:rustc-link-arg-bins=-lc");
    }
}
