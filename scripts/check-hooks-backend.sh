#!/usr/bin/env bash
# PAL_SPEC.md gate G10: the no-OS backend, forced on this host with
# `--cfg mi_pal="hooks"`, passes the library's unit tests on a page-allocator
# embedder and the five embedder integration tests (page allocator, fixed
# regions, edge cases, context reuse, and main-heap ownership).

source "$(dirname "${BASH_SOURCE[0]}")/common.sh"
cd_repo_root

export RUSTFLAGS="${RUSTFLAGS:-} --cfg mi_pal=\"hooks\""
target_dir="${CARGO_TARGET_DIR:-target}/hooks"

tests=(hooks_os_alloc hooks_fixed_region hooks_fixed_region_edges hooks_context_reuse
  hooks_main_heap_owner hooks_kernel_features hooks_decommit)

for profile in "" --release; do
  run cargo test --quiet --target-dir "$target_dir" $profile --features std \
    --lib "${tests[@]/#/--test=}"
  # Each of these files is empty unless the backend was really selected.
  for test in "${tests[@]}"; do
    if ! cargo test --quiet --target-dir "$target_dir" $profile --features std \
      --test "$test" -- --list | grep -q ': test$'; then
      echo "$test ran no tests: the hooks backend was not selected" >&2
      exit 1
    fi
  done
done
echo "ok: hooks backend"
