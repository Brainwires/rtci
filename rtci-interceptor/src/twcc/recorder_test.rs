//! Edge cases of the transport-wide feedback builder: chunk limits, symbol-size changes, delta
//! limits and rounding, sequence number wraps (forwards, backwards, inside one message), jumps,
//! reordering, the feedback packet count and the reference time wrap.
//!
//! The cases are libwebrtc's (`modules/rtp_rtcp/source/rtcp_packet/transport_feedback_unittest.cc`,
//! `modules/remote_bitrate_estimator/transport_sequence_number_feedback_generator_unittest.cc`,
//! BSD-3) and pion interceptor's (`pkg/twcc/twcc_test.go`, MIT), re-expressed against this
//! builder; `docs/conformance/libwebrtc-feedback-parity.md` maps them. Each message is checked
//! as the sender reads it: marshalled, parsed and converted.

use super::*;
use crate::rtpfb::convert::{FeedbackTimeline, convert_twcc};
use crate::rtpfb::history::History;
use shared::marshal::{Marshal, MarshalSize, Unmarshal};

/// The transport-wide feedback inside a built packet.
fn twcc(packet: &dyn rtcp::Packet) -> TransportLayerCc {
    packet
        .as_any()
        .downcast_ref::<TransportLayerCc>()
        .expect("transport-wide feedback")
        .clone()
}

/// The feedback as the sender gets it: marshalled and parsed.
fn wire(feedback: &TransportLayerCc) -> TransportLayerCc {
    let mut raw = feedback.marshal().expect("the feedback marshals");
    TransportLayerCc::unmarshal(&mut raw).expect("and parses")
}

/// `(sequence number, arrived)` of every packet a message describes, in order.
fn statuses(feedback: &TransportLayerCc) -> Vec<(u16, bool)> {
    convert_twcc(feedback)
        .iter()
        .map(|ack| (ack.sequence_number, ack.arrived))
        .collect()
}

/// A message based at sequence number 0 and time 0 holding `count` packets, each 70 ms after
/// the one before (a large delta each: two octets).
fn filled(count: u16) -> Feedback {
    let mut feedback = Feedback::new(1, 2, 0);
    feedback.set_base(0, 0);
    for sequence_number in 0..count {
        assert!(
            feedback.add_received(sequence_number, i64::from(sequence_number) * 70_000),
            "packet {sequence_number} of {count} fits"
        );
    }
    feedback
}

/// libwebrtc `TransportFeedbackMaxRle`, `TransportFeedbackMinRle`: one packet received, a run
/// not received, one received. The not-received symbols take a one-bit vector (one received and
/// 13 not received), then one run-length chunk: 8191 at most (13 bits,
/// draft-holmer-rmcat-transport-wide-cc-extensions-01 section 3.1.3), 15 at least (a shorter run
/// would have gone into a vector); the last packet takes a chunk of its own.
#[test]
fn a_run_holds_at_most_8191_packets_and_the_rest_takes_another_chunk() {
    for (run, last) in [(8191u16, 8205u16), (15, 29)] {
        let mut feedback = Feedback::new(1, 2, 0);
        feedback.set_base(0, 1_000);
        assert!(feedback.add_received(0, 1_000));
        assert!(feedback.add_received(last, 2_000));
        let built = feedback.get_rtcp();
        assert_eq!(last + 1, built.packet_status_count);
        assert_eq!(3, built.packet_chunks.len(), "{:?}", built.packet_chunks);
        match &built.packet_chunks[0] {
            PacketStatusChunk::StatusVectorChunk(vector) => {
                assert_eq!(SymbolSizeTypeTcc::OneBit, vector.symbol_size);
                let mut want = vec![SymbolTypeTcc::PacketReceivedSmallDelta];
                want.extend([SymbolTypeTcc::PacketNotReceived; 13]);
                assert_eq!(want, vector.symbol_list);
            }
            other => panic!("a one-bit vector first, not {other:?}"),
        }
        match &built.packet_chunks[1] {
            PacketStatusChunk::RunLengthChunk(chunk) => {
                assert_eq!(SymbolTypeTcc::PacketNotReceived, chunk.packet_status_symbol);
                assert_eq!(run, chunk.run_length);
            }
            other => panic!("a run of {run} next, not {other:?}"),
        }
        match &built.packet_chunks[2] {
            PacketStatusChunk::RunLengthChunk(chunk) => {
                assert_eq!(
                    SymbolTypeTcc::PacketReceivedSmallDelta,
                    chunk.packet_status_symbol
                );
                assert_eq!(1, chunk.run_length);
            }
            other => panic!("the last packet alone, not {other:?}"),
        }
        // 20 octets before the chunks, three chunks, two one-octet deltas.
        assert_eq!(28, built.marshal_size());
        assert_eq!(built, wire(&built), "the message reads back as built");
    }
}

