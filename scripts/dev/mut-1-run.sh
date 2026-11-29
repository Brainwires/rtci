#!/usr/bin/env bash
# The tests strengthened by the test audit's package 2 (conf/mut-1-weak-tests-and-mutation-gate),
# one group at a time, for the mutation bundle (scripts/dev/mut-1-bundle.sh): on the unmutated
# tree every test passes; on each commit of the group's mutation branch (mut/mut-1-<n>) one of
# them must fail.
#
#   scripts/dev/mut-1-run.sh <group>      groups: stun rtp srtp dtls sctp ice rtcp interceptor root
#
# Exit status: 0 every test ran and passed; 1 every test ran and at least one failed (a mutation
# caught); 3 a filter matched fewer tests than named (a hollow run proves nothing); 4 a build
# failed or nothing ran; 2 usage.
set -uo pipefail

# Each line: <cargo test arguments> | <test names, space-separated, run with --exact>
group_tests() {
    case "$1" in
        stun) cat <<'EOF'
-p rtci-stun --lib | message::message_test::test_message_type_read_write_value textattrs::textattrs_test::test_nonce_add_to_invalid
EOF
        ;;
        rtp) cat <<'EOF'
-p rtci-rtp --lib | codec::vp8::vp8_test::test_vp8_unmarshal packet::packet_test::test_unmarshal_extension_item_past_its_block_is_an_error
EOF
        ;;
        srtp) cat <<'EOF'
-p rtci-srtp --lib | config::tests::rejects_keying_material_with_the_wrong_length
EOF
        ;;
        dtls) cat <<'EOF'
-p rtci-dtls --lib | conn::openssl_kat_test::the_dtls_srtp_exporter_matches_the_recorded_handshakes dtls13::handshake_test::a_client_certificate_is_requested_and_verified dtls13::handshake_test::a_certificate_request_with_a_context_in_the_handshake_is_an_illegal_parameter dtls13::handshake_test::a_certificate_request_without_signature_algorithms_is_a_missing_extension dtls13::handshake_test::a_certificate_that_was_not_requested_is_neither_sent_nor_taken dtls13::handshake_test::only_a_certificate_verify_follows_a_certificate dtls13::handshake_test::a_client_signs_with_a_scheme_the_certificate_request_listed endpoint::endpoint_test::a_rejected_certificate_fails_both_associations
EOF
        ;;
        sctp) cat <<'EOF'
-p rtci-sctp --lib | association::association_test::robustness_test::an_abort_with_an_odd_length_cause_is_understood
EOF
        ;;
        ice) cat <<'EOF'
-p rtci-ice --lib | agent::agent_test::test_keepalive_sent_during_media_flow agent::agent_consent_test::test_responses_to_our_checks_keep_consent agent::agent_consent_test::test_unauthenticated_responses_to_our_checks_do_not_keep_consent
EOF
        ;;
        rtcp) cat <<'EOF'
-p rtci-rtcp --lib | payload_feedbacks::temporal_spatial_tradeoff::test::tstn_round_trips_and_is_not_a_tstr sender_report::sender_report_test::test_sender_report_roundtrip
EOF
        ;;
        interceptor) cat <<'EOF'
-p rtci-interceptor --test congestion_feedback_rate | a_low_starting_sender_gets_feedback_every_100_ms
-p rtci-interceptor --test twcc_integration | test_twcc_receiver_generates_feedback_on_timeout
EOF
        ;;
        root) cat <<'EOF'
-p rtci-datachannel --lib | data_channel::data_channel_test::test_data_channel_non_negotiated_sends_dcep
-p rtci --lib | peer_connection::handler::sctp::tests::internal_dcep_messages_put_no_data_on_the_wire peer_connection::handler::sctp::tests::client_init_flush_is_stamped_from_the_event_that_armed_it statistics::statistics_test::test_stats_selector_receiver_includes_remote_outbound
EOF
        ;;
        *) return 1 ;;
    esac
}

if [ $# -ne 1 ] || ! group_tests "$1" >/dev/null; then
    sed -n '2,12p' "$0" >&2
    exit 2
fi

log=$(mktemp "${TMPDIR:-/tmp}/mut-1-run.XXXXXX")
trap 'rm -f "$log"' EXIT
caught=0
while IFS='|' read -r cargo_args names; do
    # shellcheck disable=SC2086 # the arguments and names are word lists
    set -- $names
    expected=$#
    echo "=== cargo test $cargo_args -- --exact $names"
    # shellcheck disable=SC2086
    cargo test $cargo_args -- --exact "$@" </dev/null 2>&1 | tee "$log"
    status=${PIPESTATUS[0]}
    if ! grep -q '^test result:' "$log"; then
        echo "MUT-1 no test ran (build failed?), exit $status"
        exit 4
    fi
    ran=$(awk '/^test result:/ { for (i = 1; i <= NF; i++) { if ($(i+1) ~ /^passed/) p += $i; if ($(i+1) ~ /^failed/) f += $i } } END { print p + f }' "$log")
    if [ "$ran" -ne "$expected" ]; then
        echo "MUT-1 $ran of the $expected named tests ran: a filter matched nothing"
        exit 3
    fi
    if [ "$status" -ne 0 ]; then
        grep -E '^test .* \.\.\. FAILED' "$log" | sed 's/^/MUT-1 caught by: /'
        caught=1
    fi
done < <(group_tests "$1")

if [ "$caught" -eq 1 ]; then
    exit 1
fi
echo "MUT-1 all named tests ran and passed"
exit 0
