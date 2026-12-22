#!/usr/bin/env python3
"""Verify symbol hygiene of core `rimalloc` rlib and `rimalloc-capi` cdylibs,
and smoke-test all 14 `include/rimalloc.h` C API entry points."""

from __future__ import annotations

import os
import pathlib
import platform
import subprocess
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parents[1]
TARGET_DIR = ROOT / "target/symbol-hygiene"

RIMALLOC_CAPI_EXPORTS = {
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
}

LINUX_LIBC_EXPORTS = {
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
}

ITANIUM_CXX_EXPORTS = {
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
}

C_SMOKE_PROBE = r"""
#include <rimalloc.h>

#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

int main(void) {
  void* p = rimalloc_alloc(64, 0);
  assert(p != NULL);
  assert(rimalloc_owns(p));
  assert(rimalloc_usable_size(p) >= 64);
  memset(p, 0xA5, 64);

  p = rimalloc_realloc(p, 256, 0);
  assert(p != NULL);
  assert(rimalloc_owns(p));
  assert(((unsigned char*)p)[63] == 0xA5);
  rimalloc_free_sized(p, 256, 0);

  void* z = rimalloc_zalloc(128, 64);
  assert(z != NULL);
  assert(((uintptr_t)z % 64) == 0);
  for (size_t i = 0; i < 128; ++i) assert(((unsigned char*)z)[i] == 0);
  rimalloc_free_sized(z, 128, 64);

  assert(rimalloc_alloc(64, 3) == NULL);
  assert(rimalloc_zalloc(64, 3) == NULL);
  assert(rimalloc_realloc(NULL, 64, 3) == NULL);
  assert(rimalloc_usable_size(NULL) == 0);
  assert(!rimalloc_owns(NULL));
  rimalloc_free(NULL);
  rimalloc_free_sized(NULL, 0, 0);

  rimalloc_heap_t* heap = rimalloc_heap_new();
  assert(heap != NULL);
  void* hp = rimalloc_heap_alloc(heap, 96, 32);
  assert(hp != NULL && ((uintptr_t)hp % 32) == 0 && rimalloc_owns(hp));
  hp = rimalloc_heap_realloc(heap, hp, 192, 32);
  assert(hp != NULL && ((uintptr_t)hp % 32) == 0 && rimalloc_owns(hp));
  void* hz = rimalloc_heap_zalloc(heap, 48, 16);
  assert(hz != NULL && ((uintptr_t)hz % 16) == 0);
  for (size_t i = 0; i < 48; ++i) assert(((unsigned char*)hz)[i] == 0);
  rimalloc_free(hp);
  rimalloc_heap_destroy(heap);
  rimalloc_heap_destroy(NULL);

  rimalloc_collect(true);

  rimalloc_stats_t stats;
  assert(!rimalloc_stats(NULL));
  assert(rimalloc_stats(&stats));
  assert(stats.peak_reserved_bytes >= stats.reserved_bytes);
  assert(stats.peak_committed_bytes >= stats.committed_bytes);
  return 0;
}
"""


def run(cmd: list[str], *, env: dict[str, str] | None = None) -> None:
    print("+", " ".join(cmd), flush=True)
    subprocess.run(cmd, cwd=ROOT, env=env, check=True)


def exported_cdylib_symbols(path: pathlib.Path, system: str) -> set[str]:
    if system == "Darwin":
        out = subprocess.check_output(["nm", "-gU", str(path)], text=True)
        symbols: set[str] = set()
        for line in out.splitlines():
            parts = line.split()
            if len(parts) >= 3:
                name = parts[-1]
                symbols.add(name[1:] if name.startswith("_") else name)
        return symbols

    if system == "Linux":
        out = subprocess.check_output(["nm", "-D", "--defined-only", str(path)], text=True)
        symbols = set()
        for line in out.splitlines():
            parts = line.split()
            if len(parts) >= 3:
                name = parts[-1].split("@", 1)[0]
                symbols.add(name)
        return symbols

    raise SystemExit(f"unsupported host OS for symbol check: {system}")


