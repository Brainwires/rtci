//! The loss-driven FEC rate in a chain: the receiver's reported loss sets how many repair
//! packets each block gets, none when nothing is lost (draft-ietf-payload-flexible-fec-scheme-03
//! section 8, RFC 8627 section 8, RFC 5109 section 12), and the FEC sent is taken out of the
//! congestion controller's target on its way to the application, so media and FEC together
//! stay at the target.

use rtci_interceptor::{
    Attribute, AttributedPacket, FlexFec03SendBuilder, FlexFecHeader, FlexFecProtection,
    FlexFecSendBuilder, Interceptor, Packet, RTCPFeedback, Registry, RtcpSessionEvent, Slot,
    StreamInfo, TaggedPacket, UlpfecPacket, UlpfecSendBuilder,
};
use rtcp::receiver_report::ReceiverReport;
use rtcp::reception_report::ReceptionReport;
use sansio::Protocol;
use shared::TransportContext;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

const MEDIA_SSRC: u32 = 1000;
const REPAIR_SSRC: u32 = 2000;
const MEDIA_PT: u8 = 96;
const REPAIR_PT: u8 = 98;

fn stream(mime_type_fec: &str) -> StreamInfo {
    StreamInfo {
        ssrc: MEDIA_SSRC,
        ssrc_fec: Some(REPAIR_SSRC),
        payload_type: MEDIA_PT,
        payload_type_fec: Some(REPAIR_PT),
        mime_type: "video/VP8".to_owned(),
        mime_type_fec: mime_type_fec.to_owned(),
        sdp_fmtp_line_fec: "repair-window=200000".to_owned(),
        clock_rate: 90_000,
        ..Default::default()
    }
}

/// `stream`, with NACK and an RTX stream negotiated: a lost packet can be repaired by RTX.
fn stream_with_rtx(mime_type_fec: &str) -> StreamInfo {
    StreamInfo {
        ssrc_rtx: Some(3000),
        payload_type_rtx: Some(97),
        rtcp_feedback: vec![RTCPFeedback {
            typ: "nack".to_owned(),
            parameter: String::new(),
        }],
        ..stream(mime_type_fec)
    }
}

/// A VP8 payload (RFC 7741 section 4.2) of temporal layer `layer`: X, then T, then TID.
fn vp8_of_layer(layer: u8) -> Vec<u8> {
    let mut payload = vec![0x90, 0x20, layer << 6];
    payload.extend([0x55u8; 997]);
    payload
}

struct Harness {
    chain: Box<dyn Interceptor>,
    epoch: Instant,
    next_seq: u16,
}

impl Harness {
    fn new(chain: Box<dyn Interceptor>, info: &StreamInfo) -> Self {
        let mut harness = Self {
            chain,
            epoch: Instant::now(),
            next_seq: 0,
        };
        harness.chain.bind_local_stream(info);
        harness
    }

    /// Sends `count` media packets 10 ms apart from `at_ms`; returns (media, repair) packets
    /// that came out and their repair octets.
    fn send(&mut self, at_ms: u64, count: u16) -> (usize, usize, usize) {
        self.send_every(at_ms, count, 10)
    }

    /// Sends `count` media packets `interval_ms` apart from `at_ms`, as [`Self::send`].
    fn send_every(&mut self, at_ms: u64, count: u16, interval_ms: u64) -> (usize, usize, usize) {
        let (mut media, mut repair, mut octets) = (0, 0, 0);
        for n in 0..count {
            let seq = self.next_seq;
            self.next_seq = self.next_seq.wrapping_add(1);
            self.chain
                .handle_write(TaggedPacket {
                    now: self.epoch + Duration::from_millis(at_ms + u64::from(n) * interval_ms),
                    transport: TransportContext::default(),
                    message: AttributedPacket::new(Packet::Rtp(rtp::Packet {
                        header: rtp::header::Header {
                            version: 2,
                            payload_type: MEDIA_PT,
                            sequence_number: seq,
                            timestamp: u32::from(seq) * 3000,
                            ssrc: MEDIA_SSRC,
                            ..Default::default()
                        },
                        payload: vec![0x55u8; 1000].into(),
                    })),
                })
                .unwrap();
            while let Some(out) = self.chain.poll_write() {
                if let Packet::Rtp(rtp) = &out.message.packet {
                    if rtp.header.ssrc == MEDIA_SSRC {
                        media += 1;
                    } else {
                        repair += 1;
                        octets += rtp.payload.len();
                    }
                }
            }
        }
        (media, repair, octets)
    }

