#!/usr/bin/env bash
# Verify a commit without blocking the working tree.
#
#   scripts/verify-commit.sh <commit>   full verification of <commit>
#   scripts/verify-commit.sh --quick    pre-commit check of the working tree
#
# The full run checks <commit> out into a snapshot worktree under
# `target/verify/` and runs its stages in parallel, each with its own log and
# target directory, so edits can go on in the working tree meanwhile. Run it in
# the background; a second run waits for the first. Results are in
# `target/verify/runs/<sha>/summary.txt`.
#
# Stages: lint+test (fmt, clippy, the whole test suite), the repository check
# scripts, cross-target builds, trace and mutant builds, release feature tests,
# hot-path assembly, Miri under Stacked and Tree Borrows, the loom models, and
# trace replay with the Lean build.
#
# Hot-path assembly is compared with the last commit this script passed: the
# release entry points and their two out-of-line helpers must be unchanged
# (set VERIFY_ALLOW_HOT_PATH_CHANGE=1 to report a difference instead of
# failing, when a benchmark is going to decide), and every other function that
# changed is listed.
#
# `--quick` runs format, clippy, the library tests and a `cargo check` of
# every configuration on the working tree itself, in a few minutes.

source "$(dirname "${BASH_SOURCE[0]}")/common.sh"
set +e
cd_repo_root
state="$verify_state"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-6}"

