#!/usr/bin/env bash
# truth-3 (RTP / RTCP / SDP / JSEP / mDNS / W3C audit rows): CI bundles. One group per run.
#
#   scripts/dev/truth-3-ci.sh <group>
#
# Groups:
#   mut-a  mutation pairs: restart bit, SDES frequency, ptime, CN per rate (its two bad-port
#          pairs proved nothing in run 46416104949; re-made in mut-e)
#   mut-b  mutation pairs: server bad port, refuse-all policy, certificate origin, simulcast,
#          jitter-buffer ramp, mDNS network change
#   mut-c  mutation pairs: freed-pair removal (cancel kept, proposed), RED copy size, RED
#          level, digital silence, silence gap
#   mut-d  mutation pairs: VP8 max-fr / max-fs, reduced-size ECN CE, circuit-breaker DSCP
#          groups, codec parameters read by direction
#   mut-e  mutation pairs: lite update bad port (2), peer-reflexive bad port (2), H.264
#          parameter sets by level, in-band offer answered without sets, RED level (2),
#          reduced-size ECN CE (2)
#   mut-f  mutation pairs: H.264 Level 1b, level sets by role, a=rtcp destination, unique
#          initial-offer destinations, bundle-only tag, b= sums
#   mut-g  mutation pairs: imageattr par / sar / minimum, end of gathering with STUN, new
#          servers taken, restart asks again
#   mut-h  mutation pairs: relay-first default candidate, mDNS name kept in the description
#   mut-i  mutation pairs: lite update bad port (3), XR discard rate (zero; late copies counted
#          by either jitter buffer), late arrival taken back from the XR loss rate
#   mut-j  mutation pairs: discards in the burst metrics, AV1 temporal units and max-pps,
#          every candidate per section, whole re-offer order, rollback ends srflx probes
#   mut-k  mutation pairs: rollback releases the TURN allocations of the abandoned offer
#          (servers, relaunched link), new association keeps the old ones, first offer
#   mut-l  mutation pairs re-cut on de021e8b7 (the heads of mut-j's re-offer pair and mut-k's
#          first pair failed): whole re-offer order (RTX in the answer's places), rollback
#          releases the TURN allocation of the abandoned offer
#   two    the two tests fixed on de021e8b7, with their output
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
    ;;
mut-b)
    run 'cargo test -p rtci --test ice_address_policy a_stun_or_turn_server_on_a_bad_port_is_not_contacted' d7c26fd906c0aaa62bf52674244e690ec004990d
    run 'cargo test -p rtci --test ice_address_policy a_policy_refusing_every_address_contacts_nothing' ab92d470c3c99cc5b034a1f58f53df4f96b6e320
    run 'cargo test -p rtci --lib a_certificate_of_another_origin_is_refused' e4a6b555f5c276be5f825b02595a7e2059fe7266
    run 'cargo test -p rtci --lib simulcast_streams_are_kept_usable_in_the_order_of_the_simulcast_line' fdf42affb985ab1f5b2840df83940b5ae4df496e
    run 'cargo test -p rtci-interceptor --lib a_new_target_is_reached_gradually' c08e0e56a0ff59a451e0a89aa96d09c16392ebd5
    run 'cargo test -p rtci --test mdns_network_changed' eef95113f78d5a6ae49db4217ae56eee8b8a1223
    ;;
mut-c)
    run 'cargo test -p rtci --test ice_tcp_streams_rtc2rtc freeing_an_unused_tcp_connection_proposes_its_pairs_removal_first' 4095400ddd91420585a17978d36c82278f84d635
    run 'cargo test -p rtci --test ice_tcp_streams_rtc2rtc freeing_an_unused_tcp_connection_proposes_its_pairs_removal_first' 36759ea1bec5a11faa02bf847adcdb398b78c6a3
    run 'cargo test -p rtci-interceptor --lib a_lower_bitrate_encoding_supplied_with_a_packet_is_the_copy_the_next_packet_carries' 32ccde7b63723c6ad69bcadd52d3510582a1d339
    run 'cargo test -p rtci-interceptor --lib a_rebuilt_packet_takes_the_audio_levels_of_the_red_packet_that_carried_it' 446f0ff7d4a2db667e8eb3d80a5717dcbe42bf28
    run 'cargo test -p rtci --lib digital_silence_is_written_as_127' d2f456aaf072e57bfad39b190bf2dbfea843748d
    run 'cargo test -p rtci-interceptor --lib a_silence_gap_is_not_taken_as_jitter_or_loss' 4ec94b06f63764447142809b63ae7665cef1215d
    ;;
