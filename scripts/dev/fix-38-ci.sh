#!/usr/bin/env bash
# fix-38 (rtci-video's capacity-cap call pauses at the cap since truth-3 merged): CI groups.
#
#   scripts/dev/fix-38-ci.sh <group> [probe sha]
#
# Groups:
#   cause  the test at truth-3's commit before the SDES change (14914bda4), at the change
#          (652362cc5), at this head, and at the probe (this head with SDES identifiers in
#          every report again): which change makes the source pause
#   one    the test alone at this head, with its output
#   video  every rtci-video test with every feature (the cargo workflow's job; a branch gate)
#   ws     the whole workspace
set -uo pipefail
t='cargo test -q -p rtci-video --all-features --test send_rtc2rtc video_keeps_playing_through_a_capacity_cap'
case "${1:-}" in
cause)
    scripts/dev/run-at-commits.sh "$t -- --nocapture" 14914bda4ae10b0198fbc462883b9cb557250e3a \
        652362cc55dc8f8685289a171c9de557cfc2bc92 "$(git rev-parse HEAD)" "$2"
    for f in target/run-at-commits-out/*.log; do echo "== $f"; grep -E 'MEASURE cap |panicked|not paused' "$f" | cut -c1-3000; done
    ;;
one)
    $t -- --nocapture > o.log 2>&1; r=$?
    grep -E 'MEASURE|panicked|not paused|test result' o.log | cut -c1-4000
    echo "one=$r"; exit $r
    ;;
video)
    cargo test -p rtci-video --all-features --no-fail-fast > v.log 2>&1; r=$?
    grep -E '^test .*FAILED|panicked at|^test result' -A2 v.log | head -80
    echo "video=$r"; exit $r
    ;;
ws)
    cargo test --workspace --no-fail-fast > w.log 2>&1; r=$?
    grep -E '^test .*FAILED|panicked at' -A3 w.log | head -80
    echo "ws=$r"; exit $r
    ;;
*) sed -n '2,13p' "$0" >&2; exit 2 ;;
esac
