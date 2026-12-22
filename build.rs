use std::env;
use std::path::PathBuf;
use std::process::Command;

const RIMALLOC_CAPI_EXPORTS: [&str; 14] = [
    "rimalloc_alloc",
    "rimalloc_zalloc",
    "rimalloc_realloc",
    "rimalloc_free",
    "rimalloc_free_sized",
    "rimalloc_usable_size",
    "rimalloc_owns",
    "rimalloc_collect",
    "rimalloc_stats",
    "rimalloc_heap_new",
    "rimalloc_heap_destroy",
    "rimalloc_heap_alloc",
    "rimalloc_heap_zalloc",
    "rimalloc_heap_realloc",
];

const LINUX_LIBC_EXPORTS: [&str; 24] = [
    "malloc",
    "calloc",
    "realloc",
    "free",
    "reallocf",
    "reallocarray",
    "aligned_alloc",
    "posix_memalign",
    "memalign",
    "valloc",
    "pvalloc",
    "cfree",
    "malloc_usable_size",
    "malloc_size",
    "malloc_good_size",
    "__libc_malloc",
    "__libc_calloc",
    "__libc_realloc",
    "__libc_free",
    "__libc_cfree",
    "__libc_valloc",
    "__libc_pvalloc",
    "__libc_memalign",
    "__posix_memalign",
];

const ITANIUM_CXX_EXPORTS: [&str; 20] = [
    "_Znwm",
    "_Znam",
    "_ZnwmRKSt9nothrow_t",
    "_ZnamRKSt9nothrow_t",
    "_ZnwmSt11align_val_t",
    "_ZnamSt11align_val_t",
    "_ZnwmSt11align_val_tRKSt9nothrow_t",
    "_ZnamSt11align_val_tRKSt9nothrow_t",
    "_ZdlPv",
    "_ZdaPv",
    "_ZdlPvm",
    "_ZdaPvm",
    "_ZdlPvSt11align_val_t",
    "_ZdaPvSt11align_val_t",
    "_ZdlPvmSt11align_val_t",
    "_ZdaPvmSt11align_val_t",
    "_ZdlPvRKSt9nothrow_t",
    "_ZdaPvRKSt9nothrow_t",
    "_ZdlPvSt11align_val_tRKSt9nothrow_t",
    "_ZdaPvSt11align_val_tRKSt9nothrow_t",
];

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

fn compile_static_shim(
    stem: &str,
    tool_env: &str,
    default_tool: &str,
    description: &str,
    source: &str,
    flags: &[&str],
    whole_archive: bool,
) {
    let out_dir = PathBuf::from(required_env_os("OUT_DIR"));
    let obj = out_dir.join(format!("{stem}.o"));
    let lib = out_dir.join(format!("librimalloc_{stem}.a"));

    let mut compiler = target_compiler(tool_env, default_tool);
    compiler.args(flags).args(["-c", source, "-o"]).arg(&obj);
    run_tool(&format!("{description} compiler"), tool_env, &mut compiler);

    let mut ar = Command::new(tool_from_env("AR", "ar"));
    ar.arg("crs").arg(&lib).arg(&obj);
    run_tool(&format!("{description} archiver"), "AR", &mut ar);

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    if whole_archive {
        println!("cargo:rustc-link-lib=static:+whole-archive=rimalloc_{stem}");
    } else {
        println!("cargo:rustc-link-lib=static=rimalloc_{stem}");
    }
}

fn compile_track_shim(define: &str) {
    let define_flag = format!("-D{define}");
    compile_static_shim(
        "track_shim",
        "CC",
        "cc",
        "track shim",
        "src/track_shim.c",
        &["-fPIC", &define_flag],
        false,
    );
}

