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
  *) printf 'Unknown durable interop suite: %s\n' "$language" >&2; exit 2 ;;
esac

log=$(mktemp "${TMPDIR:-/tmp}/parrot-durable.XXXXXXXX")
trap 'rm -f "$log"' EXIT
"$@" test --locked -p parrot --test test_cpp_outbox "${language}_" -- \
  --include-ignored --nocapture --test-threads=2 --format=pretty --color=never | tee "$log"
for name in "${required[@]}"; do
  if ! grep -Fxq "test $name ... ok" "$log"; then
    printf 'Missing durable interop test result: %s\n' "$name" >&2
    exit 1
  fi
done

# Nested peer processes also use libtest. The last summary belongs to the parent.
awk -v minimum="${#required[@]}" '
  /^test result:/ { last=$0 }
  END {
    split(last, fields, " ")
    if (last !~ /^test result: ok\. [0-9]+ passed; 0 failed; 0 ignored; 0 measured; [0-9]+ filtered out;/ || fields[4]+0 < minimum) {
      print "Incomplete durable interop suite: " last > "/dev/stderr"
      exit 1
    }
  }
' "$log"