mut-d)
    run 'cargo test -p rtci --test encoded_frame_metadata_rtc2rtc frames_' 965fbeb28df8e9c60287bb807142f91f70e9dee8
    run 'cargo test -p rtci-interceptor --test circuit_breaker ce_marks_in_reduced_size_ecn_feedback_do_not_trip_the_congestion_breaker' 73ea8302581a3cf6e62d6a694e8368b0398d5aed
    run 'cargo test -p rtci-interceptor --test circuit_breaker grouped_flows_of_different_codepoints_cease_apart' afa9430df976b6dbf991df78935c1a72becb2b5f
    run 'cargo test -p rtci --lib parameters_a_sections_direction_cannot_use_are_not_read' 1a0c603fea92f587f567d12b49fa3540ac354d9c
    ;;
mut-e)
    run 'cargo test -p rtci --test jsep_selected_pair_sdp a_lite_update_does_not_pair_a_candidate_on_a_bad_port' 258fbd7e818e1baf81390d84ed48ba69c2492681
    run 'cargo test -p rtci --lib a_check_from_a_bad_port_teaches_no_peer_reflexive_candidate' 27c79d14738a3c3e9f271627aa84208c35616a94
    run 'cargo test -p rtci --lib the_peers_parameter_sets_are_used_or_ignored_by_the_level_to_use' 8e7b799bbc9c8d6eb05938073edb0ffa96cd2678
    run 'cargo test -p rtci --test jsep_answer_fmtp an_offer_asking_for_in_band_parameter_sets_is_answered_without_any' 2236f6f77cd30c5f9e1682cc1c2ab7673589827d
    run 'cargo test -p rtci-interceptor --lib a_rebuilt_packet_takes_the_audio_levels_of_the_red_packet_that_carried_it' 9ff627576dbfbf363f96ccc9599d83ceb4f04eb4
    run 'cargo test -p rtci-interceptor --test circuit_breaker ce_marks_in_reduced_size_ecn_feedback_do_not_trip_the_congestion_breaker' 2b04c12d50304e1154f5c18c32b095ab298914dc
    ;;
mut-f)
    run 'cargo test -p rtci --lib level_1b_is_read_and_written_as_each_profile_signals_it' cc309d39a4a1fae36f080e943e36402aa4756b4b
    run 'cargo test -p rtci --lib the_level_sets_used_are_the_answers_level_or_the_level_to_use' b4a7720d5473446df935d1480ffc8c76c48953c6
    run 'cargo test -p rtci --test jsep_bundle_policy each_bundled_rtp_section_of_an_initial_offer_has_its_own_rtcp_destination' 132436552ca070bcf0d42de435fd5f0404fdf514
    run 'cargo test -p rtci --test jsep_bundle_policy each_bundled_rtp_section_of_an_initial_offer_has_its_own_rtcp_destination' c35d12cbd6c467352811e1228f02d4963edaeed8
    run 'cargo test -p rtci --test jsep_bundle_policy must_bundle_gives_only_the_first_section_a_transport' 361b1e506fc320148065223597ab5e2017eecadd
    run 'cargo test -p rtci --test jsep_negotiated_session the_b_lines_of_the_remote_description_bound_rtcp_and_the_send_rate' 3aca7e9c7ca2374dc410e6a9ba811b89c5deb791
    ;;
mut-g)
    run 'cargo test -p rtci --lib a_picture_aspect_ratio_in_a_set_is_ignored' dc48fe7df4ce5d67586794c41241f74b80f3504f
    run 'cargo test -p rtci --lib the_send_resolution_follows_the_remote_recv_sets' 0b6edd8881ce6da29ab9fcced8e3e96eb5e412c5
    run 'cargo test -p rtci --lib the_send_resolution_follows_the_remote_recv_sets' 55e98e699771a0a636c9049c144dec29733705ab
    run 'cargo test -p rtci --test srflx_gathering the_end_of_gathering_waits_for_the_server_and_is_announced_in_order' 07a2d58b85e1d5a6c49a2f38b2cff8fccdd01a91
    run 'cargo test -p rtci --test srflx_gathering servers_set_by_set_configuration_are_asked_from_the_next_gathering_phase' c2af813a699bb7c8d729600fe5913d0fa0358dfc
    run 'cargo test -p rtci --test srflx_gathering an_ice_restart_asks_the_server_again' 0a629a3fbdcbe4beaaabd68c45783e6bf79d9a20
    ;;
mut-h)
    run 'cargo test -p rtci --test jsep_default_candidate an_offer_with_candidates_states_the_default_candidate_in_each_bundled_section' 501fca5c3c958ff3c527496fbc3f366c75eee5d5
    run 'cargo test -p rtci --test ice_mdns_candidate_order' e118290bccda116a8e345f9131245bdeb39c4305
    ;;