/// libwebrtc `TransportFeedbackOneToTwoBitVector`, `...SimpleSplit`, `...Split`: a large delta
/// cannot go in a one-bit vector (section 3.1.4). Seven symbols with one take a single two-bit
/// vector; eight take that vector and a chunk for the eighth; small, large, small runs take a
/// run, a two-bit vector and a run.
#[test]
fn a_large_delta_moves_the_symbols_into_two_bit_vectors() {
    // 0 and `last`, the second 256 ticks (64 ms) after the first: a large delta.
    for (last, chunks) in [(6u16, 1usize), (7, 2)] {
        let mut feedback = Feedback::new(1, 2, 0);
        feedback.set_base(0, 0);
        assert!(feedback.add_received(0, 0));
        assert!(feedback.add_received(last, 64_000));
        let built = feedback.get_rtcp();
        assert_eq!(
            chunks,
            built.packet_chunks.len(),
            "{:?}",
            built.packet_chunks
        );
        if let PacketStatusChunk::StatusVectorChunk(vector) = &built.packet_chunks[0] {
            assert_eq!(SymbolSizeTypeTcc::TwoBit, vector.symbol_size);
            assert_eq!(7, vector.symbol_list.len());
        } else {
            panic!("a two-bit vector first: {:?}", built.packet_chunks);
        }
        assert_eq!(
            vec![
                SymbolTypeTcc::PacketReceivedSmallDelta,
                SymbolTypeTcc::PacketReceivedLargeDelta
            ],
            built
                .recv_deltas
                .iter()
                .map(|delta| delta.type_tcc_packet)
                .collect::<Vec<_>>()
        );
        // 20 octets, the chunks, a one-octet and a two-octet delta, padded to 32 bits.
        assert_eq!(
            (20 + 2 * chunks + 3).next_multiple_of(4),
            built.marshal_size()
        );
        assert_eq!(built, wire(&built));
    }

    // 22 packets 1 ms apart but the ninth, 64 ms after the eighth.
    let mut feedback = Feedback::new(1, 2, 0);
    feedback.set_base(0, 1_000);
    let mut at = 1_000;
    for sequence_number in 0..22u16 {
        if sequence_number > 0 {
            at += if sequence_number == 8 { 64_000 } else { 1_000 };
        }
        assert!(feedback.add_received(sequence_number, at));
    }
    let built = feedback.get_rtcp();
    assert_eq!(3, built.packet_chunks.len(), "{:?}", built.packet_chunks);
    // 20 + 3 chunks + 21 small deltas + 1 large, padded: 49 -> 52.
    assert_eq!(52, built.marshal_size());
    assert_eq!(built, wire(&built));
}

/// libwebrtc `TransportFeedbackCorrectlySplitsVectorChunks`: 0 to 15 packets with small deltas,
/// then one with a large delta. Every message reads back with the packets and arrival times
/// built into it.
#[test]
fn small_deltas_then_a_large_one_split_into_valid_chunks() {
    for small in 0..=15u16 {
        let mut feedback = Feedback::new(1, 2, 0);
        feedback.set_base(0, 0);
        let mut arrivals = vec![];
        for sequence_number in 0..small {
            let at = i64::from(sequence_number) * 1_000;
            assert!(feedback.add_received(sequence_number, at));
            arrivals.push(at);
        }
        let at = i64::from(small) * 1_000 + 64_000;
        assert!(feedback.add_received(small, at));
        arrivals.push(at);

        let parsed = wire(&feedback.get_rtcp());
        let acknowledgements = convert_twcc(&parsed);
        assert_eq!(usize::from(small) + 1, acknowledgements.len(), "{small}");
        for (ack, (sequence_number, at)) in acknowledgements.iter().zip((0u16..).zip(arrivals)) {
            assert_eq!(sequence_number, ack.sequence_number);
            assert_eq!(
                Some(std::time::Duration::from_micros(at as u64)),
                ack.arrival,
                "{small} small deltas: packet {sequence_number}"
            );
        }
    }
}

