#!/usr/bin/env bash
# Check the allocator against the Lean model by trace replay.
#
# Builds tests/model_trace.rs with `--cfg rimalloc_model_trace`, which records
# every step of the model's page protocol that a run takes, and replays each
# trace through the model with `lake exe replay` (formal/Rimalloc/Trace.lean):
#
# * the replayer's self-test, and its normalization check on a short trace;
# * debug and release runs, which must replay;
# * deliberately broken builds (`rimalloc_model_trace_mutant`), whose traces
#   must be rejected. Each runs in the profile where its bug is reached and
#   not first stopped by rimalloc's own debug assertions.

source "$(dirname "${BASH_SOURCE[0]}")/common.sh"
cd_repo_root

if ! command -v lake >/dev/null 2>&1; then
  printf 'error: lake not found; install the toolchain in formal/lean-toolchain with elan\n' >&2
  exit 1
fi

target_root="${CARGO_TARGET_DIR:-target}/model-trace"
mkdir -p "$target_root"
target_root="$(cd "$target_root" && pwd)"
# mutant:profile. `abandoned-local-free` changes the slow free path, which
# release builds bypass; debug assertions catch `lost-free-count` first.
mutants=(abandoned-local-free:debug lost-free-count:release)

(cd formal && run lake build replay && run lake exe replay --self-test)

# Record one trace. Each configuration gets its own target directory so the
# RUSTFLAGS of one never reuses another's build.
record() {
  local name="$1" rustflags="$2"
  shift 2
  RUSTFLAGS="$rustflags" CARGO_TARGET_DIR="$target_root/$name" \
    RIMALLOC_MODEL_TRACE_OUT="$target_root/$name.trace" \
    run cargo test --quiet --features std --test model_trace "$@"
}

replay() {
  (cd formal && run lake exe replay "$@")
}

for profile in debug release; do
  args=()
  [[ "$profile" == release ]] && args=(--release)
  record "$profile" '--cfg rimalloc_model_trace' ${args[@]+"${args[@]}"}
  replay "$target_root/$profile.trace"
done

# The replayer's tabulated state must take the same steps as the model's own.
head -n 501 "$target_root/debug.trace" >"$target_root/prefix.trace"
replay --check-normalize "$target_root/prefix.trace"

for entry in "${mutants[@]}"; do
  mutant="${entry%%:*}"
  profile="${entry##*:}"
  args=()
  [[ "$profile" == release ]] && args=(--release)
  rm -f "$target_root/$mutant.trace"
  # A broken build may also fail the test; what matters is its trace.
  record "$mutant" "--cfg rimalloc_model_trace --cfg rimalloc_model_trace_mutant=\"$mutant\"" \
    ${args[@]+"${args[@]}"} || true
  if [[ ! -s "$target_root/$mutant.trace" ]]; then
    printf 'error: mutant %s wrote no trace\n' "$mutant" >&2
    exit 1
  fi
  if replay "$target_root/$mutant.trace"; then
    printf 'error: the trace of mutant %s replays; replay misses that bug\n' "$mutant" >&2
    exit 1
  fi
  printf 'mutant %s (%s): rejected, as it must be\n' "$mutant" "$profile"
done
