#!/usr/bin/env bash
# Miri checks envelope allocation, message pool ownership and timer retirement.
# Usage: ./scripts/miri.sh [test_filter]
set -euo pipefail
cd "$(dirname "$0")/.."
if (( $# > 1 )); then
    echo "Usage: $0 [test_filter]" >&2
    exit 2
fi
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
if ! rustup toolchain list | grep -q nightly; then
    echo "需要 nightly 工具链与 miri/rust-src 组件" >&2
    exit 1
fi
export MIRIFLAGS="${MIRIFLAGS:-} -Zmiri-strict-provenance"
miri_command=(cargo +nightly miri test --locked --manifest-path poc/envelope-safety/Cargo.toml --all-targets)
listing="$("${miri_command[@]}" -- --list "$@")"
timer_test=context_tasks::timer_retirement_contracts::pinned_timer_owner_retires_registration_before_disposal
ran=false
if grep -q ': test$' <<< "$listing"; then
    "${miri_command[@]}" -- "$@"
    ran=true
fi
if [[ "$timer_test" == *"${1:-}"* ]]; then
    # This contract uses the real generation registry and its private admission path.
    core_command=(cargo +nightly miri test --locked -p parrot --lib)
    listing="$("${core_command[@]}" -- --exact --list "$timer_test")"
    grep -Fxq "$timer_test: test" <<< "$listing"
    "${core_command[@]}" -- --exact "$timer_test"
    ran=true
fi
if [[ "$ran" == false ]]; then
    echo "ERROR: Miri filter selected no tests" >&2
    exit 1
fi
