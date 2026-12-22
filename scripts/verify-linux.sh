#!/usr/bin/env bash
# Run the Linux checks for the commit `scripts/verify-commit.sh` last checked
# out, in Docker, from a machine that is not Linux.
#
#   scripts/verify-linux.sh <arm64|amd64>
#
# It copies the snapshot worktree (`target/verify/wt`), not the working tree,
# and runs: the test suite, the release `secure,guarded` test suite, and the
# release artifacts with their dlopen, LD_PRELOAD, consumer and C++ checks.
# The x86-64 release interposition assembly hard-codes field offsets and only
# builds here, so a commit that changes the layout of `Page` or `ThreadHeap`
# needs the amd64 run.
#
# Each architecture keeps its toolchain and target directory in Docker volumes
# (`rimalloc-*-<arch>`). Run the two architectures one after the other: two
# release builds at once run the Docker VM out of memory. On amd64 under
# emulation, timings mean nothing.

source "$(dirname "${BASH_SOURCE[0]}")/common.sh"
cd_repo_root
set +e

arch="${1:-}"
case "$arch" in
  arm64 | amd64) ;;
  *)
    usage "${BASH_SOURCE[0]}"
    exit 2
    ;;
esac

state="$verify_state"
wt="$state/wt"
[[ -e "$wt/.git" ]] || {
  echo "no snapshot at $wt: run scripts/verify-commit.sh <commit> first" >&2
  exit 2
}
sha=$(git -C "$wt" rev-parse --short HEAD) || exit 2
src="$state/linux-src"
mkdir -p "$src"
rsync -a --delete --exclude target --exclude vtarget --exclude .git --exclude 'mimalloc-*' \
  "$wt/" "$src/"
# One target volume serves every snapshot: make each copy newer than the last
# build, or cargo may take the previous snapshot's artifacts as fresh.
find "$src" -name '*.rs' -exec touch {} +

toolchain=$(sed -n 's/^channel = "\(.*\)"$/\1/p' "$wt/rust-toolchain.toml")
[[ -n "$toolchain" ]] || {
  echo "no toolchain channel in $wt/rust-toolchain.toml" >&2
  exit 2
}
echo "linux/$arch at $sha"
docker run --rm --platform "linux/$arch" \
  -v "$src":/work -w /work \
  -v rimalloc-cargo-registry:/usr/local/cargo/registry \
  -v "rimalloc-cargo-bin-$arch":/usr/local/cargo/bin \
  -v "rimalloc-rustup-$arch":/usr/local/rustup \
  -v "rimalloc-target-$arch":/work/target \
  "rust:$toolchain" bash -c '
    set -u
    # The release scripts record the commit, so the copy needs one.
    git config --global --add safe.directory /work
    git config --global user.email verify@localhost
    git config --global user.name verify
    rm -rf .git && git init -q && git add -A && git commit -q -m snapshot
    rc=0
    step() {
      echo "== $*"
      "$@" > /tmp/step.log 2>&1
      local code=$?
      grep -E "^test result|panicked|FAILED|^error|^ok:" /tmp/step.log | sort | uniq -c | tail -12
      echo "rc=$code"
      [[ $code == 0 ]] || { rc=1; tail -30 /tmp/step.log; }
    }
    step cargo test -p rimalloc-core --lib --tests
    step cargo test -p rimalloc-core --release --features secure,guarded --lib --tests
    step cargo test -p rimalloc --features std --lib --tests
    step cargo test -p rimalloc --release --features std,secure,guarded --lib --tests
    step scripts/check-symbols.py
    step scripts/build-release-artifacts.py
    export RIMALLOC_REUSE_RELEASE_ARTIFACTS=1
    step scripts/check-release-dlopen.py
    step scripts/check-release-ld-preload.py
    step scripts/check-release-artifact-consumer.py
    step scripts/check-release-cxx-artifacts.py
    rm -rf .git
    exit $rc
  '
code=$?
echo "LINUX $arch $sha $([[ $code == 0 ]] && echo ok || echo FAIL)"
exit $code
