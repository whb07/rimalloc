#!/usr/bin/env bash

source "$(dirname "${BASH_SOURCE[0]}")/common.sh"
cd_repo_root

run scripts/check-fmt.sh
run cargo test --quiet --features std
run cargo check --examples --features std
run scripts/check-api-inventory.py
run scripts/check-layer-boundaries.py
run scripts/check-ffi-boundary.py
run scripts/check-strict-types.py
run scripts/check-policy-boundaries.py
run scripts/check-features.sh
run scripts/check-lints.sh
run scripts/check-symbols.py
run scripts/check-hot-path-assembly.py
if command -v lake >/dev/null 2>&1; then
  run scripts/check-formal.sh
  run scripts/check-model-trace.sh
else
  printf 'SKIPPED formal: lake not installed (scripts/check-formal.sh, scripts/check-model-trace.sh)\n'
fi
run scripts/check-docs.sh
run scripts/check-package.sh