/// libwebrtc `TransportFeedbackAliasing`: arrivals 83 us apart, a third of a 250 us tick. The
/// deltas are rounded against the time already reported, not against the true one, so the
/// reported arrivals stay within half a tick of the truth and do not drift.
#[test]
fn deltas_finer_than_250_us_do_not_drift() {
    let mut feedback = Feedback::new(1, 2, 0);
    feedback.set_base(0, 0);
    for sequence_number in 0..100u16 {
        assert!(feedback.add_received(sequence_number, i64::from(sequence_number) * 83));
    }
    let parsed = wire(&feedback.get_rtcp());
    assert_eq!(100, parsed.recv_deltas.len());
    let mut arrival = 0i64;
    for (i, delta) in parsed.recv_deltas.iter().enumerate() {
        arrival += delta.delta;
        let truth = i as i64 * 83;
        assert!(
            (arrival - truth).abs() <= 125,
            "packet {i}: reported at {arrival} us, arrived at {truth} us"
        );
    }
}

/// libwebrtc `TransportFeedbackLimits` (delta part), section 3.1.5: a delta holds -32768 to
/// 32767 ticks of 250 us. The extremes fit and read back exactly; one tick beyond is refused
/// (the packet goes in the next message) and leaves the message as it was.
#[test]
fn the_largest_deltas_fit_and_one_tick_more_does_not() {
    // Based at 9.984 s, 156 reference ticks of 64 ms, so the negative delta stays above zero.
    let base = 9_984_000i64;
    let fresh = || {
        let mut feedback = Feedback::new(1, 2, 0);
        feedback.set_base(0, base);
        assert!(feedback.add_received(0, base));
        feedback
    };
    for ticks in [32_767i64, -32_768] {
        let mut feedback = fresh();
        assert!(
            feedback.add_received(1, base + ticks * 250),
            "{ticks} ticks"
        );
        let built = feedback.get_rtcp();
        assert_eq!(ticks * 250, built.recv_deltas[1].delta);
        assert_eq!(
            SymbolTypeTcc::PacketReceivedLargeDelta,
            built.recv_deltas[1].type_tcc_packet
        );
        // The last status vector holds only the two real symbols; the parser reads all seven
        // (the rest are 0, "not received", past the status count). Same bytes, same packets.
        let parsed = wire(&built);
        assert_eq!(built.marshal().unwrap(), parsed.marshal().unwrap());
        assert_eq!(built.recv_deltas, parsed.recv_deltas);
        assert_eq!(vec![(0, true), (1, true)], statuses(&parsed));
    }
    for ticks in [32_768i64, -32_769] {
        let mut feedback = fresh();
        assert!(
            !feedback.add_received(1, base + ticks * 250),
            "{ticks} ticks"
        );
        assert_eq!(1, feedback.sequence_number_count, "{ticks} ticks");
        assert_eq!(vec![(0, true)], statuses(&wire(&feedback.get_rtcp())));
    }
}

/// libwebrtc `TransportFeedbackRespectsMaxSize`: a message too full for the next packet ends
/// with its last received packet. The not-received run before the refused packet is not left
/// behind in it, and the message stays within `MAX_FEEDBACK_OCTETS` whatever the gap.
#[test]
fn a_full_message_ends_with_its_last_received_packet() {
    // How many 70 ms packets fit.
    let mut probe = Feedback::new(1, 2, 0);
    probe.set_base(0, 0);
    let mut fit = 0u16;
    while probe.add_received(fit, i64::from(fit) * 70_000) {
        fit += 1;
    }
    assert!(fit > 400, "{fit} packets fit");

    let mut refused = 0;
    for count in fit - 12..fit {
        let mut feedback = filled(count);
        let last = i64::from(count - 1) * 70_000;
        // 20000 not received, then one 1 ms after the last.
        let accepted = feedback.add_received(count + 20_000, last + 1_000);
        if accepted {
            assert_eq!(count + 20_001, feedback.sequence_number_count);
        } else {
            refused += 1;
            assert_eq!(
                count, feedback.sequence_number_count,
                "a refused packet adds no status, not even the run before it"
            );
        }
        let built = feedback.get_rtcp();
        assert!(
            built.marshal_size() <= MAX_FEEDBACK_OCTETS,
            "{count} packets and a gap: {} octets",
            built.marshal_size()
        );
        let statuses = statuses(&wire(&built));
        assert_eq!(
            Some(true),
            statuses.last().map(|(_, arrived)| *arrived),
            "{count} packets: the message ends with a received packet"
        );
    }
    assert!(refused > 0, "the gap was refused at least once");
}

