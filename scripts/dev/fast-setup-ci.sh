#!/usr/bin/env bash
# The tests of feat/fast-setup-* (P2, faster connection setup), for their mutation bundles:
#
#   bash scripts/dev/run-at-commits.sh 'bash scripts/dev/fast-setup-ci.sh <group>' <head> <mutation> ...
#
# Groups: `cookie` (feat/fast-setup-1: the DTLS server's cookie exchange over ICE), `relayed`
# (feat/fast-setup-2: no data on a relayed pair before the selection), `preselect`
# (feat/fast-setup-3: data before the selection by default, the W3C selected pair).
# Runs every named test target of the group in the current tree, all of them even when one
# fails; exits 1 when any failed. --nocapture: the tests print their virtual-time figures,
# which the ledger rows quote.
set -uo pipefail
group=${1:-}
log=${CARGO_TARGET_DIR:-target}/fast-setup-ci.log
mkdir -p "$(dirname "$log")"
: >"$log"
status=0
one=${log%.log}.one
t() {
    echo "=== cargo test $*"
    cargo test "$@" >"$one" 2>&1
    local rc=$?
    cat "$one" >>"$log"
    grep -E '^test .* FAILED|^failures:|test result|panicked|from the offer|saved ' "$one" || tail -n 20 "$one"
    [ "$rc" -eq 0 ] || status=1
}

case "$group" in
cookie)
    t -p rtci --no-fail-fast --test dtls_cookie_exchange_rtc2rtc --test dtls_early_client_hello \
        --test dtls_first_flight_rtc2rtc --test behaviour_profiles --test srtp_rekeying_glare_rtc2rtc \
        --test rtcp_rate_trace_rtc2rtc -- --nocapture
    t -p rtci --lib --no-fail-fast behaviour_profile
    ;;
relayed)
    t -p rtci-ice --lib --no-fail-fast agent::
    t -p rtci --no-fail-fast --test turn_udp --test lossy_link_rtc2rtc --test behaviour_profiles
    ;;
preselect)
    t -p rtci --no-fail-fast --test ice_data_before_selection_rtc2rtc --test jsep_selected_pair_sdp \
        --test states_events_rtc2rtc --test dtls_first_flight_rtc2rtc --test lossy_link_rtc2rtc \
        --test srtp_rekeying_glare_rtc2rtc --test ice_candidate_pairs_rtc2rtc --test ice_tcp_rtc2rtc \
        -- --nocapture
    t -p rtci --lib --no-fail-fast srflx::tests::the_binding_connection_stays_open_until_ice_has_completed
    t -p rtci-ice --lib --no-fail-fast agent::
    ;;
*)
    echo "fast-setup-ci: unknown group '$group'" >&2
    exit 2
    ;;
esac
echo "fast-setup-ci $group: status $status"
exit $status
