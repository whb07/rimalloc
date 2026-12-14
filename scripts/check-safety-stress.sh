#!/usr/bin/env bash

source "$(dirname "${BASH_SOURCE[0]}")/common.sh"
cd_repo_root

run cargo test --quiet --features std --test allocation_boundary_cases
run cargo test --quiet --features std --test oversize_allocations
run cargo test --quiet --features std --test property_alloc_sequences
run cargo test --quiet --features std --test property_regression
run cargo test --quiet --features std --test fuzz_alloc_sequences
run cargo test --quiet --features std --test thread_lifecycle
run cargo test --quiet --features std --test thread_stats_regression
run cargo test --quiet --features std --test fork_safety
run scripts/check-fuzz-smoke.sh
run scripts/check-concurrency-models.sh
