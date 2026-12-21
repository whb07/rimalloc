#!/usr/bin/env bash

source "$(dirname "${BASH_SOURCE[0]}")/common.sh"
cd_repo_root

# Run the loom models FILTER selects, failing if it selects none:
#   run_models LABEL FILTER [VAR=value...] -- [CARGO_ARG...]
run_models() {
  local label="$1" filter="$2"
  shift 2
  local envs=()
  while [[ "$1" != -- ]]; do
    envs+=("$1")
    shift
  done
  shift
  printf '+ %s cargo test --quiet --lib %s %q -- --list\n' "${envs[*]-}" "$*" "$filter"
  local list count
  list="$(env ${envs[@]+"${envs[@]}"} cargo test --quiet --lib "$@" "$filter" -- --list)"
  count="$(printf '%s\n' "$list" | awk '/: test$/ { count++ } END { print count + 0 }')"
  if ((count == 0)); then
    printf 'error: %s filter %q selected zero tests\n' "$label" "$filter" >&2
    exit 1
  fi
  printf 'selected %d %s tests\n' "$count" "$label"
  run env ${envs[@]+"${envs[@]}"} LOOM_MAX_PREEMPTIONS="${LOOM_MAX_PREEMPTIONS:-3}" \
    cargo test --quiet --lib "$@" "$filter"
}

model_filter="allocator::block::concurrency_models"
if [[ "${MIMALLOC_TEST_CONCURRENCY_MODEL_ZERO_MATCH:-0}" == "1" ]]; then
  model_filter="does::not::exist"
fi
run_models "concurrency model" "$model_filter" -- -p rimalloc-core

# The real bitmap code, built on loom atomics (`--cfg loom`), in its own
# target directory so the cfg never reuses the normal build.
run_models "bitmap model" "internal::bitmap::loom_models" \
  RUSTFLAGS='--cfg loom' CARGO_TARGET_DIR=target/loom -- -p rimalloc-core
