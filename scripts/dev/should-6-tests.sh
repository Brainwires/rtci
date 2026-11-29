#!/usr/bin/env bash
# The tests of conf/should-6-mdns-and-misc (RFC 6762 5.5, RFC 7164 5 receive side, RFC 8834
# 5.1.4), run by name. Each named test must be reported "... ok": a filter that matches nothing,
# or a test that fails, fails the script (exit 1). For agent-test.yml, with
# scripts/dev/run-at-commits.sh over the branch head and its mut/should-6-* mutations.
set -uo pipefail
log=$(mktemp)
status=0
run() {
    local cmd=$1
    shift
    echo "### $cmd"
    bash -c "$cmd" 2>&1 | tee "$log" | grep -E '^test |^test result:|panicked at|^MEASURED' | head -40
    for name in "$@"; do
        if ! grep -Eq "^test (.*::)?$name \.\.\. ok$" "$log"; then
            echo "MISSING-OR-FAILED $name"
            status=1
        fi
    done
}
run "cargo test -p rtci-mdns --lib -- test_a_query_given_with_its_unicast_destination test_a_unicast_query_from_off_the_link test_query_received_by_unicast_is_answered the_unicast_response_bit_costs test_unicast_response_bit_is_set_on_the_first_query_only --show-output" \
    the_unicast_response_bit_costs_a_second_when_another_socket_holds_the_port \
    test_unicast_response_bit_is_set_on_the_first_query_only \
    test_a_query_given_with_its_unicast_destination_is_answered_as_qu_by_default \
    test_a_unicast_query_from_off_the_link_is_ignored_by_default_and_by_the_given_subnets \
    test_query_received_by_unicast_is_answered_by_unicast_to_an_on_link_sender_only
run "cargo test -p rtci-ice --lib -- test_mdns_query_given_with_a_unicast_destination" \
    test_mdns_query_given_with_a_unicast_destination_is_answered_by_unicast_from_the_link_only
run "cargo test -p rtci --test mdns_unicast_query_destination" \
    a_query_given_with_its_unicast_destination_is_answered_by_unicast \
    a_unicast_query_from_off_the_link_is_ignored \
    with_the_setting_the_first_query_asks_for_a_unicast_response
run "cargo test -p rtci --lib -- interceptor_leap_second_test" \
    the_window_is_the_two_seconds_around_the_end_of_a_month \
    an_in_band_ntp_timestamp_near_a_leap_second_is_not_used \
    an_absolute_capture_time_near_a_leap_second_is_not_used
run "cargo test -p rtci-interceptor --test rtcp_session_leap_seconds" \
    no_timestamp_is_generated_near_a_leap_second \
    a_sender_report_from_near_a_leap_second_is_ignored \
    sender_report_times_count_seconds_uniformly_through_a_month_end \
    a_receiver_reference_time_from_near_a_leap_second_is_not_answered
run "cargo test -p rtci-interceptor --test rfc8888_leap_seconds" \
    with_the_setting_no_report_is_generated_near_a_leap_second \
    with_the_setting_a_report_stamped_near_a_leap_second_gives_no_arrival_times
run "cargo test -p rtci-interceptor --test congestion_control_limits -- two_seconds_without_feedback_cut_the_target --show-output" \
    two_seconds_without_feedback_cut_the_target
run "cargo test -p rtci-video --lib -- rpsi the_last_picture_decoded an_h265_picture" \
    a_key_frame_request_names_the_last_decoded_picture_in_an_rpsi \
    rpsi_is_sent_for_the_vp8_and_vp9_formats_that_negotiated_it \
    the_last_picture_decoded_is_remembered_by_its_picture_id \
    an_h265_picture_is_named_by_the_picture_order_its_decoder_gives
rm -f "$log"
echo "should-6-tests: status $status"
exit $status
