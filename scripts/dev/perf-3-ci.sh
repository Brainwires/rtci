#!/usr/bin/env bash
# The tests of conf/perf-3-steady-state (data channel open before the ACK, DCEP outside the
# buffered amount, the SCTP I bit before a SHUTDOWN or a stream reset, VP8 partitions ignored by
# default), for its mutation bundle and its rtci-video gate:
#
#   bash scripts/dev/run-at-commits.sh 'bash scripts/dev/perf-3-ci.sh mut' <head> <mutation> ...
#   bash scripts/dev/perf-3-ci.sh video
#
# `mut`: every named test target in the current tree, all of them even when one fails; exits 1
# when any failed. `video`: `cargo test -p rtci-video --all-features --no-fail-fast` (RTCP and
# media timing reach its capacity tests); on a runner without dav1d / libvpx their tests fail
# with "dlopen failed", which is not this branch's.
set -uo pipefail
group=${1:-mut}
log=${CARGO_TARGET_DIR:-target}/perf-3-ci.log
mkdir -p "$(dirname "$log")"
: >"$log"
status=0
one=${log%.log}.one
t() {
    echo "=== cargo test $*"
    cargo test "$@" >"$one" 2>&1
    local rc=$?
    cat "$one" >>"$log"
    grep -E '^test .* FAILED|^failures:|test result|panicked|dlopen' "$one" || tail -n 20 "$one"
    [ "$rc" -eq 0 ] || status=1
}

case $group in
mut)
    # SCTP: immediate_sack_test, shutdown_test, dcep_accounting_test (all in the lib).
    t -p rtci-sctp --lib --no-fail-fast
    # The peer connection's unit tests: behaviour_profile_test (defaults vs the Rfc column),
    # media_engine_test, the handler's sctp tests.
    t -p rtci --lib --no-fail-fast
    t -p rtci --no-fail-fast --test data_channel_dcep_rtc2rtc --test data_channel_api_rtc2rtc \
        --test data_channel_after_close_rtc2rtc --test vp8_packetization_profile \
        --test sctp_rfc_defaults_rtc2rtc
    ;;
video)
    t -p rtci-video --all-features --no-fail-fast
    ;;
*)
    echo "unknown group $group (mut, video)"
    exit 2
    ;;
esac
echo "perf-3-ci $group: status $status"
exit $status