    /// Sends `count` media packets 10 ms apart from `at_ms`, the payload of each from
    /// `payload` (by sequence number); returns the media packets, the repair packets, and the
    /// sequence numbers the repair packets protect (ULPFEC and RFC 8627 FlexFEC).
    fn send_payloads(
        &mut self,
        at_ms: u64,
        count: u16,
        payload: impl Fn(u16) -> Vec<u8>,
    ) -> (usize, usize, BTreeSet<u16>) {
        let (mut media, mut repair, mut protected) = (0, 0, BTreeSet::new());
        for n in 0..count {
            let seq = self.next_seq;
            self.next_seq = self.next_seq.wrapping_add(1);
            self.chain
                .handle_write(TaggedPacket {
                    now: self.epoch + Duration::from_millis(at_ms + u64::from(n) * 10),
                    transport: TransportContext::default(),
                    message: AttributedPacket::new(Packet::Rtp(rtp::Packet {
                        header: rtp::header::Header {
                            version: 2,
                            payload_type: MEDIA_PT,
                            sequence_number: seq,
                            timestamp: u32::from(seq) * 3000,
                            ssrc: MEDIA_SSRC,
                            marker: true,
                            ..Default::default()
                        },
                        payload: payload(seq).into(),
                    })),
                })
                .unwrap();
            while let Some(out) = self.chain.poll_write() {
                if let Packet::Rtp(rtp) = &out.message.packet {
                    if rtp.header.ssrc == MEDIA_SSRC {
                        media += 1;
                        continue;
                    }
                    repair += 1;
                    // An RFC 8627 repair packet names the protected SSRC in its CSRC list; a
                    // ULPFEC packet has none.
                    if !rtp.header.csrc.is_empty() {
                        if let Ok(FlexFecHeader::Repair { blocks, .. }) =
                            FlexFecHeader::parse(&rtp.header.csrc, &rtp.payload)
                        {
                            for block in blocks {
                                protected.extend(block.sequence_numbers());
                            }
                        }
                    } else if let Ok(fec) = UlpfecPacket::parse(&rtp.payload) {
                        for level in &fec.levels {
                            protected.extend(
                                level
                                    .offsets()
                                    .map(|offset| fec.sn_base.wrapping_add(offset as u16)),
                            );
                        }
                    }
                }
            }
        }
        (media, repair, protected)
    }

    /// The RTCP session's round trip measurement to the receiver of the media stream.
    fn round_trip(&mut self, at_ms: u64, rtt: Duration) {
        self.chain
            .handle_read(TaggedPacket {
                now: self.epoch + Duration::from_millis(at_ms),
                transport: TransportContext::default(),
                message: AttributedPacket::new(Packet::Rtcp(vec![])).with(Attribute::Custom(
                    Arc::new(RtcpSessionEvent::RoundTripTime {
                        ssrc: MEDIA_SSRC,
                        rtt,
                    }),
                )),
            })
            .unwrap();
        while self.chain.poll_read().is_some() {}
    }

