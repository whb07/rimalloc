#!/usr/bin/env bash
# PAL_SPEC.md gate G10: the no-OS backend, forced on this host with
# `--cfg mi_pal="hooks"`, passes the library's unit tests on a page-allocator
# embedder and the two embedder integration tests (page allocator, and a fixed
# region with a non-zero address base).

source "$(dirname "${BASH_SOURCE[0]}")/common.sh"
cd_repo_root

export RUSTFLAGS="${RUSTFLAGS:-} --cfg mi_pal=\"hooks\""
target_dir="${CARGO_TARGET_DIR:-target}/hooks"

for profile in "" --release; do
  run cargo test --quiet --target-dir "$target_dir" $profile --features std \
    --lib --test hooks_os_alloc --test hooks_fixed_region --test hooks_context_reuse
done
echo "ok: hooks backend"