mut-i)
    run 'cargo test -p rtci --test jsep_selected_pair_sdp a_lite_update_does_not_pair_a_candidate_on_a_bad_port' 75234a7a7e3029fef8de86ed9d18a383e5c9d115
    x='cargo test -p rtci-interceptor --test xr_report_blocks the_discard_rate_is_the_jitter_buffers_discards_over_the_packets_expected'
    run "$x" ac6ca3c25d839069ef5782f2258fc4894b3cc7ab
    run "$x" 0685c4de6681393a263a8996796515f4b76157fb
    run "$x" cdb7c3ea664460362db3d4d123730e9c0ca78535
    run 'cargo test -p rtci-interceptor --lib a_packet_reported_lost_that_arrives_late_is_no_longer_counted_lost' 366b5ad833bc9adfd3cd1381a3ff399826a4e36e
    ;;
mut-j)
    run 'cargo test -p rtci-interceptor --test xr_report_blocks the_discard_rate_is_the_jitter_buffers_discards_over_the_packets_expected' c82a32fcb128bfcae95b7984983391c34dfae734
    v='cargo test -p rtci --lib an_av1_streams_rid_restrictions_take_the_av1_meanings'
    run "$v" 731aa79ead6521a48798a2be2e6f4479f17be9cc
    run "$v" aa6b721e791ecf7f90ea473026adae3b101b60a1
    run 'cargo test -p rtci --test jsep_bundle_policy a_subsequent_offer_lists_every_candidate_of_each_sections_transport' 7a3c20aec29b5db86f2a8613deda45c22501c181
    run 'cargo test -p rtci --test jsep_sweep_rows a_later_offer_keeps_the_whole_order_of_the_last_answer_and_adds_the_rest_after' 33ae4631e8606bf6459d9e4f336300332f068a32
    run 'cargo test -p rtci --test srflx_gathering a_rolled_back_restart_offer_announces_nothing_its_server_answers' 35c9f4d36c95b350f6ef0e4c5277536e5625a1a1
    ;;
mut-k)
    k='cargo test -p rtci --test turn_reallocate_after_release'
    run "$k a_rolled_back_rotation_releases_the_allocation_it_made" b95188addd2f436202821f60b14ca74ac09c9e5b
    run "$k a_link_allocated_for_a_rolled_back_generation_is_released_and_not_announced" 54830f3e350491d1575577b9344b61884147e1b5
    run "$k a_rolled_back_new_association_offer_keeps_the_sessions_allocation" 3f420a9cfe62466f313a1521a19522346b1a7f6c
    run "$k a_rolled_back_first_offer_releases_its_allocation_and_the_next_gathers_anew" 6129e75c380bc5f1b10d587cf0db25623956c203
    ;;
mut-l)
    run 'cargo test -p rtci --test jsep_sweep_rows a_later_offer_keeps_the_whole_order_of_the_last_answer_and_adds_the_rest_after' 6295ca755d46bdf5f8d17d76e49a3e30247e51e9
    run 'cargo test -p rtci --test turn_reallocate_after_release a_rolled_back_rotation_releases_the_allocation_it_made' 88b1299c4061c42df245c63f89d2eb4515f3d8c4
    ;;
two)
    cargo test -p rtci --test jsep_sweep_rows a_later_offer_keeps_the_whole_order -- --nocapture 2>&1 | tail -30
    a=${PIPESTATUS[0]}
    cargo test -p rtci --test turn_reallocate_after_release a_rolled_back_rotation_releases -- --nocapture 2>&1 | tail -30
    b=${PIPESTATUS[0]}
    echo "sweep=$a turn=$b"
    [ "$a" -eq 0 ] && [ "$b" -eq 0 ]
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
        jsep_voice_activity_detection jsep_codec_parameters bandwidth_allocation_rtc2rtc \
        ice_tcp_streams_rtc2rtc encoded_frame_metadata_rtc2rtc ice_candidate_pairs_rtc2rtc jsep_answer_fmtp jsep_negotiated_session srflx_gathering jsep_default_candidate mdns_goodbye_on_transport_close jsep_sweep_rows turn_credential_rotation_rtc2rtc turn_reallocate_after_release states_events_rtc2rtc jsep_rollback_transports perfect_negotiation_rollback srtp_rekeying_glare_rtc2rtc turn_restart_keeps_allocation_rtc2rtc turn_udp; do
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
    sed -n '2,32p' "$0" >&2
    exit 2
    ;;
esac
