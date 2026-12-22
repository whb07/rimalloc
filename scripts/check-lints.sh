#!/usr/bin/env bash

source "$(dirname "${BASH_SOURCE[0]}")/common.sh"
cd_repo_root

lint_flags=(-D warnings)

run cargo test --quiet --lib --features std
run cargo test --quiet -p rimalloc-core --lib
run cargo clippy --all-targets --features std -- "${lint_flags[@]}"
run cargo clippy -p rimalloc-core --all-targets -- "${lint_flags[@]}"
run cargo clippy --benches --features "std bench" -- "${lint_flags[@]}"
run cargo clippy --all-targets --features "guarded secure std bench compare track-valgrind" -- "${lint_flags[@]}"
run cargo clippy --all-targets --features "guarded secure std bench compare track-asan" -- "${lint_flags[@]}"
# The lines above lint the core library as a dependency, not its test targets.
run cargo clippy -p rimalloc-core --all-targets --features "guarded secure track-valgrind" -- "${lint_flags[@]}"
run cargo clippy -p rimalloc-core --all-targets --features "guarded secure track-asan" -- "${lint_flags[@]}"