if (($# != 1)); then
  usage "${BASH_SOURCE[0]}"
  exit 2
fi

# stage <name> <command> [<arg>...]: run in the background, record the outcome.
stage() {
  local name=$1
  shift
  (
    start=$(date +%s)
    if "$@" >"$out/$name.log" 2>&1; then result=ok; else result=FAIL; fi
    printf '%-14s %-4s %4ss\n' "$name" "$result" "$(($(date +%s) - start))" >>"$out/summary.txt"
  ) &
}

finish() { # finish <label>
  wait
  sort "$out/summary.txt" -o "$out/summary.txt"
  local verdict=ok
  grep -q FAIL "$out/summary.txt" && verdict=FAIL
  echo "VERIFY $1 $verdict $(($(date +%s) - started))s" >>"$out/summary.txt"
  cat "$out/summary.txt"
  if [[ $verdict != ok ]]; then
    for log in "$out"/*.log; do
      name=$(basename "$log" .log)
      grep -q "^$name  *FAIL" "$out/summary.txt" || continue
      echo "--- $name"
      grep -E '^(error|warning)|FAILED|panicked|Undefined Behavior|DIFFERENT|^FAIL' -A6 "$log" | head -40
    done
    return 1
  fi
}

trace_builds() { # trace_builds <target dir>
  RUSTFLAGS='--cfg rimalloc_model_trace' \
    cargo check -q --features std --tests --target-dir "$1/trace" || return 1
  local mutant
  for mutant in abandoned-local-free lost-free-count skip-reconcile skip-direct-sync; do
    RUSTFLAGS="--cfg rimalloc_model_trace --cfg rimalloc_model_trace_mutant=\"$mutant\"" \
      cargo check -q --features std --tests --target-dir "$1/trace-mutant" || return 1
  done
}

cross_builds() { # cross_builds <target dir>
  cargo check -q --tests --features std --target x86_64-pc-windows-msvc --target-dir "$1/x" || return 1
  cargo check -q -p rimalloc-core --tests --target x86_64-pc-windows-msvc --target-dir "$1/x" || return 1
  cargo check -q -p rimalloc-core --lib --target aarch64-unknown-none --target-dir "$1/x" || return 1
  cargo check -q -p rimalloc-core --lib --target x86_64-unknown-none --target-dir "$1/x" || return 1
  cargo check -q --lib --tests --target x86_64-unknown-linux-gnu --features std,secure,guarded \
    --target-dir "$1/x" || return 1
  cargo check -q -p rimalloc-core --lib --tests --target x86_64-unknown-linux-gnu \
    --features secure,guarded --target-dir "$1/x" || return 1
}

started=$(date +%s)

if [[ $1 == --quick ]]; then
  out="$state/quick"
  rm -rf "$out"
  mkdir -p "$out"
  T="$state/quick-target"
  debug() {
    scripts/check-fmt.sh || return 1
    cargo clippy -q --workspace --all-targets --all-features || return 1
    cargo clippy -q --workspace --all-targets || return 1
    cargo test -q --features std --lib || return 1
    cargo test -q -p rimalloc-core --lib || return 1
  }
  release() {
    cargo check -q --lib --tests --release --features std,secure,guarded || return 1
    cargo check -q --lib --tests --release --features std,guarded || return 1
    cargo check -q --release -p rimalloc-capi --features c-abi || return 1
    cargo check -q --lib --release || return 1
  }
  : >"$out/summary.txt"
  stage debug debug
  stage release release
  stage cross cross_builds "$T"
  stage trace trace_builds "$T"
  finish quick
  exit $?
fi

sha=$(git rev-parse --short "$1") || exit 2
mkdir -p "$state"
until mkdir "$state/lock" 2>/dev/null; do sleep 5; done
trap 'rmdir "$state/lock"' EXIT

wt="$state/wt"
if [[ -e "$wt/.git" ]]; then
  git -C "$wt" checkout -q --detach "$sha" || exit 2
else
  git worktree add -q --detach "$wt" "$sha" || exit 2
fi
out="$state/runs/$sha"
rm -rf "$out"
mkdir -p "$out"
cd "$wt" || exit 2
T="$wt/vtarget" # target directories kept between runs

lint_test() {
  scripts/check-fmt.sh || return 1
  cargo clippy -q --workspace --all-targets --all-features || return 1
  cargo clippy -q --workspace --all-targets || return 1
  cargo test --workspace --all-targets --all-features || return 1
}

check_scripts() {
  local rc=0 script
  for script in "${static_checks[@]}" check-doc-links.py; do
    "scripts/$script" || {
      echo "FAIL $script"
      rc=1
    }
  done
  scripts/unsafe-report.py --summary
  return $rc
}

cross() { # the C ABI release build is the asm stage's
  cross_builds "$T" || return 1
  cargo check -q --lib --release --target-dir "$T/x" || return 1
}

release_features() {
  local features
  for features in secure,guarded guarded; do
    cargo test -q -p rimalloc-core --release --features "$features" --lib --tests --target-dir "$T/rel" || {
      echo "FAIL core release $features"
      return 1
    }
  done
  for features in std,secure,guarded std,guarded; do
    cargo test -q -p rimalloc --release --features "$features" --lib --tests --target-dir "$T/rel" || {
      echo "FAIL release $features"
      return 1
    }
  done
}

# The release entry points and the helpers they call out of line.
hot_path='^_?rimalloc_(alloc|zalloc|free)$|::route_free$|::malloc_generic$'

asm() {
  # This builds the release library and captures its assembly too.
  MIMALLOC_ASM_OUT_DIR="$T/asm" scripts/check-hot-path-assembly.py || return 1
  local lib
  lib=$(sed -n 's/^artifact=//p' "$T/asm/manifest.txt")
  [[ -f $lib ]] || {
    echo "no library in $T/asm/manifest.txt"
    return 1
  }
  cp "$lib" "$out/library"
  if [[ ! -f "$state/last/library" ]]; then
    echo "no earlier verified library to compare with; this one becomes the first"
    return 0
  fi
  echo "--- against the last verified commit ($(cat "$state/last/sha"))"
  scripts/compare-release-assembly.py --hot "$hot_path" "$state/last/library" "$out/library"
  case $? in
    0) ;;
    3)
      echo "hot path DIFFERENT"
      [[ ${VERIFY_ALLOW_HOT_PATH_CHANGE:-0} != 0 ]] || return 1
      ;;
    *) return 1 ;;
  esac
}

miri() { # miri <borrow model>
  MIRI_ONE_RUN=1 MIRI_BORROW_MODEL="$1" CARGO_TARGET_DIR="$T/miri-$1" scripts/check-miri.sh
}
trace_formal() { scripts/check-model-trace.sh && scripts/check-formal.sh; }

: >"$out/summary.txt"
stage lint+test lint_test
stage scripts check_scripts
stage cross cross
stage trace-builds trace_builds "$T"
stage release-feat release_features
stage asm asm
stage miri-stacked miri stacked
stage miri-tree miri tree
stage loom scripts/check-concurrency-models.sh
stage trace+formal trace_formal
if finish "$sha"; then
  mkdir -p "$state/last"
  cp "$out/library" "$state/last/library" && echo "$sha" >"$state/last/sha"
else
  exit 1
fi