    /// Transport-wide feedback: `runs` of (lost, then received) packets, from transport-wide
    /// sequence number `base`.
    fn transport_feedback(&mut self, at_ms: u64, base: u16, runs: &[(u16, u16)]) {
        use rtcp::transport_feedbacks::transport_layer_cc::{
            PacketStatusChunk, RecvDelta, RunLengthChunk, SymbolTypeTcc, TransportLayerCc,
        };
        let chunk = |symbol, run_length| {
            PacketStatusChunk::RunLengthChunk(RunLengthChunk {
                packet_status_symbol: symbol,
                run_length,
                ..Default::default()
            })
        };
        let mut packet_chunks = Vec::new();
        let mut recv_deltas = Vec::new();
        let mut count = 0u16;
        for &(lost, received) in runs {
            packet_chunks.push(chunk(SymbolTypeTcc::PacketNotReceived, lost));
            packet_chunks.push(chunk(SymbolTypeTcc::PacketReceivedSmallDelta, received));
            recv_deltas.extend((0..received).map(|_| RecvDelta {
                delta: 1000,
                ..Default::default()
            }));
            count += lost + received;
        }
        self.chain
            .handle_read(TaggedPacket {
                now: self.epoch + Duration::from_millis(at_ms),
                transport: TransportContext::default(),
                message: AttributedPacket::new(Packet::Rtcp(vec![Box::new(TransportLayerCc {
                    sender_ssrc: 0x7777,
                    media_ssrc: MEDIA_SSRC,
                    base_sequence_number: base,
                    packet_status_count: count,
                    packet_chunks,
                    recv_deltas,
                    ..Default::default()
                })])),
            })
            .unwrap();
        while self.chain.poll_read().is_some() {}
    }

    /// The receiver's report on the media stream: `fraction_lost` in 1/256.
    fn report(&mut self, at_ms: u64, fraction_lost: u8) {
        self.chain
            .handle_read(TaggedPacket {
                now: self.epoch + Duration::from_millis(at_ms),
                transport: TransportContext::default(),
                message: AttributedPacket::new(Packet::Rtcp(vec![Box::new(ReceiverReport {
                    ssrc: 0x7777,
                    reports: vec![ReceptionReport {
                        ssrc: MEDIA_SSRC,
                        fraction_lost,
                        ..Default::default()
                    }],
                    ..Default::default()
                })])),
            })
            .unwrap();
        while self.chain.poll_read().is_some() {}
    }

    /// The target the application is told when the congestion controller announces
    /// `bits_per_second` at `at_ms`.
    fn target_seen(&mut self, at_ms: u64, bits_per_second: f64) -> f64 {
        self.chain
            .handle_read(TaggedPacket {
                now: self.epoch + Duration::from_millis(at_ms),
                transport: TransportContext::default(),
                message: AttributedPacket::new(Packet::Rtcp(vec![]))
                    .with(Attribute::TargetBitrateChanged { bits_per_second }),
            })
            .unwrap();
        let mut seen = None;
        while let Some(msg) = self.chain.poll_read() {
            for attribute in &msg.message.attributes {
                if let Attribute::TargetBitrateChanged { bits_per_second } = attribute {
                    seen = Some(*bits_per_second);
                }
            }
        }
        seen.expect("the target is passed on")
    }
}

fn flexfec03(adaptive: bool) -> Box<dyn Interceptor> {
    Box::new(
        Registry::new()
            .with(
                Slot::FecEncoder,
                FlexFec03SendBuilder::new()
                    .with_num_media_packets(10)
                    .with_num_fec_packets(1)
                    .with_adaptive_rate(adaptive)
                    .build(),
            )
            .build(),
    )
}

/// draft-03 section 8: "SHOULD" not send repair that would not help, and adjust the amount
/// of FEC to the loss. Before any report the configured amount goes (one per ten); a report of
/// no loss stops the repair; 20% loss raises it to four per ten; the bound is half the block.
#[test]
fn the_receivers_loss_sets_how_much_flexfec_is_sent() {
    let mut h = Harness::new(flexfec03(true), &stream("video/flexfec-03"));
    assert_eq!(h.send(0, 100).1, 10, "configured: one per block of ten");

    h.report(1000, 0);
    assert_eq!(h.send(1000, 100).1, 0, "no loss, no repair");

    // Smoothed over reports (weight 0.3): after the report of no loss, four of 20%.
    for n in 0..4 {
        h.report(2000 + n, 51);
    }
    let (media, repair, _) = h.send(2000, 100);
    assert_eq!(media, 100);
    assert_eq!(repair, 40, "four per block of ten at 20% loss");

    h.report(3000, 230); // 90%
    assert_eq!(h.send(3000, 100).1, 50, "at most half the block");
}

