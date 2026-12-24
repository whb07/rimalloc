use std::env;
use std::path::PathBuf;
use std::process::Command;

fn required_env(name: &str) -> String {
    env::var(name).unwrap_or_else(|err| {
        panic!("Cargo did not provide required build environment variable {name}: {err}")
    })
}

fn required_env_os(name: &str) -> std::ffi::OsString {
    env::var_os(name).unwrap_or_else(|| {
        panic!("Cargo did not provide required build environment variable {name}")
    })
}

fn tool_from_env(name: &str, default: &str) -> std::ffi::OsString {
    env::var_os(name).unwrap_or_else(|| default.into())
}

fn feature_enabled(name: &str) -> bool {
    env::var_os(format!("CARGO_FEATURE_{name}")).is_some()
}

fn run_tool(description: &str, tool_env: &str, command: &mut Command) {
    let program = command.get_program().to_string_lossy().into_owned();
    let args = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    let status = command.status().unwrap_or_else(|err| {
        panic!(
            "failed to run {description} tool `{program}` ({tool_env}); command `{program} {args}`: {err}. \
             Install the tool or set {tool_env} to a working executable."
        )
    });
    assert!(
        status.success(),
        "{description} tool `{program}` ({tool_env}) exited with {status}; command `{program} {args}`. \
         Check target toolchain support or set {tool_env} to a compatible executable."
    );
}

fn target_compiler(tool_env: &str, default: &str) -> Command {
    let target = required_env("TARGET");
    let host = required_env("HOST");
    let target_os = required_env("CARGO_CFG_TARGET_OS");
    let target_macos = target_os == "macos";
    let target_tool_env = format!("{tool_env}_{}", target.replace('-', "_"));
    println!("cargo:rerun-if-env-changed={target_tool_env}");
    let tool = env::var_os(&target_tool_env).or_else(|| env::var_os(tool_env));
    let same_arch = target.split('-').next() == host.split('-').next();
    let default_reaches_target = target == host
        || (target_macos && host.ends_with("-apple-darwin"))
        || (same_arch
            && target_os == "linux"
            && host.contains("-linux-")
            && !host.ends_with("-android"));
    let mut compiler = match tool {
        Some(tool) => Command::new(tool),
        None if default_reaches_target => Command::new(default),
        None => panic!(
            "building the tracking C shim for {target} on {host} needs a compiler for {target}: \
             set {target_tool_env} (or {tool_env}) to one. The host's `{default}` would build \
             it for the wrong target."
        ),
    };
    if !target_macos {
        return compiler;
    }
    let mut rustc = Command::new(tool_from_env("RUSTC", "rustc"));
    rustc.args(["--print", "deployment-target", "--target", &target]);
    let output = rustc
        .output()
        .unwrap_or_else(|err| panic!("failed to query the {target} deployment target: {err}"));
    assert!(
        output.status.success(),
        "rustc could not report the {target} deployment target"
    );
    let printed = String::from_utf8_lossy(&output.stdout);
    let version = printed
        .trim()
        .strip_prefix("MACOSX_DEPLOYMENT_TARGET=")
        .unwrap_or_else(|| panic!("unexpected rustc deployment target output: {printed}"));
    let arch = match required_env("CARGO_CFG_TARGET_ARCH").as_str() {
        "aarch64" => "arm64".to_owned(),
        arch => arch.to_owned(),
    };
    compiler
        .args(["-arch", &arch])
        .arg(format!("-mmacosx-version-min={version}"));
    compiler
}

fn compile_track_shim(define: &str) {
    let out_dir = PathBuf::from(required_env_os("OUT_DIR"));
    let obj = out_dir.join("track_shim.o");
    let lib = out_dir.join("librimalloc_track_shim.a");
    let define_flag = format!("-D{define}");

    let mut compiler = target_compiler("CC", "cc");
    compiler
        .args(["-fPIC", &define_flag, "-c", "src/track_shim.c", "-o"])
        .arg(&obj);
    run_tool("track shim compiler", "CC", &mut compiler);

    let mut ar = Command::new(tool_from_env("AR", "ar"));
    ar.arg("crs").arg(&lib).arg(&obj);
    run_tool("track shim archiver", "AR", &mut ar);

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=rimalloc_track_shim");
}

