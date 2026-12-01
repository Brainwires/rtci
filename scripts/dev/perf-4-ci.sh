#!/usr/bin/env bash
# The tests of conf/perf-4-ice-pool-turn (the ICE candidate pool, unpadded ChannelData over
# UDP), for its mutation bundle:
#
#   bash scripts/dev/run-at-commits.sh 'bash scripts/dev/perf-4-ci.sh' <head> <mutation> ...
#
# Runs every named test target in the current tree, all of them even when one fails; exits 1
# when any failed. --nocapture: the pool's measurement prints its virtual-time figures.
set -uo pipefail
log=${CARGO_TARGET_DIR:-target}/perf-4-ci.log
mkdir -p "$(dirname "$log")"
: >"$log"
status=0
one=${log%.log}.one
t() {
    echo "=== cargo test $*"
    cargo test "$@" >"$one" 2>&1
    local rc=$?
    cat "$one" >>"$log"
    grep -E '^test .* FAILED|^failures:|test result|panicked|candidate pool, rtt' "$one" || tail -n 20 "$one"
    [ "$rc" -eq 0 ] || status=1
}

t -p rtci --no-fail-fast --test ice_candidate_pool --test early_candidates \
    --test set_configuration_needs_ice_restart --test webrtc_pc_signaling_clauses \
    --test jsep_rfc9429_rows --test turn_udp -- --nocapture
t -p rtci --lib --no-fail-fast set_configuration_test
t -p rtci-turn --lib --no-fail-fast
t -p rtci-ice --lib --no-fail-fast
echo "perf-4-ci: status $status"
exit $status
