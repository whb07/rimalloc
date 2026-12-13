#!/usr/bin/env bash
# PAL_SPEC.md gate G4: a `#![no_std]` binary with its own panic handler links
# rimalloc. With no arguments, builds and runs it for the host; each argument
# is a further target to build for.

source "$(dirname "${BASH_SOURCE[0]}")/common.sh"
cd_repo_root

manifest=tests/no_std_consumer/Cargo.toml
target_dir="${CARGO_TARGET_DIR:-target}/no_std_consumer"

run cargo run --quiet --manifest-path "$manifest" --target-dir "$target_dir"
run cargo run --quiet --release --manifest-path "$manifest" --target-dir "$target_dir"
# The C ABI features add exports, never a panic handler: with them on, the
# consumer's own handler is still the only one.
run cargo run --quiet --manifest-path "$manifest" --target-dir "$target_dir" --features rimalloc/c-abi
run cargo run --quiet --release --manifest-path "$manifest" --target-dir "$target_dir" \
  --features rimalloc/cxx-overrides
for target in "$@"; do
  run cargo build --quiet --manifest-path "$manifest" --target-dir "$target_dir" --target "$target"
  run cargo build --quiet --release --manifest-path "$manifest" --target-dir "$target_dir" --target "$target"
done
echo "ok: no_std consumer links rimalloc"