fn compile_cxx_new_shim(fast_new: bool) {
    let mut flags = vec!["-std=c++17", "-O3", "-fPIC"];
    if fast_new {
        flags.push("-DRIMALLOC_CXX_USE_FAST_NEW=1");
    }
    compile_static_shim(
        "cxx_new_shim",
        "CXX",
        "c++",
        "C++ new/delete shim",
        "src/cxx_new_shim.cpp",
        &flags,
        true,
    );
}

/// A C or C++ compiler command for Cargo's target.
///
/// A compiler named for the target (`CC_<triple>`, as the `cc` crate spells
/// it) wins, then `CC`. With neither, the default compiler is used only when
/// it can produce objects for the target: when not cross-compiling, between
/// Linux C libraries on one architecture (the shims need only C symbols every
/// C library has), or on macOS, whose compiler builds for either Apple
/// architecture. Otherwise the build stops, because the host's compiler would
/// silently build the shim for the wrong target.
///
/// On macOS `cc` builds for the host architecture and running OS version, so
/// the target architecture and rustc's deployment target are passed to match
/// the Rust objects.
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
            "building the C/C++ shim for {target} on {host} needs a compiler for {target}: \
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

fn compile_macos_interpose() {
    // Warnings are not fatal here: a newer SDK must not break downstream builds.
    // scripts/check-macos-interpose.py compiles this file with -Werror.
    compile_static_shim(
        "macos_interpose",
        "CC",
        "cc",
        "macOS interposition",
        "src/macos_interpose.c",
        &["-std=c11", "-O3", "-fPIC", "-Wall", "-Wextra"],
        true,
    );
}

fn append_elf_exports(exports: &mut String, symbols: &[&str]) {
    for symbol in symbols {
        exports.push_str("    ");
        exports.push_str(symbol);
        exports.push_str(";\n");
    }
}

/// Internal benchmark diagnostics symbols exported only when explicitly built
/// with `--features bench-diagnostics` for `scripts/run-page-batch-diagnostics.py`.
const BENCH_DIAGNOSTICS_EXPORTS: [&str; 7] = [
    "rimalloc_bench_page_batch_fixture_new",
    "rimalloc_bench_page_batch_fixture_prepare",
    "rimalloc_bench_page_batch_fixture_run",
    "rimalloc_bench_page_batch_fixture_destroy",
    "rimalloc_bench_diagnostics_reset",
    "rimalloc_bench_page_occupancy",
    "rimalloc_bench_diagnostics_json",
];

/// Writes the exact symbol allowlist a Linux shared library exports, and hands
/// its path to `rimalloc-capi`'s build script via Cargo links metadata.
fn write_linux_cdylib_exports(interpose: bool, cxx_overrides: bool, bench_diagnostics: bool) {
    let out_dir = PathBuf::from(required_env_os("OUT_DIR"));
    let version_script = out_dir.join("rimalloc.exports");
    let mut exports = String::from("{\n  global:\n");
    append_elf_exports(&mut exports, &RIMALLOC_CAPI_EXPORTS);
    if cxx_overrides {
        append_elf_exports(&mut exports, &ITANIUM_CXX_EXPORTS);
    }
    if interpose {
        append_elf_exports(&mut exports, &LINUX_LIBC_EXPORTS);
    }
    if bench_diagnostics {
        append_elf_exports(&mut exports, &BENCH_DIAGNOSTICS_EXPORTS);
    }
    exports.push_str("  local:\n    *;\n};\n");

    std::fs::write(&version_script, exports).expect("failed to write Linux export script");
    println!("cargo:version_script={}", version_script.display());
}

/// Writes the exact Mach-O `-exported_symbols_list` (leading underscores) for
/// macOS shared libraries so only the public `rimalloc_*` C API is exported.
fn write_apple_cdylib_exports(bench_diagnostics: bool) {
    let out_dir = PathBuf::from(required_env_os("OUT_DIR"));
    let export_list = out_dir.join("rimalloc.apple.exports");
    let mut exports = String::new();
    for symbol in RIMALLOC_CAPI_EXPORTS {
        exports.push('_');
        exports.push_str(symbol);
        exports.push('\n');
    }
    if bench_diagnostics {
        for symbol in BENCH_DIAGNOSTICS_EXPORTS {
            exports.push('_');
            exports.push_str(symbol);
            exports.push('\n');
        }
    }
    std::fs::write(&export_list, exports).expect("failed to write Apple export list");
    println!("cargo:apple_exports={}", export_list.display());
}

