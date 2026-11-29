#!/usr/bin/env bash
# DIAGNOSTIC (exp/fec-19-timeline, not for merge): the 100 ms timeline of one seed of
# cap/nopacer/gap300/up/q100/rl0 and of the default chain's open-link climb, on a base tree and
# on this tree under toggles, so the FlexFEC default's regression is isolated by A/B.
#
#   bash scripts/dev/fec19-timeline.sh <base-commit>
#
# Each trace line: the caller's target, estimate (and its halves), the callee's estimate, the
# uplink queue and drops, then after "|": availableOutgoingBitrate, the caller's cumulative
# octets by class written at the wire-most slot (audio, video, RTX repairs, RTX padding,
# FlexFEC R=1, FlexFEC parity, retransmissions under the media SSRC, probe-marked) and what it
# read (sequence numbers NACKed, PLI/FIR). Variants on this tree: the default; KEEP_RTX (the
# answer keeps RTX beside FlexFEC: RFC 8627 1.1.7 broken for the experiment); NO_PROBE_FILL
# (FlexFEC never fills a cluster); FEC_TARGET_OFF (the encoder's target reservation off);
# NO_R1 (repairs under the media SSRC); NO_FLEXFEC (video_flexfec off: the base's form here).
set -uo pipefail
[ $# -eq 1 ] || { sed -n '2,15p' "$0" >&2; exit 2; }
root=$(git rev-parse --show-toplevel)
out=${TIMELINE_OUT:-$root/target/fec19-timeline}
mkdir -p "$out"

run() { # <tree> <label> [VAR=1]
    local tree=$1 label=$2
    shift 2
    echo "######## $label"
    (cd "$tree" && env "$@" RTC_INSTR_CELLS=cap/nopacer/gap300/up/q100/rl0 RTC_INSTR_SEEDS=1-1 \
        RTC_INSTR_TRACE=1 RTC_INSTR_THREADS=1 \
        cargo test --release -p rtci --test capacity_instrument -- --ignored --nocapture --exact measure \
        2>&1 | grep -E '^(ITRACE|IROW)' | sed "s/^/$label /") | tee "$out/$label-cap.log"
    (cd "$tree" && env "$@" RTC_CAP_TRACE=1 \
        cargo test --release -p rtci --test capacity_cap_video_rtc2rtc the_estimate_climbs_on_an_open_link_in_the_default_chain -- --nocapture \
        2>&1 | grep -E '^(TRACE open link Default seed 1 |open link, default chain|test )' | sed "s/^/$label /") | tee "$out/$label-open.log"
}

work=$(mktemp -d "${TMPDIR:-/tmp}/fec19-timeline.XXXXXX")
cleanup() { git -C "$root" worktree remove --force "$work/base" >/dev/null 2>&1 || true; rm -rf "$work"; }
trap cleanup EXIT
git -C "$root" cat-file -e "$1^{commit}" 2>/dev/null || git -C "$root" fetch --quiet --no-tags origin "$1"
git -C "$root" worktree add --quiet --detach "$work/base" "$1"
rm -rf "$work/base/tests/capacity_common"
cp -R "$root/tests/capacity_common" "$work/base/tests/capacity_common"
cp "$root/tests/capacity_instrument.rs" "$root/tests/capacity_cap_video_rtc2rtc.rs" "$work/base/tests/"
mkdir -p "$work/base/tests/fixtures"
cp "$root/tests/fixtures/capacity-instrument-baseline.tsv" "$work/base/tests/fixtures/"

CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$root/target}-base run "$work/base" base
run "$root" head
run "$root" keep_rtx RTC_DIAG_KEEP_RTX=1
run "$root" no_probe_fill RTC_DIAG_NO_PROBE_FILL=1
run "$root" fec_target_off RTC_DIAG_FEC_TARGET_OFF=1
run "$root" no_r1 RTC_DIAG_NO_R1=1
run "$root" no_flexfec RTC_DIAG_NO_FLEXFEC=1
echo "######## IROW summary"
grep -h IROW "$out"/*-cap.log
