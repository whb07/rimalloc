#!/usr/bin/env bash

set -euo pipefail

repo_root() {
  cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd
}

cd_repo_root() {
  cd "$(repo_root)"
}

run() {
  printf '+'
  printf ' %q' "$@"
  printf '\n'
  "$@"
}

# Print the comment block at the top of script $1, without its `#`s.
usage() {
  awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$1" >&2
}

# Where `scripts/verify-commit.sh` keeps its snapshot worktree and results.
verify_state="${RIMALLOC_VERIFY_DIR:-$(repo_root)/target/verify}"

# The static checks of the repository, which need no build.
static_checks=(check-api-inventory.py check-layer-boundaries.py check-ffi-boundary.py
  check-strict-types.py check-policy-boundaries.py)