fn feature_enabled(name: &str) -> bool {
    env::var_os(format!("CARGO_FEATURE_{name}")).is_some()
}

fn main() {
    let target_os = required_env("CARGO_CFG_TARGET_OS");
    let target_arch = required_env("CARGO_CFG_TARGET_ARCH");
    let profile = required_env("PROFILE");
    let c_abi = feature_enabled("C_ABI") || feature_enabled("INTERPOSE");
    let cxx_overrides = feature_enabled("CXX_OVERRIDES") || feature_enabled("INTERPOSE");
    let interpose = feature_enabled("INTERPOSE");
    let sanitizer_runtime = env::var_os("CARGO_CFG_RIMALLOC_SANITIZER_RUNTIME").is_some();
    let miri = env::var_os("CARGO_CFG_MIRI").is_some();
    let macos_interpose = target_os == "macos" && interpose && !sanitizer_runtime;
    // Unix C and Itanium C++ allocator names exported from Rust. Mach-O
    // two-level namespaces bind such definitions only to the defining image's
    // own calls, so on Apple targets they would mix two allocators: free() of a
    // libSystem buffer would leak and realloc() would fail. Apple targets
    // override through the `interpose` malloc zone instead.
    let apple = required_env("CARGO_CFG_TARGET_VENDOR") == "apple";
    // The no-OS backend has no C library to stand in for: it exports no libc
    // or C++ allocator names and builds none of the hosted C glue.
    let hooks_backend = env::var("CARGO_CFG_RIMALLOC_PAL").as_deref() == Ok("hooks");
    let hooks = target_os == "none" || hooks_backend;
    if hooks {
        for (feature, name) in [
            ("C_ABI", "c-abi"),
            ("CXX_OVERRIDES", "cxx-overrides"),
            ("INTERPOSE", "interpose"),
            ("TRACK_VALGRIND", "track-valgrind"),
            ("TRACK_ASAN", "track-asan"),
        ] {
            assert!(
                !feature_enabled(feature),
                "the `{name}` feature needs a hosted target; it cannot be combined with the no-OS \
                 backend (target_os = \"none\" or --cfg rimalloc_pal=\"hooks\")"
            );
        }
    }
    // Never export libc or C++ allocator symbols in default Rust `rlib` builds,
    // or when running under a compiler sanitizer runtime (`rimalloc_sanitizer_runtime`),
    // where partial C++ / libc symbol exports would split allocations across heaps.
    let unix_alias_target = !hooks && !apple && target_os != "windows" && !sanitizer_runtime;
    let export_libc_aliases = unix_alias_target && interpose;
    let export_cxx_aliases = unix_alias_target && cxx_overrides;
    let target_features = env::var("CARGO_CFG_TARGET_FEATURE").unwrap_or_default();
    // The native zero-fill kernels in `src/pal/arch.rs`: x86-64 System V with
    // SSE2 and hosted aarch64 with NEON, outside Miri and sanitizer runtimes.
    // aarch64 bare metal and the hooks backend keep the portable fallback,
    // which never uses `DC ZVA`: their memory need not be Normal memory.
    let zero_asm = !miri
        && !sanitizer_runtime
        && ((target_arch == "aarch64"
            && !hooks
            && target_features.split(',').any(|feature| feature == "neon"))
            || (target_arch == "x86_64"
                && target_os != "windows"
                && target_features.split(',').any(|feature| feature == "sse2")));
    let export_msvc_aliases = !hooks
        && target_os == "windows"
        && target_features
            .split(',')
            .any(|feature| feature == "crt-static")
        && !sanitizer_runtime
        && interpose;
    let bench_diagnostics = feature_enabled("BENCH_DIAGNOSTICS");
    let valgrind = feature_enabled("TRACK_VALGRIND");
    let asan = feature_enabled("TRACK_ASAN");
    let default_fast_override = target_os == "linux"
        && !hooks
        && profile == "release"
        && target_arch == "x86_64"
        && zero_asm
        && interpose
        && env::var_os("CARGO_CFG_DEBUG_ASSERTIONS").is_none()
        && !sanitizer_runtime
        && !bench_diagnostics
        && !feature_enabled("SECURE")
        && !feature_enabled("GUARDED")
        && !valgrind
        && !asan;

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/track_shim.c");
    println!("cargo:rerun-if-changed=src/macos_interpose.c");
    println!("cargo:rerun-if-changed=src/cxx_new_shim.cpp");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_C_ABI");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_CXX_OVERRIDES");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_INTERPOSE");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_TRACK_VALGRIND");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_TRACK_ASAN");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_SECURE");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_GUARDED");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_BENCH_DIAGNOSTICS");
    println!("cargo:rerun-if-env-changed=CARGO_CFG_DEBUG_ASSERTIONS");
    println!("cargo:rerun-if-env-changed=CARGO_CFG_RIMALLOC_SANITIZER_RUNTIME");
    println!("cargo:rerun-if-env-changed=CARGO_CFG_RIMALLOC_PAL");
    println!("cargo:rerun-if-env-changed=CARGO_CFG_MIRI");
    println!("cargo:rerun-if-env-changed=CC");
    println!("cargo:rerun-if-env-changed=CXX");
    println!("cargo:rerun-if-env-changed=AR");
    println!("cargo:rerun-if-env-changed=MACOSX_DEPLOYMENT_TARGET");
    println!("cargo:rustc-check-cfg=cfg(rimalloc_c_malloc_fast)");
    println!("cargo:rustc-check-cfg=cfg(rimalloc_model_trace)");
    println!("cargo:rustc-check-cfg=cfg(loom)");
    println!(
        "cargo:rustc-check-cfg=cfg(rimalloc_model_trace_mutant, values(\"abandoned-local-free\", \"lost-free-count\", \"skip-reconcile\", \"skip-direct-sync\"))"
    );
    println!("cargo:rustc-check-cfg=cfg(rimalloc_osx_interpose)");
    println!("cargo:rustc-check-cfg=cfg(rimalloc_export_libc_aliases)");
    println!("cargo:rustc-check-cfg=cfg(rimalloc_export_msvc_aliases)");
    println!("cargo:rustc-check-cfg=cfg(rimalloc_export_cxx_aliases)");
    println!("cargo:rustc-check-cfg=cfg(rimalloc_pal, values(\"hooks\"))");
    println!("cargo:rustc-check-cfg=cfg(rimalloc_os_process)");
    println!("cargo:rustc-check-cfg=cfg(rimalloc_inspect)");
    println!("cargo:rustc-check-cfg=cfg(rimalloc_sanitizer_runtime)");
    println!("cargo:rustc-check-cfg=cfg(rimalloc_errno)");
    println!("cargo:rustc-check-cfg=cfg(rimalloc_errno_get)");
    println!("cargo:rustc-check-cfg=cfg(rimalloc_atomic_calls)");
    println!("cargo:rustc-check-cfg=cfg(rimalloc_no_bootstrap)");
    println!("cargo:rustc-check-cfg=cfg(rimalloc_tso)");
    println!("cargo:rustc-check-cfg=cfg(rimalloc_zero_asm)");

    if target_os == "none" && !hooks_backend {
        println!("cargo:rustc-cfg=rimalloc_pal=\"hooks\"");
    }
    // `rimalloc_tso`: every store has release ordering (x86's total store
    // order), so a release store costs nothing over a plain one.
    if matches!(target_arch.as_str(), "x86_64" | "x86") {
        println!("cargo:rustc-cfg=rimalloc_tso");
    }
    // `rimalloc_atomic_calls`: an atomic read-modify-write is a call to a
    // helper, not an instruction (aarch64 below v8.1, without LSE).
    if target_arch == "aarch64" && !target_features.split(',').any(|feature| feature == "lse") {
        println!("cargo:rustc-cfg=rimalloc_atomic_calls");
    }
    if zero_asm {
        println!("cargo:rustc-cfg=rimalloc_zero_asm");
    }
    // `rimalloc_os_process`: the allocator runs in an ordinary OS process, so it has
    // process teardown, exit statistics and process information, and tests may
    // spawn children. Not so on the no-OS backend, nor under Miri. `src/lib.rs`
    // rejects a build where this disagrees with the flags the compiler was given.
    if !hooks && !miri {
        println!("cargo:rustc-cfg=rimalloc_os_process");
    }
    // `rimalloc_inspect`: carry the layout table with which `benchmarks/heapview.py` reads
    // the allocator's state through `/proc`.
    if !hooks && !miri && target_os == "linux" {
        println!("cargo:rustc-cfg=rimalloc_inspect");
    }

    if export_cxx_aliases {
        println!("cargo:rustc-cfg=rimalloc_export_cxx_aliases");
        compile_cxx_new_shim(default_fast_override);
    }
    if matches!(target_os.as_str(), "linux" | "android" | "freebsd") && c_abi {
        write_linux_cdylib_exports(interpose, cxx_overrides, bench_diagnostics);
    }
    if default_fast_override {
        println!("cargo:rustc-cfg=rimalloc_c_malloc_fast");
    }
    // `rimalloc_no_bootstrap`: the exported allocator needs no bootstrap
    // allocator. With ELF thread-local storage (Linux, FreeBSD) the first
    // `malloc` can read its thread heap, find it empty and initialize the
    // allocator, as C does; the x86-64 assembly entries already work so.
    // Android keeps it: its thread-local storage is a pthread key, created
    // during initialization.
    if default_fast_override
        || (export_libc_aliases && matches!(target_os.as_str(), "linux" | "freebsd"))
    {
        println!("cargo:rustc-cfg=rimalloc_no_bootstrap");
    }
    if apple && c_abi {
        write_apple_cdylib_exports(bench_diagnostics);
    }
    if macos_interpose {
        println!("cargo:rustc-cfg=rimalloc_osx_interpose");
        compile_macos_interpose();
    }
    if export_libc_aliases {
        println!("cargo:rustc-cfg=rimalloc_export_libc_aliases");
    }
    if export_msvc_aliases {
        println!("cargo:rustc-cfg=rimalloc_export_msvc_aliases");
    }
    // `rimalloc_errno`: an exported entry point sets `errno`, so the PAL provides
    // `set_errno`, `EINVAL` and `ENOMEM`. `rimalloc_errno_get`: one also saves and
    // restores it, so the PAL provides `get_errno`.
    if export_libc_aliases || macos_interpose || export_msvc_aliases {
        println!("cargo:rustc-cfg=rimalloc_errno");
    }
    if export_libc_aliases || macos_interpose {
        println!("cargo:rustc-cfg=rimalloc_errno_get");
    }

    // The crate that builds the C artifact defines the panic handler unless
    // this one links the standard library, whichever crate asked for it.
    if feature_enabled("STD") {
        println!("cargo:std=1");
    }

    match (valgrind, asan) {
        (true, _) => compile_track_shim("RIMALLOC_TRACK_VALGRIND=1"),
        (false, true) => compile_track_shim("RIMALLOC_TRACK_ASAN=1"),
        (false, false) => {}
    }
}
