#!/usr/bin/env bash
# truth-3 (RTP / RTCP / SDP / JSEP / mDNS / W3C audit rows): CI bundles. One group per run.
#
#   scripts/dev/truth-3-ci.sh <group>
#
# Groups:
#   mut-a  mutation pairs: restart bit, SDES frequency, ptime, CN per rate, lite bad port,
#          peer-reflexive bad port
#   mut-b  mutation pairs: server bad port, refuse-all policy, certificate origin, simulcast,
#          jitter-buffer ramp, mDNS network change
#   tests  the new and changed tests of the branch, at its head
#   ws     the whole workspace
#
# Each mutation pair runs the named test at the head (expected: pass) and at the mutant
# (expected: fail); run-at-commits.sh prints one VERDICT line per commit.
set -uo pipefail

head=$(git rev-parse HEAD)
run() { scripts/dev/run-at-commits.sh "$1" "$head" "$2"; }

case "${1:-}" in
mut-a)
    run 'cargo test -p rtci --test set_configuration_needs_ice_restart' 46e6cc6314d584b9eec11f5b7831d695e189a98a
    run 'cargo test -p rtci-interceptor --test rtcp_session_reports stream_identifiers_go_in_the_first_three_reports_then_every_third' 6ee1b7219a6eda4cbb656f6b63bd943983497ac3
    run 'cargo test -p rtci --test jsep_codec_parameters packet_times_are_written_when_set_and_the_remote_ones_are_read' 2b765b058a41072eafa29967693e5ec72e951410
    run 'cargo test -p rtci --test jsep_voice_activity_detection an_offer_has_comfort_noise_at_the_clock_rate_of_each_codec' 8485c3a1ae25afecddf5db6e4894c26841643589
    run 'cargo test -p rtci --test jsep_selected_pair_sdp a_lite_update_does_not_pair_a_candidate_on_a_bad_port' aeb14af5f0b91cfba70ed2ae1b4eafa76e5f5e37
    run 'cargo test -p rtci --lib a_check_from_a_bad_port_teaches_no_peer_reflexive_candidate' 003075ba4eb55f919404b67bd5e9c62b8e7de628
    ;;
mut-b)
    run 'cargo test -p rtci --test ice_address_policy a_stun_or_turn_server_on_a_bad_port_is_not_contacted' d7c26fd906c0aaa62bf52674244e690ec004990d
    run 'cargo test -p rtci --test ice_address_policy a_policy_refusing_every_address_contacts_nothing' ab92d470c3c99cc5b034a1f58f53df4f96b6e320
    run 'cargo test -p rtci --lib a_certificate_of_another_origin_is_refused' e4a6b555f5c276be5f825b02595a7e2059fe7266
    run 'cargo test -p rtci --lib simulcast_streams_are_kept_usable_in_the_order_of_the_simulcast_line' fdf42affb985ab1f5b2840df83940b5ae4df496e
    run 'cargo test -p rtci-interceptor --lib a_new_target_is_reached_gradually' 638f8f1f8f6d3a7b4050f92f4d91553ca738560c
    run 'cargo test -p rtci --test mdns_network_changed' eef95113f78d5a6ae49db4217ae56eee8b8a1223
    ;;
tests)
    status=0
    one() {
        "$@" > t.log 2>&1
        local rc=$?
        grep -E '^test .* FAILED|^test result|panicked at' t.log | head -40
        [ "$rc" -eq 0 ] || { echo "FAILED: $*"; status=1; }
    }
    for t in jsep_bundle_policy fec_session_rtc2rtc multi_transport_rtc2rtc set_configuration_needs_ice_restart \
        ice_mdns_candidate_order mdns_network_changed ice_address_policy jsep_selected_pair_sdp \
        jsep_voice_activity_detection jsep_codec_parameters bandwidth_allocation_rtc2rtc; do
        one cargo test -p rtci --test "$t"
    done
    one cargo test -p rtci --lib
    one cargo test -p rtci-ice --lib
    one cargo test -p rtci-interceptor
    exit $status
    ;;
ws)
    cargo test --workspace --no-fail-fast > w.log 2>&1
    w=$?
    grep -E '^test .*FAILED|panicked at' -A3 w.log | head -80
    echo "ws=$w"
    exit $w
    ;;
*)
    sed -n '2,15p' "$0" >&2
    exit 2
    ;;
esac