def check_rlib_no_unmangled_exports(
    system: str,
    extra_args: list[str],
    label: str,
    *,
    pkg: str = "rimalloc",
    rlib_name: str = "librimalloc.rlib",
) -> None:
    run(["cargo", "build", "-p", pkg, "--lib", "--target-dir", str(TARGET_DIR), *extra_args])
    rlib = TARGET_DIR / "debug" / rlib_name
    assert rlib.is_file(), f"missing rlib: {rlib}"

    if system == "Darwin":
        # Check defined external (non-private-external) unmangled symbols in rlib.
        out = subprocess.check_output(["nm", "-gU", str(rlib)], text=True)
        leaked: list[str] = []
        for line in out.splitlines():
            parts = line.split()
            if len(parts) < 3:
                continue
            sym = parts[-1]
            # Rust-mangled symbols start with __ZN or _R (with Mach-O leading _).
            if sym.startswith(("__ZN", "__R")):
                continue
            leaked.append(sym)
        assert not leaked, f"{label} rimalloc rlib exports unmangled symbols: {sorted(set(leaked))}"
    elif system == "Linux":
        out = subprocess.check_output(["readelf", "-Ws", str(rlib)], text=True)
        leaked = []
        for line in out.splitlines():
            parts = line.split()
            if len(parts) < 8:
                continue
            bind, vis, ndx, name = parts[4], parts[5], parts[6], parts[7]
            if bind not in ("GLOBAL", "WEAK") or vis != "DEFAULT" or ndx == "UND":
                continue
            if name.startswith(("_ZN", "_R", "rust_metadata_")):
                continue
            leaked.append(name)
        assert not leaked, (
            f"{label} rimalloc rlib exports DEFAULT-visibility unmangled symbols: {sorted(set(leaked))}"
        )


def check_default_rlib(system: str) -> None:
    check_rlib_no_unmangled_exports(
        system,
        ["--no-default-features"],
        "core default",
        pkg="rimalloc-core",
        rlib_name="librimalloc_core.rlib",
    )
    check_rlib_no_unmangled_exports(
        system,
        ["--features", "secure,guarded"],
        "core secure+guarded",
        pkg="rimalloc-core",
        rlib_name="librimalloc_core.rlib",
    )
    check_rlib_no_unmangled_exports(system, ["--no-default-features"], "default")
    check_rlib_no_unmangled_exports(system, ["--features", "std,secure,guarded"], "std+secure+guarded")


ZERO_KERNEL_ENTRY = "__rimalloc_memzero"


def got_slots_holding(lib: pathlib.Path, address: int) -> list[str]:
    """Dynamic relocations of `lib` that store `address` into a GOT slot."""
    out = subprocess.check_output(["readelf", "-rW", str(lib)], text=True)
    slots = []
    for line in out.splitlines():
        parts = line.split()
        if len(parts) >= 4 and parts[2] == "R_X86_64_RELATIVE" and int(parts[-1], 16) == address:
            slots.append(parts[0])
    return slots


def check_zero_kernel_called_directly(lib: pathlib.Path, features: str) -> None:
    """x86-64 ELF: Rust code must reach the zero-fill kernel with a direct call.

    If the kernel becomes visible outside `rimalloc-core`, the compiler emits
    `call *slot(%rip)` for every Rust call to it and the library gains a GOT
    slot holding the kernel's address. The slot carries no symbol name, so it
    is found by address.
    """
    out = subprocess.check_output(["readelf", "-sW", str(lib)], text=True)
    entries = [line.split() for line in out.splitlines() if line.split()[-1:] == [ZERO_KERNEL_ENTRY]]
    assert entries, f"cdylib ({features}) has no {ZERO_KERNEL_ENTRY} symbol: {lib}"
    for parts in entries:
        bind, visibility = parts[4], parts[5]
        assert (bind, visibility) == ("LOCAL", "HIDDEN"), (
            f"cdylib ({features}) {ZERO_KERNEL_ENTRY} is {bind} {visibility}, expected LOCAL HIDDEN"
        )
    address = int(entries[0][1], 16)
    slots = got_slots_holding(lib, address)
    assert not slots, (
        f"cdylib ({features}) calls the zero-fill kernel through the GOT "
        f"(slot {', '.join(slots)} holds {address:#x}): keep `zero::memzero` private to rimalloc-core"
    )


