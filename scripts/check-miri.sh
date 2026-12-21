#!/usr/bin/env bash

source "$(dirname "${BASH_SOURCE[0]}")/common.sh"
cd_repo_root

toolchain="${MIRI_TOOLCHAIN:-nightly}"
borrow_model="${MIRI_BORROW_MODEL:-stacked}"

if ! cargo +"${toolchain}" miri --version >/dev/null 2>&1; then
  echo "cargo-miri is not installed for toolchain '${toolchain}'" >&2
  echo "install it with: rustup +${toolchain} component add miri" >&2
  exit 2
fi

effective_miriflags="${MIRIFLAGS:-}"

append_default_miri_flag() {
  local flag="$1"
  case " ${effective_miriflags} " in
    *" ${flag} "*) ;;
    *) effective_miriflags="${flag}${effective_miriflags:+ ${effective_miriflags}}" ;;
  esac
}

if [[ "${MIRI_SYMBOLIC_ALIGNMENT_CHECK:-1}" != "0" ]]; then
  append_default_miri_flag "-Zmiri-symbolic-alignment-check"
fi

if [[ "${MIRI_STRICT_PROVENANCE:-0}" != "0" ]]; then
  append_default_miri_flag "-Zmiri-strict-provenance"
fi

case "${borrow_model}" in
  stacked | "") ;;
  tree | tree-borrows)
    append_default_miri_flag "-Zmiri-tree-borrows"
    ;;
  *)
    echo "unsupported MIRI_BORROW_MODEL='${borrow_model}'" >&2
    echo "supported values: stacked, tree-borrows" >&2
    exit 2
    ;;
esac

export MIRIFLAGS="${effective_miriflags}"

run_miri_crate() {
  local pkg="$1"
  shift
  local cargo_args=()
  while [[ "$1" != "--" ]]; do
    cargo_args+=("$1")
    shift
  done
  shift
  local filters=("$@")

  local test_list ignored_list
  test_list="$(
    env MIRIFLAGS="${MIRIFLAGS}" \
      cargo +"${toolchain}" miri test --quiet -p "${pkg}" ${cargo_args[@]+"${cargo_args[@]}"} --lib -- --list
  )"
  ignored_list="$(
    env MIRIFLAGS="${MIRIFLAGS}" \
      cargo +"${toolchain}" miri test --quiet -p "${pkg}" ${cargo_args[@]+"${cargo_args[@]}"} --lib -- --ignored --list
  )"

  for filter in "${filters[@]}"; do
    local total_count ignored_count selected_count
    total_count="$(
      printf '%s\n' "${test_list}" \
        | awk -v filter="${filter}" 'index($0, filter) && /: test$/ { count++ } END { print count + 0 }'
    )"
    ignored_count="$(
      printf '%s\n' "${ignored_list}" \
        | awk -v filter="${filter}" 'index($0, filter) && /: test$/ { count++ } END { print count + 0 }'
    )"
    selected_count=$((total_count - ignored_count))
    if [[ "${selected_count}" == "0" ]]; then
      printf 'error: Miri filter selected no runnable tests in %s: %s (total=%s, ignored=%s)\n' \
        "${pkg}" "${filter}" "${total_count}" "${ignored_count}" >&2
      exit 1
    fi
    printf 'selected %s runnable Miri tests in %s for %s\n' "${selected_count}" "${pkg}" "${filter}"
    if [[ "${MIRI_ONE_RUN:-0}" == "0" ]]; then
      run env MIRIFLAGS="${MIRIFLAGS}" cargo +"${toolchain}" miri test \
        -p "${pkg}" ${cargo_args[@]+"${cargo_args[@]}"} --lib "${filter}"
    fi
  done

  if [[ "${MIRI_ONE_RUN:-0}" != "0" ]]; then
    run env MIRIFLAGS="${MIRIFLAGS}" cargo +"${toolchain}" miri test \
      -p "${pkg}" ${cargo_args[@]+"${cargo_args[@]}"} --lib -- "${filters[@]}"
  fi
}

if (($# > 0)); then
  run_miri_crate rimalloc-core -- "$@"
else
  core_filters=(
    allocator::arena::model::tests::
    allocator::block::atomic::tests::
    allocator::block::padding::tests::
    allocator::block::tests::
    allocator::end_to_end_tests::
    allocator::free::validation::tests::
    allocator::init::tls::tests::
    allocator::layout::tests::
    allocator::layout_tests::
    allocator::memid::tests::
    allocator::os::tests::prop_good_alloc_size_is_always_multiple_of_page_size
    allocator::page::model::tests::
    allocator::page::queues::tests::
    allocator::page::states::tests::
    allocator::page_map::tests::
    allocator::scalar::tests::
    internal::atomic::tests::
    internal::bitmap::tests::
    internal::intrusive::tests::
    internal::stack_str::tests::
    internal::tests::
    pal::tests::
  )
  run_miri_crate rimalloc-core -- "${core_filters[@]}"
  run_miri_crate rimalloc --features std -- pal::tests::
fi