/// `with_adaptive_rate(false)`: the configured amount whatever the loss.
#[test]
fn a_fixed_flexfec_rate_ignores_the_loss() {
    let mut h = Harness::new(flexfec03(false), &stream("video/flexfec-03"));
    h.report(0, 0);
    assert_eq!(h.send(0, 100).1, 10);
    h.report(1000, 128);
    assert_eq!(h.send(1000, 100).1, 10);
}

/// RFC 5109 section 12: FEC "MUST NOT substantially increase the total bandwidth (media and
/// FEC) as network loss increases". The repair bit rate of the last second is taken out of the
/// target the application encodes at, so the media gives way to the FEC.
#[test]
fn the_fec_bit_rate_is_taken_out_of_the_target_the_application_sees() {
    let mut h = Harness::new(flexfec03(true), &stream("video/flexfec-03"));
    h.report(0, 51);
    h.report(1, 51);
    h.report(2, 51);
    let (_, repair, octets) = h.send(0, 100);
    assert!(repair > 0);
    let seen = h.target_seen(990, 2_000_000.0);
    let fec_bps = octets as f64 * 8.0;
    assert!(
        seen < 2_000_000.0 - 0.8 * fec_bps && seen > 2_000_000.0 - 1.5 * fec_bps,
        "the target loses the repair rate: {seen} ({fec_bps} bit/s of FEC)"
    );
    // Without FEC in the last second, the target passes as it is.
    h.report(1000, 0);
    assert_eq!(h.target_seen(3000, 2_000_000.0), 2_000_000.0);
}

/// RFC 8627 section 8 ("SHOULD [...] adjust the amount [...] of FEC from the observed loss
/// rate"): flexible masks get as many repair packets as the loss asks for.
#[test]
fn the_receivers_loss_sets_how_much_rfc_8627_flexfec_is_sent() {
    let chain = Box::new(
        Registry::new()
            .with(
                Slot::FecEncoder,
                FlexFecSendBuilder::new()
                    .with_protection(FlexFecProtection::Mask {
                        media_packets: 10,
                        fec_packets: 1,
                    })
                    .build(),
            )
            .build(),
    );
    let mut h = Harness::new(chain, &stream("video/flexfec"));
    assert_eq!(h.send(0, 100).1, 10);
    h.report(1000, 0);
    assert_eq!(h.send(1000, 100).1, 0);
    // Smoothed over reports (weight 0.3): after the report of no loss, four of 20%.
    for n in 0..4 {
        h.report(2000 + n, 51);
    }
    assert_eq!(h.send(2000, 100).1, 40);
}

/// RFC 5109 section 12: "users of this payload format MUST monitor packet loss": ULPFEC (here
/// in its own stream) follows the reported loss the same way.
#[test]
fn the_receivers_loss_sets_how_much_ulpfec_is_sent() {
    let chain = Box::new(
        Registry::new()
            .with(
                Slot::FecEncoder,
                UlpfecSendBuilder::stream()
                    .with_num_media_packets(10)
                    .with_num_fec_packets(1)
                    .build(),
            )
            .build(),
    );
    let mut h = Harness::new(chain, &stream("video/ulpfec"));
    assert_eq!(h.send(0, 100).1, 10);
    h.report(1000, 0);
    assert_eq!(h.send(1000, 100).1, 0);
    // Smoothed over reports (weight 0.3): after the report of no loss, four of 20%.
    for n in 0..4 {
        h.report(2000 + n, 51);
    }
    assert_eq!(h.send(2000, 100).1, 40);
}