/// libwebrtc `TransportFeedbackOneBitVectorWrapReceived` / `...WrapMissing`: one message runs
/// across the wrap of the 16-bit sequence number, with and without packets lost at it.
#[test]
fn a_message_runs_across_the_sequence_number_wrap() {
    let cases: [(&[u16], &[u16]); 2] = [
        (&[65533, 65534, 65535, 0, 1, 2], &[]),
        (&[65533, 65534, 1, 2], &[65535, 0]),
    ];
    for (received, lost) in cases {
        let mut recorder = Recorder::new(5000);
        for (i, &sequence_number) in received.iter().enumerate() {
            recorder.record(1234, sequence_number, 64_000 + i as i64 * 1_000);
        }
        let packets = recorder.build_feedback_packet();
        assert_eq!(1, packets.len());
        let feedback = wire(&twcc(packets[0].as_ref()));
        assert_eq!(65533, feedback.base_sequence_number);
        assert_eq!(6, feedback.packet_status_count);
        let statuses = statuses(&feedback);
        let got_received: Vec<u16> = statuses
            .iter()
            .filter(|(_, arrived)| *arrived)
            .map(|(sequence_number, _)| *sequence_number)
            .collect();
        let got_lost: Vec<u16> = statuses
            .iter()
            .filter(|(_, arrived)| !*arrived)
            .map(|(sequence_number, _)| *sequence_number)
            .collect();
        assert_eq!(received, &got_received[..]);
        assert_eq!(lost, &got_lost[..]);
    }
}

/// A backward wrap in small (libwebrtc `ResendsTimestampsOnReordering`, across zero): after 2
/// was reported, a late 65535
/// moves the base back across zero. The next message starts at 65535; 0 and 1 are not
/// received, and 2 is "not received" as the draft has it for a packet already reported
/// (section 3.1.1; libwebrtc re-sends its timestamp, `with_rereport_received`).
#[test]
fn a_late_packet_from_before_the_wrap_moves_the_base_back_across_zero() {
    let mut recorder = Recorder::new(5000);
    recorder.record(1234, 2, 64_000);
    let first = recorder.build_feedback_packet();
    assert_eq!(vec![(2, true)], statuses(&wire(&twcc(first[0].as_ref()))));

    recorder.record(1234, 65535, 65_000);
    recorder.record(1234, 3, 66_000);
    let second = recorder.build_feedback_packet();
    assert_eq!(1, second.len());
    let feedback = wire(&twcc(second[0].as_ref()));
    assert_eq!(65535, feedback.base_sequence_number);
    assert_eq!(
        vec![(65535, true), (0, false), (1, false), (2, false), (3, true)],
        statuses(&feedback)
    );
}

/// libwebrtc `HandlesReorderingAndWrap`: packets reordered across the wrap are reported in
/// sequence order, each with its own arrival time: a packet that arrived before the one ahead of
/// it has a negative (large) delta.
#[test]
fn packets_reordered_across_the_wrap_keep_their_arrival_times() {
    let arrivals = [
        (0u16, 100_000i64),
        (65534, 101_000),
        (1, 102_500),
        (65535, 103_000),
        (2, 104_000),
    ];
    let mut recorder = Recorder::new(5000);
    for (sequence_number, at) in arrivals {
        recorder.record(1234, sequence_number, at);
    }
    let packets = recorder.build_feedback_packet();
    assert_eq!(1, packets.len());
    let feedback = wire(&twcc(packets[0].as_ref()));
    assert_eq!(65534, feedback.base_sequence_number);
    assert_eq!(5, feedback.packet_status_count);
    assert!(
        feedback.recv_deltas.iter().any(|delta| delta.delta < 0),
        "0 arrived before 65535: a negative delta"
    );

    let acknowledgements = convert_twcc(&feedback);
    let reported: Vec<(u16, i64)> = acknowledgements
        .iter()
        .map(|ack| {
            (
                ack.sequence_number,
                ack.arrival.expect("arrived with a time").as_micros() as i64,
            )
        })
        .collect();
    let mut expected: Vec<(u16, i64)> = arrivals.to_vec();
    expected.sort_by_key(|(sequence_number, _)| sequence_number.wrapping_sub(65534));
    // Arrival times are on the receiver's clock: compare them from the first one.
    let origin = reported[0].1 - expected[0].1;
    assert_eq!(
        expected,
        reported
            .iter()
            .map(|(sequence_number, at)| (*sequence_number, at - origin))
            .collect::<Vec<_>>()
    );
}