fn main() {
    let target_os = required_env("CARGO_CFG_TARGET_OS");
    let target_arch = required_env("CARGO_CFG_TARGET_ARCH");
    let target_features = env::var("CARGO_CFG_TARGET_FEATURE").unwrap_or_default();
    let sanitizer_runtime = env::var_os("CARGO_CFG_RIMALLOC_SANITIZER_RUNTIME").is_some();
    let miri = env::var_os("CARGO_CFG_MIRI").is_some();

    // The kernels use vector registers and, on x86-64, the System V calling
    // convention.
    let has_feature = |name| target_features.split(',').any(|feature| feature == name);
    let zero_asm = !miri
        && !sanitizer_runtime
        && ((target_arch == "aarch64" && has_feature("neon"))
            || (target_arch == "x86_64"
                && !matches!(target_os.as_str(), "windows" | "cygwin" | "uefi")
                && has_feature("sse2")));

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/track_shim.c");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_TRACK_VALGRIND");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_TRACK_ASAN");
    println!("cargo:rerun-if-env-changed=CARGO_CFG_RIMALLOC_SANITIZER_RUNTIME");
    println!("cargo:rerun-if-env-changed=CARGO_CFG_MIRI");
    println!("cargo:rerun-if-env-changed=CC");
    println!("cargo:rerun-if-env-changed=AR");
    println!("cargo:rerun-if-env-changed=MACOSX_DEPLOYMENT_TARGET");

    println!("cargo:rustc-check-cfg=cfg(rimalloc_tso)");
    println!("cargo:rustc-check-cfg=cfg(rimalloc_atomic_calls)");
    println!("cargo:rustc-check-cfg=cfg(rimalloc_zero_asm)");
    println!("cargo:rustc-check-cfg=cfg(rimalloc_elf)");
    println!("cargo:rustc-check-cfg=cfg(rimalloc_inspect)");
    println!("cargo:rustc-check-cfg=cfg(rimalloc_model_trace)");
    println!(
        "cargo:rustc-check-cfg=cfg(rimalloc_model_trace_mutant, values(\"abandoned-local-free\", \"lost-free-count\", \"skip-reconcile\", \"skip-direct-sync\"))"
    );

    // `rimalloc_tso`: every store has release ordering (x86's total store
    // order), so a release store costs nothing over a plain one.
    if matches!(target_arch.as_str(), "x86_64" | "x86") {
        println!("cargo:rustc-cfg=rimalloc_tso");
    }
    // `rimalloc_atomic_calls`: an atomic read-modify-write is a call to a
    // helper, not an instruction (aarch64 below v8.1, without LSE).
    if target_arch == "aarch64" && !has_feature("lse") {
        println!("cargo:rustc-cfg=rimalloc_atomic_calls");
    }
    if zero_asm {
        println!("cargo:rustc-cfg=rimalloc_zero_asm");
    }
    // `rimalloc_elf`: ELF object format where hidden-visibility statics and
    // RIP-relative addressing avoid GOT indirection in shared libraries.
    // `target_os = "none"` stays excluded so `-C code-model=large` bare-metal
    // kernels never emit 32-bit RIP-relative `lea` relocations.
    if !miri
        && matches!(
            target_os.as_str(),
            "linux"
                | "android"
                | "freebsd"
                | "openbsd"
                | "netbsd"
                | "dragonfly"
                | "fuchsia"
                | "redox"
        )
    {
        println!("cargo:rustc-cfg=rimalloc_elf");
    }
    // `rimalloc_inspect`: carry the layout table with which `benchmarks/heapview.py` reads
    // the allocator's state through `/proc`, and the tracepoints.
    if !miri && target_os == "linux" {
        println!("cargo:rustc-cfg=rimalloc_inspect");
    }

    let valgrind = feature_enabled("TRACK_VALGRIND");
    let asan = feature_enabled("TRACK_ASAN");
    match (valgrind, asan) {
        (true, _) => compile_track_shim("RIMALLOC_TRACK_VALGRIND=1"),
        (false, true) => compile_track_shim("RIMALLOC_TRACK_ASAN=1"),
        (false, false) => {}
    }
}
