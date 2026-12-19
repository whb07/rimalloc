#!/usr/bin/env bash
# Check the allocator against the Lean model by trace replay.
#
# Builds tests/model_trace.rs with `--cfg rimalloc_model_trace`, which records
# every step of the model's page protocol that a run takes, and replays each
# trace through the model with the `replay` executable (formal/Rimalloc/Trace.lean):
#
# * the replayer's self-test, and its normalization check on a short trace;
# * debug runs under several configurations and a release run, which must
#   replay through the page protocol model, the commit model and the
#   page-queue model;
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
# Configurations each debug run is replayed under: arenas committed up front
# (the default here), reserved uncommitted, pages that commit on demand,
# immediate purges, and full pages kept in the full queue rather than
# abandoned.
configs=("" RIMALLOC_ARENA_EAGER_COMMIT=0 RIMALLOC_PAGE_COMMIT_ON_DEMAND=1 RIMALLOC_PURGE_DELAY=0
  RIMALLOC_PAGE_FULL_RETAIN=-1)
# mutant:profile:environment. `abandoned-local-free` changes the slow free
# path, which release builds bypass; debug assertions catch `lost-free-count`
# first; `skip-reconcile` needs pages that commit on demand; `skip-direct-sync`
# leaves a page that joined an empty queue out of the direct cache.
mutants=(abandoned-local-free:debug: lost-free-count:release: skip-reconcile:debug:RIMALLOC_PAGE_COMMIT_ON_DEMAND=1
  skip-direct-sync:debug:)

(cd formal && run lake build replay)
replay_bin="$PWD/formal/.lake/build/bin/replay"
run "$replay_bin" --self-test

# Record one trace. Each build gets its own target directory so the RUSTFLAGS
# of one never reuses another's build. `$3` is an environment for the run.
record() {
  local name="$1" rustflags="$2" envs="$3" build="$4"
  shift 4
  (
    for kv in $envs; do export "${kv?}"; done
    [[ -n "$envs" ]] && printf '+ (with %s)\n' "$envs"
    RUSTFLAGS="$rustflags" CARGO_TARGET_DIR="$target_root/$build" \
      RIMALLOC_MODEL_TRACE_OUT="$target_root/$name.trace" \
      run cargo test --quiet --features std --test model_trace "$@"
  )
}

traces=()
for config in "${configs[@]}"; do
  name="debug${config:+-${config//=/-}}"
  record "$name" '--cfg rimalloc_model_trace' "$config" debug
  traces+=("$name")
done
record release '--cfg rimalloc_model_trace' "" release --release
traces+=(release)

for entry in "${mutants[@]}"; do
  IFS=: read -r mutant profile envs <<<"$entry"
  args=()
  [[ "$profile" == release ]] && args=(--release)
  rm -f "$target_root/$mutant.trace"
  # A broken build may also fail the test; what matters is its trace.
  record "$mutant" "--cfg rimalloc_model_trace --cfg rimalloc_model_trace_mutant=\"$mutant\"" \
    "$envs" "$mutant" ${args[@]+"${args[@]}"} || true
  if [[ ! -s "$target_root/$mutant.trace" ]]; then
    printf 'error: mutant %s wrote no trace\n' "$mutant" >&2
    exit 1
  fi
done

# The replayer's tabulated state must take the same steps as the model's own.
head -n 501 "$target_root/debug.trace" >"$target_root/prefix.trace"

# Each replay takes seconds and is independent of the others: run them all at
# once, then report in order.
pids=()
replay() {
  local name="$1"
  shift
  "$replay_bin" "$@" >"$target_root/$name.replay.log" 2>&1 &
  pids+=($!)
}
printf '+ %s on each trace, in parallel\n' "$replay_bin"
for name in "${traces[@]}"; do
  replay "$name" "$target_root/$name.trace"
done
replay prefix --check-normalize "$target_root/prefix.trace"
for entry in "${mutants[@]}"; do
  replay "${entry%%:*}" "$target_root/${entry%%:*}.trace"
done

status=0
i=0
for name in "${traces[@]}" prefix; do
  if wait "${pids[$i]}"; then
    cat "$target_root/$name.replay.log"
  else
    printf 'error: the %s trace is rejected:\n' "$name" >&2
    cat "$target_root/$name.replay.log" >&2
    status=1
  fi
  i=$((i + 1))
done
for entry in "${mutants[@]}"; do
  IFS=: read -r mutant profile _ <<<"$entry"
  if wait "${pids[$i]}"; then
    printf 'error: the trace of mutant %s replays; replay misses that bug\n' "$mutant" >&2
    status=1
  else
    printf 'mutant %s (%s): rejected, as it must be\n' "$mutant" "$profile"
  fi
  i=$((i + 1))
done
exit "$status"
