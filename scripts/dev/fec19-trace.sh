#!/usr/bin/env bash
# DIAGNOSTIC (exp/fec-19-timeline-3, not for merge): base against this tree, for the two
# workspace failures whose cause is not yet measured:
#  1. capacity_cap_video_rtc2rtc feedback_inside_the_rtcp_bandwidth_halves_an_estimate_while_only_audio_is_sent:
#     its 100 ms trace (RTC_CAP_TRACE: target, estimate, halves, octets by class, NACK / PLI).
#  2. rtcp_rate_trace_rtc2rtc the_performance_profile_keeps_low_rate_rtcp_inside_five_percent_on_average:
#     every row and the mean.
# Variants on this tree: head; keep_rtx (RTX beside FlexFEC, test world only); engine_no_flexfec
# (no FlexFEC in the default chain at all); flexfec_unseeded (the FlexFEC encoder draws its
# first sequence number and timestamp from rand, not from the seeded RTCP provider).
#
#   bash scripts/dev/fec19-trace.sh <base-commit>
set -uo pipefail
[ $# -eq 1 ] || { sed -n '2,13p' "$0" >&2; exit 2; }
root=$(git rev-parse --show-toplevel)
run() { # <tree> <label> [VAR=1]
    local tree=$1 label=$2
    shift 2
    echo "######## $label"
    (cd "$tree" && env "$@" RTC_CAP_TRACE=1 \
        cargo test --release -p rtci --test capacity_cap_video_rtc2rtc feedback_inside_the_rtcp_bandwidth_halves_an_estimate_while_only_audio_is_sent -- --nocapture \
        2>&1 | grep -E '^(TRACE camera|default lowest|test |thread)' | sed "s/^/$label CAM /")
    (cd "$tree" && env "$@" \
        cargo test --release -p rtci --test rtcp_rate_trace_rtc2rtc the_performance_profile_keeps_low_rate_rtcp_inside_five_percent_on_average -- --nocapture \
        2>&1 | grep -E '24 kbit|RTCP-SHARE|^test |thread' | sed "s/^/$label RTCP /")
}
work=$(mktemp -d "${TMPDIR:-/tmp}/fec19-trace.XXXXXX")
cleanup() { git -C "$root" worktree remove --force "$work/base" >/dev/null 2>&1 || true; rm -rf "$work"; }
trap cleanup EXIT
git -C "$root" cat-file -e "$1^{commit}" 2>/dev/null || git -C "$root" fetch --quiet --no-tags origin "$1"
git -C "$root" worktree add --quiet --detach "$work/base" "$1"
rm -rf "$work/base/tests/capacity_common"
cp -R "$root/tests/capacity_common" "$work/base/tests/capacity_common"
CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$root/target}-base run "$work/base" base
run "$root" head
run "$root" keep_rtx RTC_DIAG_KEEP_RTX=1
run "$root" engine_no_flexfec RTC_DIAG_ENGINE_NO_FLEXFEC=1
run "$root" flexfec_unseeded RTC_DIAG_FLEXFEC_UNSEEDED=1