/// libwebrtc `SequenceNumberJumpsDeletesAll` / `GrowsBufferAndRemoveOld` (arrival map): after
/// two forward jumps of less than half the sequence space, the next message describes no more
/// than the 2^15 packets the arrival map keeps; both new packets are in it, the old ones are
/// not described again.
#[test]
fn a_message_never_reaches_back_more_than_2_pow_15_packets() {
    let mut recorder = Recorder::new(5000);
    for sequence_number in 0..10u16 {
        recorder.record(
            1234,
            sequence_number,
            64_000 + i64::from(sequence_number) * 1_000,
        );
    }
    assert_eq!(1, recorder.build_feedback_packet().len());

    recorder.record(1234, 30_000, 100_000);
    recorder.record(1234, 60_000, 101_000);
    let feedbacks: Vec<TransportLayerCc> = recorder
        .build_feedback_packet()
        .iter()
        .map(|packet| wire(&twcc(packet.as_ref())))
        .collect();
    assert!(!feedbacks.is_empty());
    let received: Vec<u16> = feedbacks
        .iter()
        .flat_map(statuses)
        .filter(|(_, arrived)| *arrived)
        .map(|(sequence_number, _)| sequence_number)
        .collect();
    assert_eq!(vec![30_000, 60_000], received);
    let first = feedbacks[0].base_sequence_number;
    assert!(
        u32::from(60_000u16.wrapping_sub(first)) < 1 << 15,
        "the first message starts at {first}"
    );
    let described: u32 = feedbacks
        .iter()
        .map(|feedback| u32::from(feedback.packet_status_count))
        .sum();
    assert!(described <= 1 << 15, "{described} statuses");
}

/// Section 3.1: the feedback packet count is 8 bits and goes up by one per message, so it wraps
/// after 255; the sender reads a wrap as consecutive, and a gap across the wrap as the messages
/// it misses.
#[test]
fn the_feedback_packet_count_wraps_after_255() {
    let mut recorder = Recorder::new(5000);
    let mut history = History::new();
    let mut counts = vec![];
    let mut missed = 0u32;
    for sequence_number in 0..300u16 {
        recorder.record(
            1234,
            sequence_number,
            64_000 + i64::from(sequence_number) * 1_000,
        );
        for packet in recorder.build_feedback_packet() {
            let feedback = wire(&twcc(packet.as_ref()));
            counts.push(feedback.fb_pkt_count);
            missed += u32::from(history.on_twcc_feedback_count(feedback.fb_pkt_count));
        }
    }
    assert_eq!(300, counts.len());
    assert_eq!(&[254, 255, 0, 1], &counts[254..258]);
    assert!(
        counts
            .windows(2)
            .all(|pair| pair[1] == pair[0].wrapping_add(1))
    );
    assert_eq!(0, missed, "a wrap of the count is not a lost message");

    let mut history = History::new();
    history.on_twcc_feedback_count(254);
    assert_eq!(2, history.on_twcc_feedback_count(1), "255 and 0 were lost");
}

/// libwebrtc `BaseTimeIsConsistentAcrossMultiplePackets`, section 3.1: the reference time is
/// 24 bits of 64 ms and wraps every 12.4 days. Messages built across the wrap carry a reference
/// time that fits the field, and the sender's arrival times run on across it.
#[test]
fn arrivals_run_on_across_the_reference_time_wrap() {
    const WRAP_US: i64 = (1 << 24) * 64_000;
    let mut recorder = Recorder::new(5000);
    let mut timeline = FeedbackTimeline::new();
    let mut references = vec![];
    let mut arrivals = vec![];
    let mut at = WRAP_US - 1_000_000;
    let mut sequence_number = 0u16;
    while at < WRAP_US + 1_000_000 {
        recorder.record(1234, sequence_number, at);
        sequence_number += 1;
        at += 20_000;
        if sequence_number.is_multiple_of(5) {
            for packet in recorder.build_feedback_packet() {
                let feedback = wire(&twcc(packet.as_ref()));
                references.push(feedback.reference_time);
                for ack in timeline.convert_twcc(&feedback) {
                    assert!(ack.arrived);
                    arrivals.push((ack.sequence_number, ack.arrival.expect("a time")));
                }
            }
        }
    }
    assert!(
        references.iter().any(|&reference| reference >= 0xFF_FFF0)
            && references.iter().any(|&reference| reference < 0x10),
        "messages on both sides of the wrap: {references:x?}"
    );
    assert!(references.iter().all(|&reference| reference <= 0xFF_FFFF));
    assert_eq!(100, arrivals.len());
    let (_, first) = arrivals[0];
    for (sequence_number, arrival) in &arrivals {
        assert_eq!(
            std::time::Duration::from_micros(u64::from(*sequence_number) * 20_000),
            *arrival - first,
            "packet {sequence_number}"
        );
    }
}

