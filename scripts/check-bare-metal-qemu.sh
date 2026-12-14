#!/usr/bin/env bash
# Build and boot the bare-metal AArch64 kernel test (`tests/bare_metal_kernel`)
# on QEMU's `virt` machine with a 4 MiB RAM heap and real DAIF IRQ masking.

source "$(dirname "${BASH_SOURCE[0]}")/common.sh"
cd_repo_root

if ! command -v qemu-system-aarch64 >/dev/null 2>&1; then
  echo "qemu-system-aarch64 is required for bare-metal kernel verification" >&2
  exit 1
fi

target="aarch64-unknown-none"
if ! rustup target list --installed | grep -qx "$target"; then
  echo "the $target rustup target is required: rustup target add $target" >&2
  exit 1
fi

manifest="tests/bare_metal_kernel/Cargo.toml"
linker_script="$PWD/tests/bare_metal_kernel/linker.ld"
target_dir="${CARGO_TARGET_DIR:-target}/bare-metal-qemu"

for profile_flag in "" "--release"; do
  profile_name="debug"
  if [[ -n "$profile_flag" ]]; then
    profile_name="release"
  fi

  run env RUSTFLAGS="-C link-arg=-T${linker_script}" \
    cargo build --quiet --manifest-path "$manifest" --target "$target" \
      --target-dir "$target_dir" $profile_flag

  kernel="${target_dir}/${target}/${profile_name}/rimalloc_bare_metal_kernel"
  echo "+ qemu-system-aarch64 ($profile_name): $kernel"
  if ! output="$(
    python3 -c 'import subprocess, sys; sys.exit(subprocess.run(sys.argv[1:], timeout=30).returncode)' \
      qemu-system-aarch64 \
      -machine virt \
      -cpu cortex-a57 \
      -m 32M \
      -nographic \
      -monitor none \
      -semihosting-config enable=on,target=native \
      -kernel "$kernel" </dev/null 2>&1
  )"; then
    printf '%s\n' "$output" >&2
    echo "bare-metal QEMU test failed ($profile_name)" >&2
    exit 1
  fi
  printf '%s\n' "$output"
  if ! printf '%s\n' "$output" | grep -q "OK: rimalloc bare-metal aarch64 kernel test passed"; then
    echo "bare-metal kernel ($profile_name) did not print expected pass banner" >&2
    exit 1
  fi
done

echo "ok: bare-metal aarch64 kernel passed in QEMU (debug and release)"