/// The three FEC senders, adaptive, flexible masks / blocks of ten packets and one repair
/// packet, with `latency_budget`.
fn adaptive_senders(latency_budget: Option<Duration>) -> Vec<(&'static str, Box<dyn Interceptor>)> {
    let chain = |interceptor: Box<dyn Interceptor>| -> Box<dyn Interceptor> { interceptor };
    vec![
        (
            "video/flexfec-03",
            chain(Box::new(
                Registry::new()
                    .with(
                        Slot::FecEncoder,
                        FlexFec03SendBuilder::new()
                            .with_num_media_packets(10)
                            .with_num_fec_packets(1)
                            .with_latency_budget(latency_budget)
                            .build(),
                    )
                    .build(),
            )),
        ),
        (
            "video/flexfec",
            chain(Box::new(
                Registry::new()
                    .with(
                        Slot::FecEncoder,
                        FlexFecSendBuilder::new()
                            .with_protection(FlexFecProtection::Mask {
                                media_packets: 10,
                                fec_packets: 1,
                            })
                            .with_latency_budget(latency_budget)
                            .build(),
                    )
                    .build(),
            )),
        ),
        (
            "video/ulpfec",
            chain(Box::new(
                Registry::new()
                    .with(
                        Slot::FecEncoder,
                        UlpfecSendBuilder::stream()
                            .with_num_media_packets(10)
                            .with_num_fec_packets(1)
                            .with_latency_budget(latency_budget)
                            .build(),
                    )
                    .build(),
            )),
        ),
    ]
}

/// RFC 8854 section 8: "WebRTC implementations SHOULD prefer using RTX or Flexible FEC
/// retransmissions instead of FEC when the connection RTT is within the application's latency
/// budget, and otherwise SHOULD only transmit the amount of FEC needed to protect against the
/// observed packet loss". With 20% loss reported, a stream with RTX gets no FEC while the
/// round trip the RTCP session measured is within the budget (150 ms by default), and FEC by
/// the loss once it is beyond; a stream without RTX keeps its FEC; with no budget the
/// application pays for FEC whatever the round trip.
#[test]
fn within_the_latency_budget_a_stream_with_rtx_is_left_to_retransmission() {
    for (mime_type_fec, chain) in
        adaptive_senders(Some(rtci_interceptor::FEC_DEFAULT_LATENCY_BUDGET))
    {
        let mut h = Harness::new(chain, &stream_with_rtx(mime_type_fec));
        for n in 0..8 {
            h.report(n, 51);
        }
        assert_eq!(
            h.send(0, 100).1,
            40,
            "{mime_type_fec}: precondition, the loss asks for FEC"
        );
        h.round_trip(1000, Duration::from_millis(60));
        assert_eq!(
            h.send(1000, 100).1,
            0,
            "{mime_type_fec}: RTX repairs within the budget"
        );
        h.round_trip(2000, Duration::from_millis(400));
        assert_eq!(
            h.send(2000, 100).1,
            40,
            "{mime_type_fec}: beyond the budget, FEC"
        );
    }
    for (mime_type_fec, chain) in
        adaptive_senders(Some(rtci_interceptor::FEC_DEFAULT_LATENCY_BUDGET))
    {
        let mut h = Harness::new(chain, &stream(mime_type_fec));
        for n in 0..8 {
            h.report(n, 51);
        }
        h.round_trip(10, Duration::from_millis(60));
        assert_eq!(
            h.send(0, 100).1,
            40,
            "{mime_type_fec}: no RTX, the FEC stays"
        );
    }
    for (mime_type_fec, chain) in adaptive_senders(None) {
        let mut h = Harness::new(chain, &stream_with_rtx(mime_type_fec));
        for n in 0..8 {
            h.report(n, 51);
        }
        h.round_trip(10, Duration::from_millis(60));
        assert_eq!(
            h.send(0, 100).1,
            40,
            "{mime_type_fec}: no budget, proactive FEC"
        );
    }
}

