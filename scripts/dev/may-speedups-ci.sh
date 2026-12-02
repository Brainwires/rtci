#!/usr/bin/env bash
# The tests of feat/may-speedups (P3 MAY candidates: SRTP server preference, late feedback,
# ICE-TCP simultaneous-open reuse), for its mutation bundle:
#
#   bash scripts/dev/run-at-commits.sh 'bash scripts/dev/may-speedups-ci.sh' <head> <mutation> ...
#
# Runs every named test target in the current tree, all of them even when one fails; exits 1
# when any failed.
set -uo pipefail
log=${CARGO_TARGET_DIR:-target}/may-speedups-ci.log
mkdir -p "$(dirname "$log")"
: >"$log"
status=0
one=${log%.log}.one
t() {
    echo "=== cargo test $*"
    cargo test "$@" >"$one" 2>&1
    local rc=$?
    cat "$one" >>"$log"
    grep -E '^test .* FAILED|^failures:|test result|panicked' "$one" || tail -n 20 "$one"
    [ "$rc" -eq 0 ] || status=1
}

# Item 1: SRTP profile chosen by the DTLS server's order.
t -p rtci-dtls --lib --no-fail-fast srtp
t -p rtci --no-fail-fast --test dtls_use_srtp
echo "may-speedups-ci: status $status"
exit $status
