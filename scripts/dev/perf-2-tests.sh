#!/usr/bin/env bash
# The tests of conf/perf-2-faster-dtls-start (no cookie exchange over ICE, the DTLS handshake on
# the first valid pair, DTLS 1.3 records without a length), for its mutation bundle:
#
#   bash scripts/dev/run-at-commits.sh 'bash $GITHUB_WORKSPACE/scripts/dev/perf-2-tests.sh' <head> <mutation> ...
#
# Runs every named test in the current tree (whatever commit is checked out), all of them even
# when one fails, and exits 1 when any failed or when a filter matched no test. The timing
# tests print their counted figures (--nocapture).
set -uo pipefail
log=${CARGO_TARGET_DIR:-target}/perf-2-tests.log
mkdir -p "$(dirname "$log")"
: >"$log"
status=0
one=${log%.log}.one
t() {
    echo "=== cargo test $*"
    cargo test "$@" >"$one" 2>&1
    local rc=$?
    cat "$one" >>"$log"
    grep -E -A2 '^running|^test |test result|panicked|assertion|ClientHellos|connected|client hellos|data before nomination' "$one" || tail -n 20 "$one"
    if grep -q '^running 0 tests' "$one" && ! grep -q '^running [1-9]' "$one"; then
        echo "a filter matched no test: $*"
        status=1
    fi
    [ "$rc" -eq 0 ] || status=1
}

# 1. The cookie exchange (RFC 9147 5.1, RFC 6347 4.2.1).
t -p rtci --test dtls_cookie_exchange_rtc2rtc -- --nocapture
# 2. The handshake on the first valid pair (RFC 8445 12.1, RFC 8842 6), and the first flight's
#    hand-over in the selection form.
t -p rtci --test dtls_start_before_nomination_rtc2rtc -- --nocapture
t -p rtci --test dtls_first_flight_rtc2rtc
# 3. DTLS 1.3 records without a length (RFC 9147 4).
t -p rtci-dtls --lib dtls13::record_length_test::
t -p rtci-dtls --lib dtls13::record_test::
t -p rtci --test sctp_rfc_defaults_rtc2rtc
# The profiles and the settings they govern.
t -p rtci --lib behaviour_profile
t -p rtci --test behaviour_profiles

exit "$status"
