#!/usr/bin/env bash

source "$(dirname "${BASH_SOURCE[0]}")/common.sh"
cd_repo_root

check_package_list() {
  local pkg="$1"
  local package_list
  package_list="$(mktemp)"
  run cargo package -p "$pkg" --list --allow-dirty >"$package_list"
  cat "$package_list"

  if grep -E '(^|/)__pycache__/|\.pyc$|\.pyo$' "$package_list" >/dev/null; then
    echo "generated Python cache files must not be packaged ($pkg)" >&2
    rm -f "$package_list"
    exit 1
  fi

  if grep -E '^scripts/' "$package_list" >/dev/null; then
    echo "repo-only scripts must not be packaged ($pkg)" >&2
    rm -f "$package_list"
    exit 1
  fi

  for required in Cargo.toml build.rs; do
    if ! grep -Fx "$required" "$package_list" >/dev/null; then
      echo "required package input is missing ($pkg): $required" >&2
      rm -f "$package_list"
      exit 1
    fi
  done

  rm -f "$package_list"
}

check_package_list rimalloc-core
check_package_list rimalloc

run cargo package -p rimalloc-core -p rimalloc --allow-dirty

version="$(
  cargo metadata --no-deps --format-version 1 |
    python3 -c 'import json, sys; print(next(p["version"] for p in json.load(sys.stdin)["packages"] if p["name"] == "rimalloc"))'
)"
core_crate_file="target/package/rimalloc-core-${version}.crate"
crate_file="target/package/rimalloc-${version}.crate"

if [[ ! -f "$core_crate_file" || ! -f "$crate_file" ]]; then
  echo "expected package artifacts $core_crate_file and $crate_file" >&2
  exit 1
fi

consumer_dir="$(mktemp -d)"
trap 'rm -rf "$consumer_dir"' EXIT

mkdir -p "$consumer_dir/vendor"
tar -xzf "$core_crate_file" -C "$consumer_dir/vendor"
tar -xzf "$crate_file" -C "$consumer_dir/vendor"
core_package_root="$consumer_dir/vendor/rimalloc-core-${version}"
package_root="$consumer_dir/vendor/rimalloc-${version}"

run_rust_consumer() {
  local name="$1"
  local dependency="$2"
  local source="$3"
  local dir="$consumer_dir/$name"

  mkdir -p "$dir/src"
  cat >"$dir/Cargo.toml" <<EOF
[package]
name = "$name"
version = "0.0.0"
edition = "2024"

[dependencies]
rimalloc = { path = "../vendor/rimalloc-${version}"${dependency} }

[patch.crates-io]
rimalloc-core = { path = "../vendor/rimalloc-core-${version}" }
EOF
  printf '%s\n' "$source" >"$dir/src/main.rs"
  run cargo run --quiet --manifest-path "$dir/Cargo.toml"
}

check_rust_library_consumer() {
  local name="$1"
  local dependency="$2"
  local source="$3"
  local dir="$consumer_dir/$name"

  mkdir -p "$dir/src"
  cat >"$dir/Cargo.toml" <<EOF
[package]
name = "$name"
version = "0.0.0"
edition = "2024"

[dependencies]
rimalloc = { path = "../vendor/rimalloc-${version}"${dependency} }

[patch.crates-io]
rimalloc-core = { path = "../vendor/rimalloc-core-${version}" }
EOF
  printf '%s\n' "$source" >"$dir/src/lib.rs"
  run cargo check --quiet --manifest-path "$dir/Cargo.toml"
}

std_consumer='
use core::alloc::Layout;
use rimalloc::{Heap, Rimalloc};

#[global_allocator]
static GLOBAL: Rimalloc = Rimalloc;

fn main() {
    let layout = Layout::from_size_align(64, 8).unwrap();
    let block = Rimalloc.allocate_zeroed(layout).unwrap();
    assert_eq!(block.len(), 64);
    unsafe { Rimalloc.deallocate(block.cast(), layout) };
    let heap = Heap::new().unwrap();
    let _ = heap.allocate(layout).unwrap();
    let value = Box::new(42usize);
    assert_eq!(*value, 42);
}
'

default_consumer='
#![no_std]

use core::alloc::Layout;
use rimalloc::Rimalloc;

pub fn allocate_len() -> Option<usize> {
    let layout = Layout::from_size_align(32, 8).ok()?;
    let block = Rimalloc.allocate_zeroed(layout).ok()?;
    let len = block.len();
    unsafe { Rimalloc.deallocate(block.cast(), layout) };
    Some(len)
}
'

run_rust_consumer \
  rimalloc_package_consumer_std \
  ', features = ["std"]' \
  "$std_consumer"
check_rust_library_consumer \
  rimalloc_package_consumer_default \
  "" \
  "$default_consumer"

run env RUSTDOCFLAGS="--cfg docsrs" cargo doc \
  --quiet \
  --manifest-path "$core_package_root/Cargo.toml" \
  --no-deps

# Check `rimalloc` docs offline via the consumer manifest that patches `rimalloc-core`.
run env RUSTDOCFLAGS="--cfg docsrs" cargo doc \
  --quiet \
  --manifest-path "$consumer_dir/rimalloc_package_consumer_std/Cargo.toml" \
  -p rimalloc \
  --no-deps

if [[ "$(uname -s)" == "Linux" ]]; then
  run python3 scripts/check-package-ffi-consumer.py
else
  printf 'skipping Linux ELF release FFI consumer check on %s\n' "$(uname -s)"
fi
