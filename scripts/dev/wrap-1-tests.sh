#!/usr/bin/env bash
# The tests of conf/wrap-1 (feedback edge tests and wraparound soaks), for one commit:
#
#   bash scripts/dev/run-at-commits.sh 'bash scripts/dev/wrap-1-tests.sh' <head> <mutation> ...
#
# Runs the test modules the branch added or touched in rtci-rtcp, rtci-interceptor, rtci-srtp
# and rtci-sctp. Exits non-zero when a test fails, or when a group ran no test at all (a filter
# that matches nothing is a failure, not a pass), and prints how many ran.
set -uo pipefail

status=0
total=0
group() {
    local name=$1
    shift
    local log
    log=$(mktemp)
    cargo test "$@" 2>&1 | tee "$log"
    [ "${PIPESTATUS[0]}" -eq 0 ] || status=1
    local ran
    ran=$(grep -Eo '^test result: [a-zA-Z]+\. [0-9]+ passed; [0-9]+ failed' "$log" |
        awk '{s += $4 + $6} END {print s + 0}')
    echo "wrap-1 group $name: $ran tests ran"
    [ "$ran" -gt 0 ] || { echo "wrap-1 group $name: no test ran"; status=1; }
    total=$((total + ran))
    rm -f "$log"
}

group rtcp -p rtci-rtcp --lib -- chunk_limits_test
group interceptor -p rtci-interceptor --lib -- twcc::recorder rfc8888:: rtpfb:: report::receiver_stream gcc::remb
group ntp -p rtci-interceptor --test rtcp_session_ntp_wrap
group srtp -p rtci-srtp --lib -- context::wrap_soak_test
group sctp -p rtci-sctp --lib -- wrap_soak_test

echo "wrap-1: $total tests ran, status $status"
exit "$status"