/// RFC 8627 section 8: "the applications MUST NOT arbitrarily increase the amount of FEC
/// protection since doing so may lead to a congestion collapse. If desired, stronger FEC
/// protection MAY be applied only after the source rate has been reduced." With a congestion
/// controller's target of 800 kbit/s and a source at it (100 packets of 1012 octets a second,
/// about 810 kbit/s), the 20% loss the receiver reports asks for four repair packets per block
/// of ten: about 324 kbit/s more, which the target has no room for while the source sends as it
/// did. No stronger FEC leaves; the application is told a target that leaves room for it
/// (800 kbit/s less the FEC asked for). Once the source has halved its rate the stronger FEC
/// fits within the target, and goes. Each of the three FEC senders.
#[test]
fn stronger_fec_waits_until_the_source_rate_has_been_reduced() {
    const TARGET: f64 = 800_000.0;
    for (mime_type_fec, chain) in adaptive_senders(None) {
        let mut h = Harness::new(chain, &stream(mime_type_fec));
        assert_eq!(
            h.target_seen(0, TARGET),
            TARGET,
            "{mime_type_fec}: nothing sent yet, nothing taken out"
        );
        assert_eq!(
            h.send(0, 100).1,
            10,
            "{mime_type_fec}: precondition, the configured amount before any report"
        );
        h.report(995, 0);
        assert_eq!(
            h.send(1000, 100).1,
            0,
            "{mime_type_fec}: precondition, no loss, no repair"
        );
        // Smoothed over reports (weight 0.3): after the report of no loss, four of 20% ask for
        // four repair packets per block (the amount the other tests of this file see).
        for n in 0..4 {
            h.report(1995 + n, 51);
        }
        assert_eq!(
            h.send(2000, 100).1,
            0,
            "{mime_type_fec}: the source has not given up the rate the stronger FEC needs"
        );
        let seen = h.target_seen(2995, TARGET);
        assert!(
            seen < TARGET - 300_000.0 && seen > TARGET - 350_000.0,
            "{mime_type_fec}: the application is asked to make room for the FEC: {seen}"
        );
        // The source halves its rate (a packet every 20 ms): after a second of it, the stronger
        // FEC fits within the target.
        h.send_every(3000, 50, 20);
        let (media, repair, _) = h.send_every(4000, 50, 20);
        assert_eq!(media, 50);
        assert_eq!(
            repair, 20,
            "{mime_type_fec}: four per block of ten once the source rate was reduced"
        );
    }
}

