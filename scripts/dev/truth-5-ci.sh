#!/usr/bin/env bash
# The CI of conf/truth-5-unchecked-w3c-media (the n/a rows of the W3C and media groups):
#
#   bash scripts/dev/truth-5-ci.sh media        # the mutation bundle of the media rows
#   bash scripts/dev/truth-5-ci.sh media2       # the second media bundle (ECN group, TMMBR sets)
#   bash scripts/dev/truth-5-ci.sh w3c          # the W3C bundle
#   bash scripts/dev/truth-5-ci.sh tests-media  # the media rows' tests in the current tree
#
# A bundle group runs its tests at the branch head and at each mutation commit through
# scripts/dev/run-at-commits.sh and prints its VERDICT lines and the tests that failed. The head
# must pass; each mutation must fail the test its row names.
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)

tests() {
    local log=${CARGO_TARGET_DIR:-target}/truth-5-tests.log one status=0
    mkdir -p "$(dirname "$log")"
    : >"$log"
    one=${log%.log}.one
    t() {
        echo "=== cargo test $*"
        cargo test "$@" >"$one" 2>&1
        local rc=$?
        cat "$one" >>"$log"
        grep -E '^running|^test |test result|panicked' "$one" || tail -n 20 "$one"
        [ "$rc" -eq 0 ] || status=1
    }
    case "$1" in
    media)
        # RFC8108-5.4.2-3, RFC4588-4-5 (with the regression guards of the same mechanisms)
        t -p rtci-interceptor --test rtcp_session_feedback several_remote_ssrcs_of_one_cname_are_one_point_to_point_peer
        t -p rtci-interceptor --test rtcp_session_feedback early_feedback_is_dithered_in_a_multiparty_session
        t -p rtci-interceptor --test rtcp_session_reports a_media_ssrc_moved_by_a_collision_says_bye_and_its_rtx_ssrc_does_not
        t -p rtci-interceptor --test rtcp_session_reports a_stream_bound_again_says_no_bye_and_keeps_its_counts
        # RFC8108-5.4.1-2, RFC8108-5.4.1-4 (all TMMBR / TMMBN tests: the regression guard)
        t -p rtci-interceptor --test congestion_control_limits tmmb
        t -p rtci-interceptor --test tmmbr_receiver
        # RFC8285-7-13, RFC6904-4.1-3 (the whole file)
        t -p rtci --test jsep_header_extensions
        # RFC6904-5-2
        t -p rtci --lib the_32_bit_srtp_tag_is_offered_only_when_configured
        ;;
    media2)
        # RFC6679-7.2.1-11 (every ECN validation test: the regression guard), RFC6679-7.2.1-13
        t -p rtci-interceptor --lib rfc8888::ecn
        t -p rtci --lib statistics::accumulator::rtcp_reports_test
        # RFC5104-4.2.1.2-8, -4.2.2.2-3, RFC8108-5.4.1-2 / -4 (all TMMBR / TMMBN tests)
        t -p rtci-interceptor --test congestion_control_limits tmmb
        t -p rtci-interceptor --test congestion_control_limits each_local_media_sender_has_its_own_bounding_set
        t -p rtci-interceptor --test tmmbr_receiver
        t -p rtci-interceptor --lib cc::tmmbr
        ;;
    w3c)
        # WEBRTC-5.2-6 (with the other audio send tests), WEBRTC-5.2-35 (the object model file)
        t -p rtci --test audio_formats_rtc2rtc
        t -p rtci --test rtp_object_model
        ;;
    *)
        echo "unknown test group $1" >&2
        return 2
        ;;
    esac
    if grep -q '^running 0 tests' "$log"; then
        echo "a filter matched no test"
        status=1
    fi
    return "$status"
}

bundle() {
    local group=$1
    shift
    local out=${RUN_AT_OUT:-$root/target/run-at-commits-out}
    bash "$root/scripts/dev/run-at-commits.sh" "bash '$here/truth-5-ci.sh' tests-$group" "$@" | tee "$root/target/truth-5-$group.txt"
    echo "--- failed tests per commit"
    for log in "$out"/*.log; do
        echo "$(basename "$log" .log): $(grep -E '^test .* \.\.\. FAILED' "$log" | sed -e 's/^test //' -e 's/ \.\.\. FAILED//' | sort -u | tr '\n' ' ')"
    done
}

case "${1:-}" in
media)
    mkdir -p "$root/target"
    # head, then the mutations (conf/truth-5 at 779642a3c plus one break each)
    bundle media "$(git -C "$root" rev-parse HEAD)" \
        22158bed97d1ad61a61471236a7716ab129ede56 \
        afbaa46d8d7ac0d1d20923844de2bf7d55b05817 \
        c9fbfa09ffb778ae5b2c7c29e6c803f871e49c18 \
        ab22ff64be2ec83529b7219cb13e731e36922f36 \
        1a5b159c5e95000385ef7f4699a6cc12bcb89609 \
        d2212bbc3e765b7eb6af0db022833c1f9598f004 \
        da1204cb8806011d1fa49ff0716a98508536776c
    ;;
media2)
    mkdir -p "$root/target"
    # head, then the mutations (conf/truth-5 at a6f46db09 plus one break each)
    bundle media2 "$(git -C "$root" rev-parse HEAD)" \
        34e26c87bbf64f75f9bcf556aa00e62f019b18db \
        8becca97a02eb4136bb642e3546557590e40809c
    ;;
w3c)
    mkdir -p "$root/target"
    # head, then the mutations (conf/truth-5 at the W3C rows' commit plus one break each)
    bundle w3c "$(git -C "$root" rev-parse HEAD)" \
        f3176998f8ac74b255db91eb8cd87fe58abef524 \
        7a96e47042eb7364607dfa40811a2f21e7e56a05
    ;;
tests-*)
    tests "${1#tests-}"
    ;;
*)
    sed -n '2,11p' "$0" >&2
    exit 2
    ;;
esac