/// libwebrtc `HandlesMalformedSequenceNumbers` and `HandlesBackwardsWrappingSequenceNumbers`
/// (chromium:949020): thirty packets, three seconds apart, jump 20000 sequence numbers at a
/// time, forwards (so the unwrapped numbers span about 650000) or backwards. Only what the
/// arrival map's 2^15 window keeps is fed back: the newest two forwards, the first two
/// backwards (everything after them is older than the window), each at its own time.
#[test]
fn jumps_of_20000_feed_back_only_the_window_the_map_keeps() {
    let cases: [([u16; 3], [u16; 2], i64); 2] = [
        ([0, 20_000, 40_000], [20_019, 40_019], 1_000_000),
        ([0, 40_000, 20_000], [40_010, 10], -1_000_000),
    ];
    for (offsets, want, step) in cases {
        let mut recorder = Recorder::new(5000);
        for i in 0..10u16 {
            for (k, offset) in offsets.iter().enumerate() {
                let at = (3 * i64::from(i) + k as i64) * 1_000_000;
                recorder.record(1234, 10 + offset + i, at);
            }
        }
        let packets = recorder.build_feedback_packet();
        assert_eq!(1, packets.len(), "{offsets:?}");
        let feedback = wire(&twcc(packets[0].as_ref()));
        let base = feedback.base_sequence_number;
        assert!(
            want[0].wrapping_sub(base) < 1 << 15 && want[1].wrapping_sub(base) < 1 << 15,
            "{offsets:?}: the message starts at {base}, within 2^15 before both"
        );
        let received: Vec<(u16, i64)> = convert_twcc(&feedback)
            .iter()
            .filter(|ack| ack.arrived)
            .map(|ack| {
                (
                    ack.sequence_number,
                    ack.arrival.expect("a time").as_micros() as i64,
                )
            })
            .collect();
        assert_eq!(
            want.to_vec(),
            received.iter().map(|(seq, _)| *seq).collect::<Vec<_>>(),
            "{offsets:?}"
        );
        assert_eq!(step, received[1].1 - received[0].1, "{offsets:?}");
    }
}

/// libwebrtc `SequenceNumberJumpsDeletesAll` and `InsertsWithinBuffer` (arrival map): a packet
/// inside the held range fills its slot; one 2^15 or more past the end forgets every older
/// arrival, so nothing before it is reported received again; the next packets after it are
/// kept with their gaps.
#[test]
fn a_jump_past_the_arrival_window_forgets_every_older_arrival() {
    use super::super::arrival_time_map::PacketArrivalTimeMap;

    let mut map = PacketArrivalTimeMap::new();
    for sequence_number in [0i64, 1, 2, 5] {
        map.add_packet(sequence_number, 1_000 * sequence_number);
    }
    map.add_packet(3, 3_000);
    assert!(map.has_received(3) && !map.has_received(4));
    assert_eq!(
        (0, 6),
        (map.begin_sequence_number(), map.end_sequence_number())
    );

    // The unwrapper's largest step forwards: half the sequence space.
    let far = 5 + (1 << 15);
    map.add_packet(far, 99_000);
    assert_eq!(
        (far, far + 1),
        (map.begin_sequence_number(), map.end_sequence_number())
    );
    assert_eq!(Some((far, 99_000)), map.find_next_at_or_after(0));
    for old in [0, 1, 2, 3, 5] {
        assert!(!map.has_received(old), "{old} was forgotten");
    }
    map.add_packet(far + 3, 99_300);
    assert!(map.has_received(far + 3));
    assert!(!map.has_received(far + 1) && !map.has_received(far + 2));
    assert_eq!(Some((far + 3, 99_300)), map.find_next_at_or_after(far + 1));
}
