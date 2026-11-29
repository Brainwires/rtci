#!/usr/bin/env bash
# The tests of conf/should-7-congestion-and-fec, for its mutation bundle:
#
#   bash scripts/dev/run-at-commits.sh 'bash $GITHUB_WORKSPACE/scripts/dev/should-7-tests.sh' <head> <mutation> ...
#
# Runs every named test in the current tree (whatever commit is checked out), all of them even
# when one fails, and exits 1 when any failed or when a filter matched no test.
set -uo pipefail
log=${CARGO_TARGET_DIR:-target}/should-7-tests.log
mkdir -p "$(dirname "$log")"
: >"$log"
status=0
one=${log%.log}.one
t() {
    echo "=== cargo test $*"
    cargo test "$@" >"$one" 2>&1
    local rc=$?
    cat "$one" >>"$log"
    grep -E '^running|^test |test result|panicked' "$one" || tail -n 20 "$one"
    [ "$rc" -eq 0 ] || status=1
}
t -p rtci-video --features engine --test receive_rtc2rtc the_receive_pipelines_key_frame_request_reaches_the_sender_as_a_pli
t -p rtci --test audio_formats_rtc2rtc by_default_the_receivers_reports_turn_red_on
t -p rtci --test encoded_frame_metadata_rtc2rtc a_key_frame_request_reaches_the_sender_as_a_fir_and_an_event
t -p rtci-interceptor --lib -- each_codepoints_queue_is_read_on_its_own flows_of_one_codepoint_share_one_delay_signal with_the_stability_stretch the_redundancy_sent_is_taken_out_of_the_target red_on_loss_waits_for_room the_interval_follows_the_media_rate_down_and_up
t -p rtci-interceptor --test congestion_feedback_cadence with_the_stability_stretch_a_report_comes_sooner_once_a_packet_is_missing
t -p rtci-interceptor --test congestion_control_limits the_flows_codepoints_reach_the_estimator
t -p rtci --test jsep_negotiated_session the_congestion_controller_is_told_each_streams_codepoint
t -p rtci --test bandwidth_allocation_rtc2rtc a_data_channel_beside_video_takes_its_share_of_the_estimate
t -p rtci --lib the_data_channels_take_what_they_send_of_the_target_up_to_their_share
t -p rtci-sctp --lib a_bound_on_the_send_rate_paces_new_data
t -p rtci-interceptor --test fec_probe_fill
if grep -q '^running 0 tests' "$log"; then
    echo "a filter matched no test"
    status=1
fi
exit "$status"
