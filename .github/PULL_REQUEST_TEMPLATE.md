## Summary

## Compatibility Surface

- [ ] Safe Rust API (`Rimalloc`, `Heap`, `Stats`, `Config`, `AllocError`)
- [ ] `hooks` embedder interface (`hooks::Platform`, `set_platform!`)
- [ ] C ABI (`include/rimalloc.h`, `rimalloc-capi`)
- [ ] Internal-only

## Safety

- [ ] No new unsafe assumptions
- [ ] Updated `docs/unsafe-audit.md`
- [ ] Unsafe reviewer needed

## Verification

- [ ] `scripts/check-fmt.sh`
- [ ] `cargo test --quiet`
- [ ] `scripts/check-features.sh`
- [ ] `scripts/check-lints.sh`
- [ ] `scripts/check-symbols.py`
- [ ] `scripts/check-package.sh`

## Benchmarks

- [ ] Not performance-sensitive
- [ ] Benchmark smoke run attached
- [ ] Full benchmark report attached
