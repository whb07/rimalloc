#!/usr/bin/env bash

source "$(dirname "${BASH_SOURCE[0]}")/common.sh"
cd_repo_root

run cargo fmt --all --check
# `cargo fmt` reaches neither a module declared inside a macro nor a package
# outside the workspace: check every tracked file but the webserver benchmark's.
unformatted=$(git ls-files -z '*.rs' ':!benches/webserver' | xargs -0 rustfmt --edition 2024 --check -l 2>&1 | sort -u) || true
if [[ -n "$unformatted" ]]; then
  printf 'not formatted:\n%s\n' "$unformatted" >&2
  exit 1
fi
run git diff --check
