#!/usr/bin/env bash

source "$(dirname "${BASH_SOURCE[0]}")/common.sh"
cd_repo_root

run scripts/check-fmt.sh
run cargo test --quiet --features std
run cargo test --quiet -p rimalloc-core --lib --tests
run cargo check --examples --features std
for check in "${static_checks[@]}"; do
  run "scripts/$check"
done
run scripts/check-features.sh
run scripts/check-lints.sh
run scripts/check-symbols.py
run scripts/check-hot-path-assembly.py
run python3 -m unittest discover -s benchmarks -p 'test_*.py'
if command -v lake >/dev/null 2>&1; then
  run scripts/check-formal.sh
  run scripts/check-model-trace.sh
else
  printf 'SKIPPED formal: lake not installed (scripts/check-formal.sh, scripts/check-model-trace.sh)\n'
fi
run scripts/check-docs.sh
run scripts/check-package.sh
