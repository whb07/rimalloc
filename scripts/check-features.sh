#!/usr/bin/env bash

source "$(dirname "${BASH_SOURCE[0]}")/common.sh"
cd_repo_root

run cargo check -p rimalloc-core --lib --no-default-features
run cargo check -p rimalloc-core --lib --features secure
run cargo check -p rimalloc-core --lib --features guarded
run cargo check -p rimalloc-core --lib --features bench-diagnostics
run cargo check
run cargo check --lib --no-default-features
run cargo check --features std
run cargo check --features secure
run cargo check --features guarded
run cargo check --features compare
run cargo check --features c-abi
run cargo check --features cxx-overrides
run cargo check --features interpose
run cargo check --features track-valgrind
run cargo check --features track-asan
run cargo check --features "secure guarded std"
run cargo check --examples --features std
run cargo check --benches --features bench
run cargo check --benches --features "bench compare"
run cargo test --quiet --features std
run cargo check --features "track-valgrind track-asan"
run cargo build -p rimalloc-capi --features interpose --release

if ! command -v cargo-hack >/dev/null 2>&1; then
  echo "cargo-hack is required for feature powerset validation" >&2
  echo "install it with: cargo install cargo-hack --locked" >&2
  exit 1
fi

run cargo hack check -p rimalloc-core --feature-powerset --exclude-features default --no-dev-deps
run cargo hack check -p rimalloc --feature-powerset --exclude-features bench,compare,default,c-abi,cxx-overrides,interpose --no-dev-deps

# The no-OS backend takes only the pure-Rust features.
for target in x86_64-unknown-none aarch64-unknown-none; do
  if rustup target list --installed | grep -qx "$target"; then
    run cargo hack check -p rimalloc-core --lib --target "$target" --feature-powerset \
      --include-features secure,guarded --no-dev-deps
    run cargo hack check -p rimalloc --lib --target "$target" --feature-powerset \
      --include-features secure,guarded --no-dev-deps
  else
    echo "the $target rustup target is required for the freestanding feature powerset" >&2
    echo "install it with: rustup target add $target" >&2
    exit 1
  fi
done
