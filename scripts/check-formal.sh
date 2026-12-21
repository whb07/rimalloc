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
run lake build Rimalloc explore replay tables
bin=.lake/build/bin

# A proof that relies on `sorry`, `admit` or a new `axiom` proves nothing.
if grep -rnwE 'sorry|admit|axiom' --include='*.lean' Rimalloc Rimalloc.lean; then
  printf 'error: formal/ uses sorry, admit or axiom (listed above)\n' >&2
  exit 1
fi

# core/src/allocator/spec_tables.txt holds what the proved arithmetic computes, for
# core/src/allocator/spec_tables_tests.rs to compare with the Rust functions.
tables="$(mktemp)"
run "$bin/tables" "$tables"
if ! cmp -s "$tables" ../core/src/allocator/spec_tables.txt; then
  { diff ../core/src/allocator/spec_tables.txt "$tables" || true; } | head -20 >&2
  rm -f "$tables"
  printf 'error: core/src/allocator/spec_tables.txt is stale; run: (cd formal && lake exe tables ../core/src/allocator/spec_tables.txt)\n' >&2
  exit 1
fi
rm -f "$tables"

if ((explore)); then
  parts=(core heap commit bitmap lifecycle access)
  logs=()
  pids=()
  trap 'rm -f ${logs[@]+"${logs[@]}"}' EXIT
  printf '+ %s/explore --PART-only, in parallel for PART in: %s\n' "$bin" "${parts[*]}"
  for part in "${parts[@]}"; do
    log="$(mktemp)"
    logs+=("$log")
    "$bin/explore" "--$part-only" >"$log" 2>&1 &
    pids+=($!)
  done
  status=0
  for pid in "${pids[@]}"; do
    wait "$pid" || status=1
  done
  # One line per check; the traces under each are left in the full logs.
  grep -hE '^\s*\[' "${logs[@]}"
  if ((status)); then
    printf 'error: the explorer failed; full logs:\n' >&2
    cat "${logs[@]}" >&2
    exit 1
  fi
fi
