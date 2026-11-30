#!/usr/bin/env bash
# The rtci-sctp peer-misbehaviour tests of conf/sctp-33 (test audit package 5), for the
# mutation bundle: `scripts/dev/run-at-commits.sh 'bash scripts/dev/sctp-33-tests.sh' <shas>`.
# Passes when every one of them ran and passed. Fails when one fails, and also when fewer ran
# than there are (a filter that matches nothing must not pass).
set -uo pipefail
expected=27
out=$(mktemp)
timeout 2400 cargo test -p rtci-sctp --lib -- \
    forward_tsn_unseen_stream_test:: sack_validation_test:: handshake_retransmission_test:: \
    etsi_purposes_test:: pr_sctp_misbehaviour_test:: 2>&1 | tee "$out"
status=${PIPESTATUS[0]}
ran=$(sed -nE 's/^test result: [A-Za-z]+\. ([0-9]+) passed; ([0-9]+) failed.*/\1 \2/p' "$out" |
    awk '{ n += $1 + $2 } END { print n + 0 }')
grep -E '^test .* \.\.\. FAILED$' "$out" || true
rm -f "$out"
echo "sctp-33: $ran of $expected tests ran, cargo exit $status"
if [ "$status" -ne 0 ]; then
    exit "$status"
fi
if [ "$ran" -lt "$expected" ]; then
    echo "sctp-33: fewer tests ran than expected" >&2
    exit 3
fi
