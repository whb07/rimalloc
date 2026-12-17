#!/usr/bin/env bash
# Check the Lean model in formal/: every theorem builds, and nothing is assumed.
#
#   scripts/check-formal.sh            lake build + no sorry/admit/axiom + spec tables current
#   scripts/check-formal.sh --explore  also the bounded explorer (its five parts in parallel)

source "$(dirname "${BASH_SOURCE[0]}")/common.sh"
cd_repo_root

explore=0
for arg in "$@"; do
  case "$arg" in
    --explore) explore=1 ;;
    *)
      printf 'usage: %s [--explore]\n' "$0" >&2
      exit 2
      ;;
  esac
done

if ! command -v lake >/dev/null 2>&1; then
  printf 'error: lake not found; install the toolchain in formal/lean-toolchain with elan\n' >&2
  exit 1
fi

cd formal
run lake build
run lake build explore replay tables

# A proof that relies on `sorry`, `admit` or a new `axiom` proves nothing.
if grep -rnwE 'sorry|admit|axiom' --include='*.lean' Rimalloc Rimalloc.lean; then
  printf 'error: formal/ uses sorry, admit or axiom (listed above)\n' >&2
  exit 1
fi

# src/allocator/spec_tables.txt holds what the proved arithmetic computes, for
# src/allocator/spec_tables_tests.rs to compare with the Rust functions.
tables="$(mktemp)"
run lake exe tables "$tables"
if ! cmp -s "$tables" ../src/allocator/spec_tables.txt; then
  { diff ../src/allocator/spec_tables.txt "$tables" || true; } | head -20 >&2
  rm -f "$tables"
  printf 'error: src/allocator/spec_tables.txt is stale; run: (cd formal && lake exe tables ../src/allocator/spec_tables.txt)
' >&2
  exit 1
fi
rm -f "$tables"

if ((explore)); then
  core_log="$(mktemp)"
  heap_log="$(mktemp)"
  commit_log="$(mktemp)"
  bitmap_log="$(mktemp)"
  lifecycle_log="$(mktemp)"
  trap 'rm -f "$core_log" "$heap_log" "$commit_log" "$bitmap_log" "$lifecycle_log"' EXIT
  printf '+ lake exe explore --core-only & --heap-only & --commit-only & --bitmap-only & --lifecycle-only\n'
  lake exe explore --core-only >"$core_log" 2>&1 &
  core_pid=$!
  lake exe explore --heap-only >"$heap_log" 2>&1 &
  heap_pid=$!
  lake exe explore --commit-only >"$commit_log" 2>&1 &
  commit_pid=$!
  lake exe explore --bitmap-only >"$bitmap_log" 2>&1 &
  bitmap_pid=$!
  lake exe explore --lifecycle-only >"$lifecycle_log" 2>&1 &
  lifecycle_pid=$!
  status=0
  wait "$core_pid" || status=1
  wait "$heap_pid" || status=1
  wait "$commit_pid" || status=1
  wait "$bitmap_pid" || status=1
  wait "$lifecycle_pid" || status=1
  # One line per check; the traces under each are left in the full logs.
  grep -hE '^\s*\[' "$core_log" "$heap_log" "$commit_log" "$bitmap_log" "$lifecycle_log"
  if ((status)); then
    printf 'error: the explorer failed; full logs:\n' >&2
    cat "$core_log" "$heap_log" "$commit_log" "$bitmap_log" "$lifecycle_log" >&2
    exit 1
  fi
fi
