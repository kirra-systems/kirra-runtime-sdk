#!/usr/bin/env bash
# Run the functional tests in parallel. Instant-based governor measurements
# run afterwards, with the same debug profile and workspace feature selection.
set -euo pipefail
timing_suite='wcet_gate::ci_gate_tests::'
cargo test --workspace --locked -- --skip "$timing_suite"

log=$(mktemp)
trap 'rm -f "$log"' EXIT
cargo test --workspace --lib --locked "$timing_suite" -- --test-threads=1 --show-output | tee "$log"
# Libtest exits successfully if a filter matches nothing.
grep -Fqx "test ${timing_suite}regression_deployed_shape_serde_plus_verdict ... ok" "$log"