def check_capi_cdylib(
    system: str, features: str, expected: set[str], *, also_staticlib: bool = False
) -> pathlib.Path:
    ext = ".dylib" if system == "Darwin" else ".so"
    cmd = [
        "cargo",
        "build" if also_staticlib else "rustc",
        "-p",
        "rimalloc-capi",
        "--release",
        "--no-default-features",
        "--features",
        features,
        "--target-dir",
        str(TARGET_DIR),
    ]
    if not also_staticlib:
        cmd.extend(["--crate-type", "cdylib"])
    run(cmd)
    lib = TARGET_DIR / "release" / f"librimalloc{ext}"
    assert lib.is_file(), f"missing cdylib: {lib}"
    actual = exported_cdylib_symbols(lib, system)
    missing = sorted(expected - actual)
    extra = sorted(actual - expected)
    assert not missing and not extra, (
        f"cdylib ({features}) export mismatch:\n"
        f"  missing: {missing}\n"
        f"  extra:   {extra}"
    )
    if system == "Linux" and platform.machine() in ("x86_64", "AMD64"):
        check_zero_kernel_called_directly(lib, features)
    return lib


def smoke_test_c_header(cdylib: pathlib.Path, system: str) -> None:
    cc = os.environ.get("CC", "cc")
    with tempfile.TemporaryDirectory(prefix="rimalloc-c-smoke-") as tmp:
        work = pathlib.Path(tmp)
        src = work / "smoke.c"
        exe = work / "smoke"
        src.write_text(C_SMOKE_PROBE)
        cmd = [
            cc,
            "-std=c11",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-I",
            str(ROOT / "include"),
            str(src),
            str(cdylib),
            f"-Wl,-rpath,{cdylib.parent}",
            "-o",
            str(exe),
        ]
        if system == "Linux":
            cmd.extend(["-pthread", "-ldl", "-lm"])
        run(cmd)
        run([str(exe)])


def check_staticlib_coexists_with_unwinding_rust(system: str) -> None:
    staticlib = TARGET_DIR / "release" / "librimalloc.a"
    assert staticlib.is_file(), f"missing staticlib: {staticlib}"

    cc = os.environ.get("CC", "cc")
    rustc = os.environ.get("RUSTC", "rustc")
    with tempfile.TemporaryDirectory(prefix="rimalloc-static-unwind-") as tmp:
        work = pathlib.Path(tmp)
        rs_src = work / "unwinder.rs"
        rs_lib = work / "libunwinder.a"
        c_src = work / "main.c"
        exe = work / "static_coexist"
        rs_src.write_text(
            "#[unsafe(no_mangle)]\n"
            "pub extern \"C\" fn rust_catch_check() -> i32 {\n"
            "    match std::panic::catch_unwind(|| panic!(\"expected\")) {\n"
            "        Err(_) => 77,\n"
            "        Ok(_) => 1,\n"
            "    }\n"
            "}\n"
        )
        run([rustc, "--crate-type=staticlib", "-C", "panic=unwind", str(rs_src), "-o", str(rs_lib)])
        c_src.write_text(
            "#include \"rimalloc.h\"\n"
            "extern int rust_catch_check(void);\n"
            "int main(void) {\n"
            "  void* p = rimalloc_alloc(128, 64);\n"
            "  if (!p) return 2;\n"
            "  rimalloc_free_sized(p, 128, 64);\n"
            "  return rust_catch_check() == 77 ? 0 : 3;\n"
            "}\n"
        )
        cmd = [
            cc,
            "-std=c11",
            "-I",
            str(ROOT / "include"),
            str(c_src),
            str(staticlib),
            str(rs_lib),
            "-o",
            str(exe),
        ]
        if system == "Linux":
            cmd.extend(["-pthread", "-ldl", "-lm"])
        run(cmd)
        run([str(exe)])


def main() -> int:
    system = platform.system()
    if system not in ("Darwin", "Linux"):
        print(f"skip: symbol hygiene check not implemented for {system}")
        return 0

    check_default_rlib(system)
    c_abi_lib = check_capi_cdylib(system, "c-abi", RIMALLOC_CAPI_EXPORTS, also_staticlib=True)
    smoke_test_c_header(c_abi_lib, system)
    check_staticlib_coexists_with_unwinding_rust(system)

    if system == "Darwin":
        check_capi_cdylib(system, "interpose", RIMALLOC_CAPI_EXPORTS)
    else:
        check_capi_cdylib(
            system,
            "cxx-overrides",
            RIMALLOC_CAPI_EXPORTS | ITANIUM_CXX_EXPORTS,
        )
        check_capi_cdylib(
            system,
            "interpose",
            RIMALLOC_CAPI_EXPORTS | LINUX_LIBC_EXPORTS | ITANIUM_CXX_EXPORTS,
        )

    print(
        f"ok: symbol hygiene verified on {system} "
        f"(default rlib = 0 unmangled exports; c-abi = {len(RIMALLOC_CAPI_EXPORTS)} rimalloc_* exports)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
