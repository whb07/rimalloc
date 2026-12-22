#!/usr/bin/env bash

source "$(dirname "${BASH_SOURCE[0]}")/common.sh"
cd_repo_root

run cargo fmt --all --check
# `cargo fmt` does not reach a module declared inside a macro: check every file.
unformatted=$(find src core/src core/tests -name '*.rs' -print0 | xargs -0 rustfmt --edition 2024 --check -l 2>&1 | sort -u) || true
if [[ -n "$unformatted" ]]; then
  printf 'not formatted:\n%s\n' "$unformatted" >&2
  exit 1
fi
run git diff --check