/// RFC 8854 section 8: "When using FEC with layered codecs, e.g., [RFC6386], where only base
/// layer frames are critical to the decoding of future frames, implementations SHOULD only
/// apply FEC to these base layer frames." VP8 with two temporal layers, one packet per frame,
/// the layers alternating (0, 1, 0, 1, ...): no repair packet protects a packet of layer 1,
/// and every packet of layer 0 is protected. With `with_base_layer_only(false)` both layers
/// are.
#[test]
fn only_base_layer_frames_are_protected() {
    let layer = |seq: u16| vp8_of_layer((seq % 2) as u8);
    let base: BTreeSet<u16> = (0..96u16).filter(|seq| seq % 2 == 0).collect();
    let all: BTreeSet<u16> = (0..96u16).collect();
    let senders = |base_layer_only: bool| -> Vec<(&'static str, Box<dyn Interceptor>)> {
        vec![
            (
                "video/flexfec",
                Box::new(
                    Registry::new()
                        .with(
                            Slot::FecEncoder,
                            FlexFecSendBuilder::new()
                                .with_protection(FlexFecProtection::Mask {
                                    media_packets: 4,
                                    fec_packets: 1,
                                })
                                .with_adaptive_rate(false)
                                .with_base_layer_only(base_layer_only)
                                .build(),
                        )
                        .build(),
                ),
            ),
            (
                "video/ulpfec",
                Box::new(
                    Registry::new()
                        .with(
                            Slot::FecEncoder,
                            UlpfecSendBuilder::stream()
                                .with_num_media_packets(4)
                                .with_num_fec_packets(1)
                                .with_adaptive_rate(false)
                                .with_base_layer_only(base_layer_only)
                                .build(),
                        )
                        .build(),
                ),
            ),
        ]
    };
    for (mime_type_fec, chain) in senders(true) {
        let mut h = Harness::new(chain, &stream(mime_type_fec));
        let (media, repair, protected) = h.send_payloads(0, 96, layer);
        assert_eq!(media, 96);
        assert!(repair > 0, "{mime_type_fec}: FEC was sent");
        assert_eq!(
            protected, base,
            "{mime_type_fec}: the base layer and only it"
        );
    }
    for (mime_type_fec, chain) in senders(false) {
        let mut h = Harness::new(chain, &stream(mime_type_fec));
        let (_, _, protected) = h.send_payloads(0, 96, layer);
        assert_eq!(protected, all, "{mime_type_fec}: every packet");
    }
    // FlexFEC draft-03: an enhancement-layer packet ends the block, so each base-layer packet
    // is a block of its own (one repair packet each) instead of one block of four.
    let draft03 = |base_layer_only: bool| -> Box<dyn Interceptor> {
        Box::new(
            Registry::new()
                .with(
                    Slot::FecEncoder,
                    FlexFec03SendBuilder::new()
                        .with_num_media_packets(4)
                        .with_num_fec_packets(1)
                        .with_adaptive_rate(false)
                        .with_base_layer_only(base_layer_only)
                        .build(),
                )
                .build(),
        )
    };
    let mut h = Harness::new(draft03(true), &stream("video/flexfec-03"));
    assert_eq!(
        h.send_payloads(0, 96, layer).1,
        48,
        "draft-03: one per base-layer packet"
    );
    let mut h = Harness::new(draft03(false), &stream("video/flexfec-03"));
    assert_eq!(
        h.send_payloads(0, 96, layer).1,
        24,
        "draft-03: one per block of four"
    );
}

/// RFC 8627 section 8: "It is RECOMMENDED that the amount and type (row, column, or both) of
/// FEC protection is adjusted dynamically based on the packet loss rate and burst loss length
/// observed". With rows and columns configured (L 4, D 3: four column and three row repair
/// packets per block of twelve), isolated losses in the transport-wide feedback make the
/// protection rows (section 1.1.3: three per block), bursts columns (four per block), and both
/// rows and columns (section 1.1.4: seven).
#[test]
fn the_loss_pattern_picks_rows_columns_or_both() {
    let sender = || -> Box<dyn Interceptor> {
        Box::new(
            Registry::new()
                .with(
                    Slot::FecEncoder,
                    FlexFecSendBuilder::new()
                        .with_protection(FlexFecProtection::RowAndColumn { l: 4, d: 3 })
                        .build(),
                )
                .build(),
        )
    };
    let after = |runs: &[(u16, u16)]| -> usize {
        let mut h = Harness::new(sender(), &stream("video/flexfec"));
        if !runs.is_empty() {
            h.transport_feedback(0, 100, runs);
        }
        h.send(10, 120).1
    };
    assert_eq!(after(&[]), 70, "no pattern yet: rows and columns");
    assert_eq!(after(&[(1, 9); 8]), 30, "isolated losses: rows");
    assert_eq!(after(&[(3, 7); 8]), 40, "bursts: columns");
    assert_eq!(
        after(&[
            (1, 9),
            (3, 7),
            (1, 9),
            (3, 7),
            (1, 9),
            (3, 7),
            (1, 9),
            (3, 7)
        ]),
        70,
        "both: rows and columns"
    );
}
