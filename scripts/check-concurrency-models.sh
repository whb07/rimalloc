#!/usr/bin/env bash

source "$(dirname "${BASH_SOURCE[0]}")/common.sh"
cd_repo_root

model_filter="allocator::block::concurrency_models"
if [[ "${MIMALLOC_TEST_CONCURRENCY_MODEL_ZERO_MATCH:-0}" == "1" ]]; then
  model_filter="does::not::exist"
fi
printf '+ cargo test --quiet --lib %q -- --list\n' "$model_filter"
model_list="$(cargo test --quiet --lib "$model_filter" -- --list)"
model_count="$(printf '%s\n' "$model_list" | awk '/: test$/ { count++ } END { print count + 0 }')"
if ((model_count == 0)); then
  printf 'error: concurrency model filter %q selected zero tests\n' "$model_filter" >&2
  exit 1
fi

printf 'selected %d concurrency model tests\n' "$model_count"
run env LOOM_MAX_PREEMPTIONS="${LOOM_MAX_PREEMPTIONS:-3}" \
  cargo test --quiet --lib "$model_filter"

# The real bitmap code, built on loom atomics (`--cfg loom`), in its own
# target directory so the cfg never reuses the normal build.
bitmap_filter="internal::bitmap::loom_models"
printf '+ RUSTFLAGS=--cfg loom cargo test --quiet --lib %q -- --list\n' "$bitmap_filter"
bitmap_list="$(RUSTFLAGS='--cfg loom' CARGO_TARGET_DIR=target/loom \
  cargo test --quiet --lib --features std "$bitmap_filter" -- --list)"
bitmap_count="$(printf '%s\n' "$bitmap_list" | awk '/: test$/ { count++ } END { print count + 0 }')"
if ((bitmap_count == 0)); then
  printf 'error: bitmap model filter %q selected zero tests\n' "$bitmap_filter" >&2
  exit 1
fi
printf 'selected %d bitmap model tests\n' "$bitmap_count"
run env RUSTFLAGS='--cfg loom' CARGO_TARGET_DIR=target/loom \
  LOOM_MAX_PREEMPTIONS="${LOOM_MAX_PREEMPTIONS:-3}" \
  cargo test --quiet --lib --features std "$bitmap_filter"
