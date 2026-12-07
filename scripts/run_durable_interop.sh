#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
set -euo pipefail

language=$1
shift
case "$language" in
  erlang) required=(
    erlang_outbox_replays_after_both_processes_exit
    cpp_inbox::erlang_inbox_keeps_business_state_and_sequence_after_lost_receipt
    cpp_inbox::erlang_inbox_replays_admitted_transition_during_open
  ) ;;
  jvm) required=(
    jvm_outbox_replays_after_both_processes_exit
    cpp_inbox::jvm_inbox_keeps_business_state_and_sequence_after_lost_receipt
    cpp_inbox::jvm_traced_inbox_reconciles_callback_spans_with_reopened_state
    cpp_inbox::jvm_traced_inbox_resumes_admitted_transaction_during_open
  ) ;;
  python) required=(
    python_outbox_replays_after_both_processes_exit
    cpp_inbox::python_inbox_keeps_business_state_and_sequence_after_lost_receipt
    cpp_inbox::python_inbox_replays_admitted_transaction_before_open_returns
  ) ;;
  *) printf 'Unknown durable interop suite: %s\n' "$language" >&2; exit 2 ;;
esac

"$@" test --locked -p parrot --test test_cpp_outbox "${language}_" -- \
  --include-ignored --test-threads=2 --format=pretty --color=never --show-output | \
  python3 "$(dirname "$0")/require_libtest_cases.py" "${required[@]}"
