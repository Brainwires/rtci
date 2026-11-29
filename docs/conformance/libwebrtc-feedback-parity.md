# libwebrtc congestion control feedback tests: parity ledger

Every test function of libwebrtc's transport-wide (TWCC) and RFC 8888 feedback tests, read as a
case list (libwebrtc is BSD-3; behaviours are ported, code is the fork's own), against
[webrtc.googlesource.com/src](https://webrtc.googlesource.com/src) at
`a222406d49ecffb8e045d113e45f89f62b3819e8` (2026-11-28):

- `modules/rtp_rtcp/source/rtcp_packet/transport_feedback_unittest.cc` (25),
- `modules/rtp_rtcp/source/rtcp_packet/congestion_control_feedback_unittest.cc` (10),
- `modules/remote_bitrate_estimator/packet_arrival_map_test.cc` (14),
- `modules/remote_bitrate_estimator/transport_sequence_number_feedback_generator_unittest.cc` (23),
- `modules/remote_bitrate_estimator/congestion_control_feedback_generator_unittest.cc` (15),
- `modules/congestion_controller/rtp/transport_feedback_adapter_unittest.cc` (12).

Status, in the manner of [`../upstream-test-parity.md`](../upstream-test-parity.md):

- **have**: a fork test checks the same behaviour (the Test column names it; it must exist,
  which `scripts/check-test-inventory.py` checks for every backticked name in that column).
- **added**: the fork test was written from this case (stream `conf/wrap-1`, test audit
  package 9).
- **n-a**: the case cannot apply here, or the fork's behaviour differs by design; the note says
  why. No row is left to port.

pion interceptor's `pkg/twcc` tests (MIT) were read alongside; the fork's TWCC recorder is
their lineage (webrtc-rs), and its inherited tests (`test_chunk_*`, `test_feedback_*`) are theirs.

| File | Upstream test | Status | Test | Note |
|---|---|---|---|---|
| `transport_feedback_unittest.cc` | `TransportFeedbackOneBitVector` | have | `test_transport_layer_cc_status_vector_chunk_marshal`, `test_transport_layer_cc_status_vector_chunk_unmarshal` | |
| `transport_feedback_unittest.cc` | `TransportFeedbackOneBitVectorNoRecvDelta` | n-a | | libwebrtc's `include_timestamps = false` mode (feedback without deltas); the draft always carries a delta per received packet and the fork never builds one without |
| `transport_feedback_unittest.cc` | `TransportFeedbackFullOneBitVector` | added | `a_run_holds_at_most_8191_packets_and_the_rest_takes_another_chunk` | A full 14-symbol one-bit vector, read back |
| `transport_feedback_unittest.cc` | `TransportFeedbackOneBitVectorWrapReceived` | added | `a_message_runs_across_the_sequence_number_wrap` | |
| `transport_feedback_unittest.cc` | `TransportFeedbackOneBitVectorWrapMissing` | added | `a_message_runs_across_the_sequence_number_wrap` | |
| `transport_feedback_unittest.cc` | `TransportFeedbackTwoBitVector` | added | `a_large_delta_moves_the_symbols_into_two_bit_vectors` | |
| `transport_feedback_unittest.cc` | `TransportFeedbackTwoBitVectorFull` | added | `a_large_delta_moves_the_symbols_into_two_bit_vectors` | |
| `transport_feedback_unittest.cc` | `TransportFeedbackWithLargeBaseTimeIsConsistent` | added | `arrivals_run_on_across_the_reference_time_wrap`, `the_reference_time_is_a_24_bit_signed_value` | The reference time is cut to its 24 bits on the wire and followed across the wrap |
| `transport_feedback_unittest.cc` | `TransportFeedbackLargeAndNegativeDeltas` | added | `the_largest_deltas_fit_and_one_tick_more_does_not`, `packets_reordered_across_the_wrap_keep_their_arrival_times`, `a_large_delta_run_needs_two_bytes_each` | |
| `transport_feedback_unittest.cc` | `TransportFeedbackMaxRle` | added | `a_run_holds_at_most_8191_packets_and_the_rest_takes_another_chunk`, `a_run_length_chunk_holds_at_most_8191_packets` | The codec now refuses a run of 8192 (it was written as a run of 0) |
| `transport_feedback_unittest.cc` | `TransportFeedbackMinRle` | added | `a_run_holds_at_most_8191_packets_and_the_rest_takes_another_chunk` | |
| `transport_feedback_unittest.cc` | `TransportFeedbackOneToTwoBitVector` | added | `a_large_delta_moves_the_symbols_into_two_bit_vectors` | |
| `transport_feedback_unittest.cc` | `TransportFeedbackOneToTwoBitVectorSimpleSplit` | added | `a_large_delta_moves_the_symbols_into_two_bit_vectors` | |
| `transport_feedback_unittest.cc` | `TransportFeedbackOneToTwoBitVectorSplit` | added | `a_large_delta_moves_the_symbols_into_two_bit_vectors` | Three chunks as libwebrtc, split differently (a run, a two-bit vector, a run); the codec now refuses a large delta in a one-bit vector (`a_one_bit_vector_carries_no_large_delta`) |
| `transport_feedback_unittest.cc` | `TransportFeedbackAliasing` | added | `deltas_finer_than_250_us_do_not_drift` | |
| `transport_feedback_unittest.cc` | `TransportFeedbackLimits` | added | `the_largest_deltas_fit_and_one_tick_more_does_not`, `a_message_never_reaches_back_more_than_2_pow_15_packets` | The delta limits as libwebrtc. Its status-count limits (0x8001 after 0, 0xFFFF) cannot be reached: the arrival map bounds a message to 2^15 packets |
| `transport_feedback_unittest.cc` | `TransportFeedbackRespectsMaxSize` | added | `a_full_message_ends_with_its_last_received_packet` | Defect found and fixed: the not-received run before a refused packet was left in the message (`093eb6a44`) |
| `transport_feedback_unittest.cc` | `BaseTimeIsConsistentAcrossMultiplePackets` | added | `arrivals_run_on_across_the_reference_time_wrap`, `the_reference_time_is_followed_across_its_wrap` | |
| `transport_feedback_unittest.cc` | `SupportsMaximumNumberOfNegativeDeltas` | added | `the_largest_deltas_fit_and_one_tick_more_does_not` | The most negative delta (-32768 ticks) fits and reads back; arrival times in the fork come from the receiver's clock and never step back 8 s per packet |
| `transport_feedback_unittest.cc` | `TransportFeedbackPadding` | have | `test_transport_layer_cc_marshal`, `padding_is_not_read_as_chunks_or_deltas` | |
| `transport_feedback_unittest.cc` | `TransportFeedbackPaddingBackwardsCompatibility` | added | `zero_padding_without_the_p_bit_reads_as_the_same_feedback` | |
| `transport_feedback_unittest.cc` | `TransportFeedbackCorrectlySplitsVectorChunks` | added | `small_deltas_then_a_large_one_split_into_valid_chunks` | |
| `transport_feedback_unittest.cc` | `TransportFeedbackMoveConstructor` | n-a | | C++ copy and move semantics; the Rust type derives `Clone` and moves by value |
| `transport_feedback_unittest.cc` | `ReportsMissingPackets` | have | `a_run_of_lost_packets_converts_to_losses`, `a_status_vector_converts_symbol_by_symbol` | |
| `transport_feedback_unittest.cc` | `ReportsMissingPacketsWithoutTimestamps` | n-a | | The no-timestamps mode, as `TransportFeedbackOneBitVectorNoRecvDelta` |
| `congestion_control_feedback_unittest.cc` | `BlockLengthNoPackets` | have | `an_empty_report_round_trips`, `the_header_declares_ccfb_and_a_consistent_length` | |
| `congestion_control_feedback_unittest.cc` | `BlockLengthTwoSsrcOnePacketEach` | have | `a_multi_stream_report_round_trips_byte_identically`, `padding_is_not_decoded_as_an_extra_report` | |
| `congestion_control_feedback_unittest.cc` | `BlockLengthTwoSsrcTwoPacketsEach` | have | `a_multi_stream_report_round_trips_byte_identically` | |
| `congestion_control_feedback_unittest.cc` | `BlockLengthMissingPackets` | have | `report_block_round_trips_every_vector` | |
| `congestion_control_feedback_unittest.cc` | `CreateReturnsTrueForBasicPacket` | have | `a_multi_stream_report_round_trips_byte_identically` | |
| `congestion_control_feedback_unittest.cc` | `CanCreateAndParseWithoutPackets` | have | `an_empty_report_round_trips` | |
| `congestion_control_feedback_unittest.cc` | `CanCreateAndParsePacketsWithTwoSsrc` | have | `a_multi_stream_report_round_trips_byte_identically`, `a_generated_report_round_trips_through_the_wire_codec` | |
| `congestion_control_feedback_unittest.cc` | `CanCreateAndParsePacketWithEcnCe` | have | `metric_block_round_trips_every_vector`, `ecn_codepoints_match_rfc3168` | |
| `congestion_control_feedback_unittest.cc` | `CanCreateAndParsePacketWithEct1` | have | `metric_block_round_trips_every_vector`, `ecn_codepoints_match_rfc3168` | |
| `congestion_control_feedback_unittest.cc` | `CanCreateAndParseWithMissingPackets` | have | `a_not_received_block_ignores_the_remaining_bits`, `report_block_round_trips_every_vector` | |
| `packet_arrival_map_test.cc` | `IsConsistentWhenEmpty` | have | `test_arrival_time_map_basic` | |
| `packet_arrival_map_test.cc` | `InsertsFirstItemIntoMap` | have | `test_arrival_time_map_basic` | |
| `packet_arrival_map_test.cc` | `InsertsWithGaps` | have | `test_arrival_time_map_with_gaps` | |
| `packet_arrival_map_test.cc` | `FindNextAtOrAfterWithGaps` | have | `test_arrival_time_map_find_next` | |
| `packet_arrival_map_test.cc` | `InsertsWithinBuffer` | added | `a_jump_past_the_arrival_window_forgets_every_older_arrival` | |
| `packet_arrival_map_test.cc` | `GrowsBufferAndRemoveOld` | have | `test_arrival_time_map_remove_old`, `a_message_never_reaches_back_more_than_2_pow_15_packets` | |
| `packet_arrival_map_test.cc` | `SequenceNumberJumpsDeletesAll` | added | `a_jump_past_the_arrival_window_forgets_every_older_arrival` | |
| `packet_arrival_map_test.cc` | `ExpandsBeforeBeginning` | have | `test_arrival_time_map_out_of_order` | |
| `packet_arrival_map_test.cc` | `ExpandingBeforeBeginningKeepsReceived` | have | `test_arrival_time_map_out_of_order` | |
| `packet_arrival_map_test.cc` | `ErasesToRemoveElements` | n-a | | `erase_to` is not used: the recorder forgets old arrivals with `remove_old_packets` (by arrival time), tested by `test_arrival_time_map_remove_old` |
| `packet_arrival_map_test.cc` | `ErasesInEmptyMap` | n-a | | As `ErasesToRemoveElements` |
| `packet_arrival_map_test.cc` | `IsTolerantToWrongArgumentsForErase` | n-a | | As `ErasesToRemoveElements` |
| `packet_arrival_map_test.cc` | `EraseAllRemembersBeginningSeqNbr` | n-a | | As `ErasesToRemoveElements` |
| `packet_arrival_map_test.cc` | `EraseToMissingSequenceNumber` | n-a | | As `ErasesToRemoveElements` |
| `transport_sequence_number_feedback_generator_unittest.cc` | `SendsSinglePacketFeedback` | have | `test_twcc_receiver_feedback_contains_packet_info`, `test_recorder_basic` | |
| `transport_sequence_number_feedback_generator_unittest.cc` | `DuplicatedPackets` | have | `a_duplicate_is_reported_once_with_its_first_arrival` | |
| `transport_sequence_number_feedback_generator_unittest.cc` | `FeedbackWithMissingStart` | added | `a_message_runs_across_the_sequence_number_wrap` | The message starts at the first packet received |
| `transport_sequence_number_feedback_generator_unittest.cc` | `SendsFeedbackWithVaryingDeltas` | added | `small_deltas_then_a_large_one_split_into_valid_chunks` | |
| `transport_sequence_number_feedback_generator_unittest.cc` | `SendsFragmentedFeedback` | have | `a_delta_beyond_its_range_starts_a_new_feedback_message` | |
| `transport_sequence_number_feedback_generator_unittest.cc` | `HandlesReorderingAndWrap` | added | `packets_reordered_across_the_wrap_keep_their_arrival_times` | |
| `transport_sequence_number_feedback_generator_unittest.cc` | `HandlesMalformedSequenceNumbers` | added | `jumps_of_20000_feed_back_only_the_window_the_map_keeps` | |
| `transport_sequence_number_feedback_generator_unittest.cc` | `HandlesBackwardsWrappingSequenceNumbers` | added | `jumps_of_20000_feed_back_only_the_window_the_map_keeps`, `a_late_packet_from_before_the_wrap_moves_the_base_back_across_zero` | |
| `transport_sequence_number_feedback_generator_unittest.cc` | `ResendsTimestampsOnReordering` | have | `packets_reported_before_are_not_received_when_the_base_moves_back` | libwebrtc's form is `with_rereport_received(true)`; the default is the draft's (section 3.1.1: "not received", no delta) |
| `transport_sequence_number_feedback_generator_unittest.cc` | `RemovesTimestampsOutOfScope` | have | `test_arrival_time_map_remove_old` | |
| `transport_sequence_number_feedback_generator_unittest.cc` | `TimeUntilNextProcessIsDefaultOnUnkownBitrate` | have | `the_send_estimate_form_is_libwebrtcs_interval` | libwebrtc's cadence is the opt-in `CongestionFeedbackCadence::SendEstimate`; the default sizes to the media received |
| `transport_sequence_number_feedback_generator_unittest.cc` | `TimeUntilNextProcessIsMinIntervalOn300kbps` | have | `the_send_estimate_form_is_libwebrtcs_interval` | |
| `transport_sequence_number_feedback_generator_unittest.cc` | `TimeUntilNextProcessIsMaxIntervalOn0kbps` | have | `the_interval_is_held_between_50_and_250_ms` | Nothing to size to gives the longest interval |
| `transport_sequence_number_feedback_generator_unittest.cc` | `TimeUntilNextProcessIsMaxIntervalOn20kbps` | have | `the_send_estimate_form_is_libwebrtcs_interval` | |
| `transport_sequence_number_feedback_generator_unittest.cc` | `TwccReportsUse5PercentOfAvailableBandwidth` | have | `the_send_estimate_form_is_libwebrtcs_interval`, `the_interval_holds_the_feedback_in_five_percent_of_the_media` | |
| `transport_sequence_number_feedback_generator_unittest.cc` | `SplitsFeedbackIntoPacketsThatFitIntoOneRtcpPacket` | have | `a_long_window_is_split_within_the_mtu` | |
| `transport_sequence_number_feedback_generator_unittest.cc` | `ReportsLostPacketsOnceWhenSplittingFeedback` | added | `a_full_message_ends_with_its_last_received_packet`, `transport_wide_feedback_stays_exact_across_four_sequence_wraps` | The defect `TransportFeedbackRespectsMaxSize` found reported such a run twice |
| `transport_sequence_number_feedback_generator_unittest.cc` | `DisablesPeriodicProcess` | n-a | | On-request feedback (the feedback request of the `transport-wide-cc-02` header extension) is not implemented: feedback is periodic or per frame |
| `transport_sequence_number_feedback_generator_unittest.cc` | `ProcessDoesNotSendFeedback` | n-a | | As `DisablesPeriodicProcess` |
| `transport_sequence_number_feedback_generator_unittest.cc` | `RequestSinglePacketFeedback` | n-a | | As `DisablesPeriodicProcess` |
| `transport_sequence_number_feedback_generator_unittest.cc` | `RequestLastFivePacketFeedback` | n-a | | As `DisablesPeriodicProcess` |
| `transport_sequence_number_feedback_generator_unittest.cc` | `RequestLastFivePacketFeedbackMissingPackets` | n-a | | As `DisablesPeriodicProcess` |
| `transport_sequence_number_feedback_generator_unittest.cc` | `SplitsRequestedFeedbackIntoPacketsThatFitIntoOneRtcpPacket` | n-a | | As `DisablesPeriodicProcess` |
| `congestion_control_feedback_generator_unittest.cc` | `SendsFeedbackAfterPacketWithMarkerBitReceived` | have | `rfc_8888_feedback_of_one_video_stream_is_sent_for_every_frame_received` | The per-frame cadence is the `StrictRfc` profile's (`CongestionFeedbackCadence::PerFrame`) |
| `congestion_control_feedback_generator_unittest.cc` | `SendsFeedbackDelayedIfNoPacketWithMarkerBitReceived` | have | `arrivals_are_reported_on_the_interval`, `one_video_stream_is_reported_when_a_frame_ends` | |
| `congestion_control_feedback_generator_unittest.cc` | `SendsFeedbackAfterMinTimeIfPacketsWithMarkerBitReceived` | have | `one_video_stream_is_reported_when_a_frame_ends`, `early_reports_are_at_least_five_milliseconds_apart` | The floor between reports differs: 5 ms for a report a full window brings forward |
| `congestion_control_feedback_generator_unittest.cc` | `FeedbackFor30KPacketsUtilizeLessThan500kbitPerSecond` | have | `the_interval_holds_the_feedback_in_five_percent_of_the_media` | |
| `congestion_control_feedback_generator_unittest.cc` | `FeedbackFor200MbitSendsFeedbackWhenMaxPacketSizeReached` | have | `a_report_is_sent_early_when_waiting_would_exceed_the_path_mtu` | |
| `congestion_control_feedback_generator_unittest.cc` | `CanGenerateRtcpPacketFromTwoSsrcWithMissingPacketsAndWrap` | added | `a_window_across_the_sequence_wrap_splits_and_reads_back_in_place`, `several_streams_each_get_a_report_block` | |
| `congestion_control_feedback_generator_unittest.cc` | `ReportsFirstReceivedPacketArrivalTimeButEcnFromCePacketIfDuplicate` | have | `a_duplicate_reports_the_first_arrival_and_ce_if_any_copy_was_marked` | |
| `congestion_control_feedback_generator_unittest.cc` | `FeedbackCanBeLimitedToFractionOfSendBwe` | have | `the_send_estimate_cadence_is_sized_to_five_percent_of_the_endpoints_own_estimate` | |
| `congestion_control_feedback_generator_unittest.cc` | `FeedbackSentAtLeastEvery250msDespiteFractionLimit` | have | `the_interval_is_held_between_50_and_250_ms` | |
| `congestion_control_feedback_generator_unittest.cc` | `FractionLimitIgnoredWhenNotBandwidthLimited` | n-a | | libwebrtc keeps a send budget with debt; the fork's share sizes the interval and has no budget to leave unspent |
| `congestion_control_feedback_generator_unittest.cc` | `IgnoresZeroSendBweAndKeepsPreviousEstimate` | n-a | | Differs (opt-in `SendEstimate` cadence only): a zero estimate gives the longest interval, 250 ms, instead of keeping the previous estimate; recorded in the stream's notes |
| `congestion_control_feedback_generator_unittest.cc` | `IgnoresZeroSendBweWhenNoPreviousEstimate` | n-a | | As `IgnoresZeroSendBweAndKeepsPreviousEstimate` (the fork: 250 ms, libwebrtc: its default) |
| `congestion_control_feedback_generator_unittest.cc` | `SendRateDebtIsCappedDuringLowBweSoFeedbackRecoversImmediately` | n-a | | As `FractionLimitIgnoredWhenNotBandwidthLimited`: no send budget, so no debt |
| `congestion_control_feedback_generator_unittest.cc` | `SendsFeedbackImmediatelyWhenMaxPacketSizeReached` | have | `a_report_is_sent_early_when_waiting_would_exceed_the_path_mtu`, `the_next_report_is_full_when_a_stream_has_its_share_waiting` | |
| `congestion_control_feedback_generator_unittest.cc` | `SendsMultipleFeedbackPacketsOnLargeLossBurst` | have | `feedback_larger_than_the_budget_is_split_into_several_reports`, `a_jump_beyond_a_quarter_of_the_sequence_space_reports_the_newest_16384` | |
| `transport_feedback_adapter_unittest.cc` | `AdaptsFeedbackAndPopulatesSendTimes` | have | `twcc_feedback_matches_by_transport_wide_sequence_number` | |
| `transport_feedback_adapter_unittest.cc` | `FeedbackVectorReportsUnreceived` | have | `a_packet_reported_not_received_is_a_loss` | |
| `transport_feedback_adapter_unittest.cc` | `HandlesDroppedPackets` | have | `feedback_for_an_unknown_packet_is_ignored` | |
| `transport_feedback_adapter_unittest.cc` | `HandlesDroppedPacketsFromAnSsrc` | have | `feedback_for_an_unknown_packet_is_ignored`, `a_stream_the_feedback_does_not_cover_is_not_counted_as_lost` | |
| `transport_feedback_adapter_unittest.cc` | `FeedbackReportsIfPacketIsAudio` | n-a | | The fork's packet report carries no audio flag: its estimator does not treat audio apart |
| `transport_feedback_adapter_unittest.cc` | `ReceiveTimeWrapsBothWays` | have | `the_twcc_reference_time_is_followed_through_its_wrap`, `a_reference_time_behind_the_last_one_steps_back` | |
| `transport_feedback_adapter_unittest.cc` | `HandlesArrivalReordering` | added | `packets_reordered_across_the_wrap_keep_their_arrival_times`, `transport_wide_feedback_stays_exact_across_four_sequence_wraps` | |
| `transport_feedback_adapter_unittest.cc` | `IgnoreDuplicatePacketSentCalls` | have | `a_transmission_superseded_under_the_same_number_is_reported_lost` | A second departure under one number is a retransmission sent as it was (no RTX); the verdict goes to it |
| `transport_feedback_adapter_unittest.cc` | `ProcessSentPacketIncreaseOutstandingData` | n-a | | libwebrtc counts bytes in flight for its congestion window pushback; the fork has no congestion window and its history reports packets, not data in flight |
| `transport_feedback_adapter_unittest.cc` | `TransportPacketFeedbackHasDataInFlight` | n-a | | As `ProcessSentPacketIncreaseOutstandingData` |
| `transport_feedback_adapter_unittest.cc` | `HandlesReorderedFeedbackPackets` | have | `a_gap_in_the_feedback_packet_count_is_a_lost_feedback_packet` | A count behind the last one is a reordered message, not a loss |
| `transport_feedback_adapter_unittest.cc` | `VideoRtxIsNotAmbiguous` | have | `rtx_and_fec_packets_are_numbered_and_recorded` | |
