# Release Policy

This repository is pre-release at version `0.1.0`.

## Supported Version Policy

`SECURITY.md` is the authoritative supported-version policy. Before the first
published release, security fixes apply to `master`. After releases exist, the
latest published release line receives security patch releases unless release
notes explicitly announce extended support.

## Public Contract

`docs/api-inventory.md` is the authoritative public API inventory and
`docs/api-snapshots/tier-s-u.txt` is the checked API snapshot:

- **Rust library (`rimalloc`):** five core types (`Rimalloc`, `Heap`, `Stats`,
  `Config`, `AllocError`) with `faststrings` as the sole runtime dependency and
  zero unmangled C exports in default `rlib` builds.
- **Freestanding / kernel embedder (`hooks`, `set_platform!`):** present on
  `target_os = "none"` and `--cfg rimalloc_pal="hooks"`.
- **Sealed C ABI (`rimalloc-capi` + `include/rimalloc.h`):** 14 `rimalloc_*`
  symbols under `--features c-abi`, plus platform libc/C++ interposition under
  `--features interpose`.

After any intentional public API change, regenerate and review the snapshot and
update `CHANGELOG.md`:

```sh
scripts/check-api-inventory.py --write-tier-su-snapshot
scripts/check-api-inventory.py
```

## Distribution Model

- **crates.io (`rimalloc`):** the pure `#![no_std]` Rust allocator library,
  validated by `scripts/check-package.sh`.
- **GitHub release assets (`rimalloc-capi`):** built from the tagged checkout
  with `scripts/build-release-artifacts.py`, shipping `include/rimalloc.h`,
  `librimalloc.so` / `librimalloc.dylib` (`c-abi` and `interpose`), preview
  static archives, link metadata, and checksums.

## Release Checklist

Before tagging a release:

1. `scripts/check-local.sh` passes cleanly (formatting, tests, examples, API
   inventory, layer/FFI/strict-type/policy boundaries, feature matrix, Clippy,
   symbol hygiene, docs/doctests, packaging).
2. `scripts/check-hooks-backend.sh`, `scripts/check-bare-metal-qemu.sh`,
   `scripts/check-no-std-consumer.sh`, and `scripts/check-compile-matrix.py`
   pass.
3. Platform consumer checks pass (`scripts/check-release-thread-stress.py`,
   `scripts/check-macos-interpose.py` on macOS, and the Linux release artifact
   consumer/dlopen/`LD_PRELOAD`/C++ scripts and
   `scripts/check-no-unwind-artifact.py` on Linux).
   `scripts/check-release-reproducibility.py` builds the artifacts from two
   clean checkouts of the committed tree and compares their manifests.
4. `CHANGELOG.md` documents all user-visible API, ABI, and behavior changes.
