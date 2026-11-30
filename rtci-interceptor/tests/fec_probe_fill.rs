//! FEC as the data of a bandwidth probe (RFC 8854 section 8: "when probing bandwidth, i.e.,
//! speculatively sending extra data to determine if additional link capacity exists, FEC data
//! SHOULD be used as the additional data").
//!
//! A probe cluster (`ProbeRequest`) reaches the NACK responder first on the read leg, then the
//! FEC encoder. With the pacer's `ProbeFill` on it (the padding the cluster needs beyond the
//! media the pacer holds), an RFC 8627 FlexFEC encoder fills it with repair packets over the
//! newest source packets, and the responder, told by the encoder that it fills that stream's
//! clusters, leaves it to the encoder, then pads what the repair packets did not fill (the
//! encoder says how much it filled): the cluster always has the octets asked for. Without
//! `ProbeFill` (no pacer in the chain) the encoder fills the whole cluster the same way and its
//! repair packets leave at once, marked as the cluster's. A stream without RTX (RFC 8627
//! section 1.1.7 answers FlexFEC alone) has nothing the responder could pad on: the encoder
//! fills it all.

use bytes::Bytes;
use rtci_interceptor::{
    Attribute, AttributedPacket, FecSessionStream, FlexFec03SendBuilder, FlexFecHeader,
    FlexFecSendBuilder, Interceptor, NackResponderBuilder, PROBE_MIN_PACKETS, Packet, ProbeFill,
    ProbeRequest, RTCPFeedback, RedPlacement, Registry, Slot, StreamInfo, TaggedPacket,
    UlpfecSendBuilder,
};
use sansio::Protocol;
use shared::TransportContext;
use shared::marshal::MarshalSize;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

const SSRC: u32 = 0x1234;
const RTX_SSRC: u32 = 0x5678;
const REPAIR_SSRC: u32 = 0x9abc;

fn stream_info() -> StreamInfo {
    StreamInfo {
        ssrc: SSRC,
        ssrc_rtx: Some(RTX_SSRC),
        ssrc_fec: Some(REPAIR_SSRC),
        clock_rate: 90000,
        mime_type: "video/VP8".to_string(),
        payload_type: 96,
        payload_type_rtx: Some(97),
        payload_type_fec: Some(98),
        mime_type_fec: "video/flexfec".to_string(),
        sdp_fmtp_line_fec: "repair-window=200000".to_string(),
        rtcp_feedback: vec![RTCPFeedback {
            typ: "nack".to_string(),
            parameter: String::new(),
        }],
        ..Default::default()
    }
}

/// A media packet of 1500 octets on the wire (a VP8 payload descriptor without layers).
fn media(now: Instant, sequence_number: u16) -> TaggedPacket {
    let mut payload = vec![0u8; 1488];
    payload[0] = 0x10;
    TaggedPacket {
        now,
        transport: TransportContext::default(),
        message: AttributedPacket::new(Packet::Rtp(rtp::Packet {
            header: rtp::header::Header {
                version: 2,
                payload_type: 96,
                sequence_number,
                timestamp: u32::from(sequence_number) * 3000,
                ssrc: SSRC,
                ..Default::default()
            },
            payload: Bytes::from(payload),
        })),
    }
}

/// The NACK responder and an RFC 8627 FlexFEC encoder, `probe_fill` as given.
fn make_chain(probe_fill: bool) -> impl Interceptor {
    let mut chain = Registry::new()
        .with(Slot::NackResponder, NackResponderBuilder::new().build())
        .with(
            Slot::FecEncoder,
            FlexFecSendBuilder::new()
                .with_probe_fill(probe_fill)
                .build(),
        )
        .build();
    chain.bind_local_stream(&stream_info());
    chain
}

/// Writes ten media packets 10 ms apart from `epoch`, and drops what they made.
fn send_media(chain: &mut impl Interceptor, epoch: Instant) {
    for sequence_number in 0..10u16 {
        chain
            .handle_write(media(
                epoch + Duration::from_millis(u64::from(sequence_number) * 10),
                sequence_number,
            ))
            .unwrap();
        while chain.poll_write().is_some() {}
    }
}

/// A cluster of 6000 octets at `at`, with the pacer's `ProbeFill` of all of it when `paced`;
/// returns the FlexFEC repair packets and the RTX padding packets it made, and the sequence
/// numbers the repair packets protect.
fn probe(chain: &mut impl Interceptor, at: Instant, paced: bool) -> (usize, usize, BTreeSet<u16>) {
    let mut request = ProbeRequest {
        cluster: 1,
        bits_per_second: 1_000_000.0,
        octets: 6000,
    }
    .into_packet(at);
    if paced {
        request.message.add(Attribute::Custom(Arc::new(ProbeFill {
            cluster: 1,
            octets: 6000,
        })));
    }
    chain.handle_read(request).unwrap();
    while chain.poll_read().is_some() {}
    let (mut fec, mut padding, mut protected) = (0, 0, BTreeSet::new());
    while let Some(out) = chain.poll_write() {
        let Packet::Rtp(packet) = &out.message.packet else {
            continue;
        };
        if packet.header.ssrc == REPAIR_SSRC {
            fec += 1;
            if let Ok(FlexFecHeader::Repair { blocks, .. }) =
                FlexFecHeader::parse(&packet.header.csrc, &packet.payload)
            {
                for block in blocks {
                    protected.extend(block.sequence_numbers());
                }
            }
        } else if packet.header.ssrc == RTX_SSRC {
            padding += 1;
        }
    }
    (fec, padding, protected)
}

/// A paced cluster is filled with repair packets over the newest source packets (6000 octets
/// in repair packets of about 1520: four, a flexible mask over the ten), and no padding.
#[test]
fn a_paced_probe_cluster_is_filled_with_fec_not_padding() {
    let epoch = Instant::now();
    let mut chain = make_chain(true);
    send_media(&mut chain, epoch);
    let (fec, padding, protected) = probe(&mut chain, epoch + Duration::from_millis(100), true);
    assert_eq!(fec, 4, "repair packets in the cluster");
    assert_eq!(padding, 0, "no padding beside the FEC");
    assert_eq!(protected, (0..10u16).collect::<BTreeSet<_>>());
}

/// With `with_probe_fill(false)` the responder pads the cluster on the RTX stream and no repair
/// packet is made for it, paced or not.
#[test]
fn with_probe_fill_off_the_cluster_is_padding() {
    let epoch = Instant::now();
    for paced in [true, false] {
        let mut chain = make_chain(false);
        send_media(&mut chain, epoch);
        let (fec, padding, _) = probe(&mut chain, epoch + Duration::from_millis(100), paced);
        assert_eq!(fec, 0, "probe_fill off: no repair packets (paced {paced})");
        assert!(padding > 0, "probe_fill off: padding (paced {paced})");
    }
}

/// RFC 8854 section 8 in a chain without a pacer (no `ProbeFill` on the request): the encoder
/// fills the whole cluster with repair packets (6000 octets: four over the ten source packets),
/// each marked as the cluster's (`ProbePacket`), since nothing below would mark them, and the
/// responder pads nothing.
#[test]
fn without_a_pacer_the_cluster_is_filled_with_fec_marked_as_its_probe() {
    let epoch = Instant::now();
    let mut chain = make_chain(true);
    send_media(&mut chain, epoch);
    let request = ProbeRequest {
        cluster: 3,
        bits_per_second: 1_000_000.0,
        octets: 6000,
    }
    .into_packet(epoch + Duration::from_millis(100));
    chain.handle_read(request).unwrap();
    while chain.poll_read().is_some() {}
    let (mut fec, mut marked, mut padding) = (0, 0, 0);
    while let Some(out) = chain.poll_write() {
        let Packet::Rtp(packet) = &out.message.packet else {
            continue;
        };
        if packet.header.ssrc == REPAIR_SSRC {
            fec += 1;
            marked += usize::from(
                out.message
                    .custom::<rtci_interceptor::ProbePacket>()
                    .is_some_and(|mark| mark.cluster == 3),
            );
        } else if packet.header.ssrc == RTX_SSRC {
            padding += 1;
        }
    }
    assert_eq!(fec, 4, "repair packets fill the cluster");
    assert_eq!(marked, fec, "each marked as the cluster's");
    assert_eq!(padding, 0, "nothing padded");
}

/// A stream with FlexFEC and no RTX (RFC 8627 section 1.1.7: an answer to an offer of both
/// keeps FlexFEC alone; the `StrictRfc` profile between two engines): the responder has no RTX
/// stream to pad on, so the encoder fills the cluster on its own repair stream even when its
/// run of base-layer packets is one packet long: repair packets over it until the 12000 octets
/// are there, enough packets for a probe estimate, and no padding.
#[test]
fn without_rtx_the_encoder_fills_the_whole_cluster() {
    let epoch = Instant::now();
    let mut chain = Registry::new()
        .with(Slot::NackResponder, NackResponderBuilder::new().build())
        .with(Slot::FecEncoder, FlexFecSendBuilder::new().build())
        .build();
    chain.bind_local_stream(&StreamInfo {
        ssrc_rtx: None,
        payload_type_rtx: None,
        ..stream_info()
    });
    let packets: Vec<(u16, u8)> = (0..20u16).map(|seq| (seq, (seq % 2) as u8)).collect();
    send_layered(&mut chain, epoch, &packets);
    let cluster = paced_probe(&mut chain, epoch + Duration::from_millis(100), 12_000);
    assert_eq!(cluster.padding_packets, 0, "no RTX to pad on: {cluster:?}");
    assert!(
        cluster.fec_octets >= 12_000,
        "the repair packets fill the cluster: {cluster:?}"
    );
    assert!(
        cluster.fec_packets >= PROBE_MIN_PACKETS,
        "enough packets to measure: {cluster:?}"
    );
    assert_eq!(
        cluster.carriers, 0,
        "the encoder's report ends at the responder"
    );
}

/// Source packets older than the repair window (here 200 ms) are not protected by a probe's
/// repair packets (RFC 8627 section 1.1.8): 150 ms after the last of them, only the ones sent
/// within the window are; long after it, none.
#[test]
fn a_probe_protects_only_what_is_inside_the_repair_window() {
    let epoch = Instant::now();
    let mut chain = make_chain(true);
    send_media(&mut chain, epoch);
    // At 240 ms the packets of 40 ms and later are within 200 ms.
    let (fec, _, protected) = probe(&mut chain, epoch + Duration::from_millis(240), true);
    assert!(fec > 0);
    assert_eq!(protected, (4..10u16).collect::<BTreeSet<_>>());
    let (fec, _, _) = probe(&mut chain, epoch + Duration::from_millis(500), true);
    assert_eq!(fec, 0, "nothing inside the window");
}

/// A VP8 packet of temporal layer `tid` (RFC 7741 section 4.2: `X`, then `T`, then
/// `TID|Y|KEYIDX`), 1212 octets on the wire.
fn layered(now: Instant, sequence_number: u16, tid: u8) -> TaggedPacket {
    let mut payload = vec![0u8; 1200];
    payload[0] = 0x90;
    payload[1] = 0x20;
    payload[2] = tid << 6;
    TaggedPacket {
        now,
        transport: TransportContext::default(),
        message: AttributedPacket::new(Packet::Rtp(rtp::Packet {
            header: rtp::header::Header {
                version: 2,
                payload_type: 96,
                sequence_number,
                timestamp: u32::from(sequence_number) * 3000,
                ssrc: SSRC,
                ..Default::default()
            },
            payload: Bytes::from(payload),
        })),
    }
}

/// Writes `(sequence number, temporal layer)` packets 5 ms apart from `epoch`, and drops what
/// they made.
fn send_layered(chain: &mut impl Interceptor, epoch: Instant, packets: &[(u16, u8)]) {
    for (i, &(sequence_number, tid)) in packets.iter().enumerate() {
        chain
            .handle_write(layered(
                epoch + Duration::from_millis(i as u64 * 5),
                sequence_number,
                tid,
            ))
            .unwrap();
        while chain.poll_write().is_some() {}
    }
}

/// What a paced cluster of `octets` left with.
#[derive(Debug, Default)]
struct Cluster {
    fec_packets: usize,
    fec_octets: usize,
    padding_packets: usize,
    padding_octets: usize,
    /// Empty RTCP carriers that came out of the chain.
    carriers: usize,
}

/// A cluster of `octets` at `at` with the pacer's `ProbeFill` of all of it.
fn paced_probe(chain: &mut impl Interceptor, at: Instant, octets: usize) -> Cluster {
    let mut request = ProbeRequest {
        cluster: 7,
        bits_per_second: 3_000_000.0,
        octets,
    }
    .into_packet(at);
    request.message.add(Attribute::Custom(Arc::new(ProbeFill {
        cluster: 7,
        octets,
    })));
    chain.handle_read(request).unwrap();
    while chain.poll_read().is_some() {}
    let mut cluster = Cluster::default();
    while let Some(out) = chain.poll_write() {
        match &out.message.packet {
            Packet::Rtp(packet) if packet.header.ssrc == REPAIR_SSRC => {
                cluster.fec_packets += 1;
                cluster.fec_octets += packet.marshal_size();
            }
            Packet::Rtp(packet) if packet.header.ssrc == RTX_SSRC => {
                cluster.padding_packets += 1;
                cluster.padding_octets += packet.marshal_size();
            }
            Packet::Rtcp(packets) if packets.is_empty() => cluster.carriers += 1,
            _ => {}
        }
    }
    cluster
}

/// A VP8 stream of two temporal layers, base-layer frames protected only (the default): every
/// layer-1 packet breaks the run of base-layer packets, so the encoder holds only the newest
/// base-layer packet and makes one repair packet for a cluster of 12000 octets. The responder
/// pads the rest: the cluster leaves with all its octets and with the packets a probe estimate
/// needs (at least `PROBE_MIN_PACKETS`; `probe_estimate` measures nothing from fewer than four).
#[test]
fn a_probe_cluster_fec_cannot_fill_is_padded_to_its_size() {
    let epoch = Instant::now();
    let mut chain = make_chain(true);
    // TL0, TL1, TL0, TL1, ...: the last base-layer packet is 18, then 19 of layer 1.
    let packets: Vec<(u16, u8)> = (0..20u16).map(|seq| (seq, (seq % 2) as u8)).collect();
    send_layered(&mut chain, epoch, &packets);
    let cluster = paced_probe(&mut chain, epoch + Duration::from_millis(100), 12_000);
    // The precondition: FEC takes part and cannot fill the cluster alone.
    assert_eq!(
        cluster.fec_packets, 1,
        "one repair packet over one base-layer packet"
    );
    assert!(cluster.fec_octets < 12_000, "{cluster:?}");
    assert!(
        cluster.padding_packets > 0,
        "the rest is padded: {cluster:?}"
    );
    assert!(
        cluster.fec_octets + cluster.padding_octets >= 12_000,
        "the cluster has the octets asked for: {cluster:?}"
    );
    assert!(
        cluster.fec_packets + cluster.padding_packets >= PROBE_MIN_PACKETS,
        "enough packets to measure: {cluster:?}"
    );
    assert_eq!(
        cluster.carriers, 0,
        "the encoder's report ends at the responder"
    );
}

/// The same stream after a key frame of ten base-layer packets: the encoder holds the ten and
/// fills a cluster of 6000 octets with repair packets alone, and nothing is padded.
#[test]
fn a_probe_cluster_fec_fills_gets_no_padding() {
    let epoch = Instant::now();
    let mut chain = make_chain(true);
    let mut packets: Vec<(u16, u8)> = (0..10u16).map(|seq| (seq, 0)).collect();
    packets.push((10, 1));
    send_layered(&mut chain, epoch, &packets);
    let cluster = paced_probe(&mut chain, epoch + Duration::from_millis(100), 6000);
    assert!(cluster.fec_packets >= 4, "{cluster:?}");
    assert!(
        cluster.fec_octets >= 6000,
        "FEC fills the cluster: {cluster:?}"
    );
    assert_eq!(cluster.padding_packets, 0, "no padding: {cluster:?}");
    assert_eq!(
        cluster.carriers, 0,
        "the encoder's report ends at the responder"
    );
}

// ---- The ULPFEC and FlexFEC draft-03 encoders (should-8) ----

/// A ULPFEC FEC stream of its own (RFC 5109 section 14.1) beside the media, with RTX.
fn ulpfec_stream_info() -> StreamInfo {
    StreamInfo {
        mime_type_fec: "video/ulpfec".to_string(),
        sdp_fmtp_line_fec: String::new(),
        ..stream_info()
    }
}

/// A video stream with RTX and no FEC stream: its ULPFEC goes in RED (and no FlexFEC encoder
/// binds it).
fn red_stream_info() -> StreamInfo {
    StreamInfo {
        ssrc_fec: None,
        payload_type_fec: None,
        mime_type_fec: String::new(),
        sdp_fmtp_line_fec: String::new(),
        ..stream_info()
    }
}

/// A media packet of 1500 octets on the wire, a frame of its own when `marker`.
fn frame_packet(now: Instant, sequence_number: u16, marker: bool) -> TaggedPacket {
    let mut packet = media(now, sequence_number);
    if let Packet::Rtp(rtp) = &mut packet.message.packet {
        rtp.header.marker = marker;
    }
    packet
}

/// Writes ten media packets 10 ms apart from `epoch` (the last ending a frame when
/// `last_ends_frame`, each a frame of its own before it), and drops what they made.
fn send_frames(chain: &mut impl Interceptor, epoch: Instant, last_ends_frame: bool) {
    for sequence_number in 0..10u16 {
        let marker = sequence_number < 9 || last_ends_frame;
        chain
            .handle_write(frame_packet(
                epoch + Duration::from_millis(u64::from(sequence_number) * 10),
                sequence_number,
                marker,
            ))
            .unwrap();
        while chain.poll_write().is_some() {}
    }
}

/// What a paced cluster of 6000 octets (cluster 1) at `at` made: the packets on the FEC
/// stream, the RTX padding, and the RED packets on the media SSRC whose block is FEC (RED
/// payload type 116, ULPFEC 117), with their sequence numbers.
fn ulpfec_probe(chain: &mut impl Interceptor, at: Instant) -> (usize, usize, Vec<u16>) {
    let mut request = ProbeRequest {
        cluster: 1,
        bits_per_second: 1_000_000.0,
        octets: 6000,
    }
    .into_packet(at);
    request.message.add(Attribute::Custom(Arc::new(ProbeFill {
        cluster: 1,
        octets: 6000,
    })));
    chain.handle_read(request).unwrap();
    while chain.poll_read().is_some() {}
    let (mut stream_fec, mut padding, mut red_fec) = (0, 0, Vec::new());
    while let Some(out) = chain.poll_write() {
        let Packet::Rtp(packet) = &out.message.packet else {
            continue;
        };
        if packet.header.ssrc == REPAIR_SSRC {
            stream_fec += 1;
        } else if packet.header.ssrc == RTX_SSRC {
            padding += 1;
        } else if packet.header.ssrc == SSRC
            && packet.header.payload_type == 116
            && packet
                .payload
                .first()
                .is_some_and(|block| block & 0x7F == 117)
        {
            red_fec.push(packet.header.sequence_number);
        }
    }
    (stream_fec, padding, red_fec)
}

/// RFC 8854 section 8 with ULPFEC on a FEC stream of its own: a paced cluster of 6000 octets
/// is filled with FEC packets over the newest media packets (four of about 1514 octets over
/// the ten, each protecting every fourth), and the NACK responder pads nothing.
#[test]
fn ulpfec_on_its_own_stream_fills_a_probe_cluster_with_fec() {
    let epoch = Instant::now();
    let mut chain = Registry::new()
        .with(Slot::NackResponder, NackResponderBuilder::new().build())
        .with(Slot::FecEncoder, UlpfecSendBuilder::stream().build())
        .build();
    chain.bind_local_stream(&ulpfec_stream_info());
    send_frames(&mut chain, epoch, true);
    let (fec, padding, _) = ulpfec_probe(&mut chain, epoch + Duration::from_millis(100));
    assert_eq!(fec, 4, "FEC packets on the FEC stream");
    assert_eq!(padding, 0, "no padding beside the FEC");
}

/// With `with_probe_fill(false)` a ULPFEC encoder leaves the cluster to the NACK responder's
/// RTX padding (libwebrtc's form, the `Chrome` profile's).
#[test]
fn ulpfec_with_probe_fill_off_leaves_the_cluster_to_padding() {
    let epoch = Instant::now();
    let mut chain = Registry::new()
        .with(Slot::NackResponder, NackResponderBuilder::new().build())
        .with(
            Slot::FecEncoder,
            UlpfecSendBuilder::stream().with_probe_fill(false).build(),
        )
        .build();
    chain.bind_local_stream(&ulpfec_stream_info());
    send_frames(&mut chain, epoch, true);
    let (fec, padding, _) = ulpfec_probe(&mut chain, epoch + Duration::from_millis(100));
    assert_eq!(fec, 0, "no FEC");
    assert!(padding > 0, "padding");
}

/// ULPFEC in RED as packets of their own (`RedPlacement::OwnPacket`, libwebrtc's form) between
/// frames: the cluster is filled with RED packets whose block is FEC, which take the media
/// stream's next sequence numbers (10 to 13 after media 0 to 9), so the next media packet is
/// numbered past them (14); nothing is padded. The encoder sends no FEC for its blocks here
/// (`with_num_fec_packets(0)`; with no loss reported it would send its configured one per
/// five, which takes sequence numbers too), so the numbers are the probe's alone.
#[test]
fn ulpfec_in_red_fills_a_probe_cluster_between_frames_in_the_next_sequence_numbers() {
    let epoch = Instant::now();
    let mut chain = Registry::new()
        .with(Slot::NackResponder, NackResponderBuilder::new().build())
        .with(
            Slot::FecEncoder,
            UlpfecSendBuilder::red(116, 117)
                .with_red_placement(RedPlacement::OwnPacket)
                .with_num_fec_packets(0)
                .build(),
        )
        .build();
    chain.bind_local_stream(&red_stream_info());
    send_frames(&mut chain, epoch, true);
    let (_, padding, red_fec) = ulpfec_probe(&mut chain, epoch + Duration::from_millis(100));
    assert_eq!(
        red_fec,
        vec![10, 11, 12, 13],
        "FEC in the next sequence numbers"
    );
    assert_eq!(padding, 0, "no padding beside the FEC");
    chain
        .handle_write(frame_packet(epoch + Duration::from_millis(110), 10, true))
        .unwrap();
    let next: Vec<u16> = std::iter::from_fn(|| chain.poll_write())
        .filter_map(|out| match &out.message.packet {
            Packet::Rtp(packet) if packet.header.ssrc == SSRC => {
                Some(packet.header.sequence_number)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        next,
        vec![14],
        "the next media packet is numbered past the FEC"
    );
}

/// The same chain inside a frame (the last packet written had no marker bit): a FEC packet in
/// the media stream's sequence numbers would split the frame, so no FEC goes and the NACK
/// responder pads the cluster on the RTX stream. No FEC for the blocks either
/// (`with_num_fec_packets(0)`): block FEC held for the frame's end would keep the cluster from
/// FEC by itself, and the frame boundary is what this test is about.
#[test]
fn ulpfec_in_red_inside_a_frame_leaves_the_cluster_to_padding() {
    let epoch = Instant::now();
    let mut chain = Registry::new()
        .with(Slot::NackResponder, NackResponderBuilder::new().build())
        .with(
            Slot::FecEncoder,
            UlpfecSendBuilder::red(116, 117)
                .with_red_placement(RedPlacement::OwnPacket)
                .with_num_fec_packets(0)
                .build(),
        )
        .build();
    chain.bind_local_stream(&red_stream_info());
    send_frames(&mut chain, epoch, false);
    let (_, padding, red_fec) = ulpfec_probe(&mut chain, epoch + Duration::from_millis(100));
    assert!(red_fec.is_empty(), "no FEC inside a frame: {red_fec:?}");
    assert!(padding > 0, "the cluster is padded");
}

/// An encoder that protects no stream says nothing about a cluster: an RFC 8627 FlexFEC
/// encoder with no `flexfec` stream wire-ward of a ULPFEC encoder that fills the cluster. Were
/// it to report that it filled nothing, its report would reach the NACK responder ahead of the
/// ULPFEC encoder's and the cluster would be padded whole on top of the FEC.
#[test]
fn an_encoder_with_no_stream_leaves_the_cluster_to_the_one_that_fills_it() {
    let epoch = Instant::now();
    let mut chain = Registry::new()
        .with(Slot::NackResponder, NackResponderBuilder::new().build())
        .with(Slot::FecEncoder, FlexFecSendBuilder::new().build())
        .with(
            Slot::Custom(5_200),
            UlpfecSendBuilder::red(116, 117)
                .with_red_placement(RedPlacement::OwnPacket)
                .build(),
        )
        .build();
    chain.bind_local_stream(&red_stream_info());
    send_frames(&mut chain, epoch, true);
    let (_, padding, red_fec) = ulpfec_probe(&mut chain, epoch + Duration::from_millis(100));
    assert_eq!(red_fec.len(), 4, "the ULPFEC encoder fills the cluster");
    assert_eq!(padding, 0, "nothing padded on top: {padding}");
}

/// Ten base-layer VP8 packets of 1212 octets 5 ms apart: the draft-03 encoder builds no repair
/// packet above 1436 octets (`DRAFT03_MAX_REPAIR_PACKET_SIZE`, section 6.2), which the
/// 1500-octet packets of the other tests would need.
fn send_draft03_media(chain: &mut impl Interceptor, epoch: Instant) {
    let packets: Vec<(u16, u8)> = (0..10u16).map(|seq| (seq, 0)).collect();
    send_layered(chain, epoch, &packets);
}

/// RFC 8854 section 8 with the FlexFEC draft-03 encoder: a paced cluster of 6000 octets is
/// filled with repair packets on its repair stream over the newest run of media packets (five
/// of about 1240 octets over the ten), and the NACK responder pads nothing.
#[test]
fn flexfec_draft03_fills_a_probe_cluster_with_repair_packets() {
    let epoch = Instant::now();
    let mut chain = Registry::new()
        .with(Slot::NackResponder, NackResponderBuilder::new().build())
        .with(Slot::FecEncoder, FlexFec03SendBuilder::new().build())
        .build();
    chain.bind_local_stream(&StreamInfo {
        mime_type_fec: "video/flexfec-03".to_string(),
        sdp_fmtp_line_fec: "repair-window=200000".to_string(),
        ..stream_info()
    });
    send_draft03_media(&mut chain, epoch);
    let cluster = paced_probe(&mut chain, epoch + Duration::from_millis(100), 6000);
    assert!(cluster.fec_packets >= 4, "repair packets: {cluster:?}");
    assert!(
        cluster.fec_octets >= 6000,
        "the repair packets fill the cluster: {cluster:?}"
    );
    assert_eq!(cluster.padding_packets, 0, "no padding: {cluster:?}");
}

/// With `with_probe_fill(false)` the draft-03 encoder leaves the cluster to the NACK
/// responder's RTX padding.
#[test]
fn flexfec_draft03_with_probe_fill_off_leaves_the_cluster_to_padding() {
    let epoch = Instant::now();
    let mut chain = Registry::new()
        .with(Slot::NackResponder, NackResponderBuilder::new().build())
        .with(
            Slot::FecEncoder,
            FlexFec03SendBuilder::new().with_probe_fill(false).build(),
        )
        .build();
    chain.bind_local_stream(&StreamInfo {
        mime_type_fec: "video/flexfec-03".to_string(),
        sdp_fmtp_line_fec: "repair-window=200000".to_string(),
        ..stream_info()
    });
    send_draft03_media(&mut chain, epoch);
    let cluster = paced_probe(&mut chain, epoch + Duration::from_millis(100), 6000);
    assert_eq!(cluster.fec_packets, 0, "no repair packets: {cluster:?}");
    assert!(cluster.padding_packets > 0, "padding: {cluster:?}");
}

/// ULPFEC in a FEC session of its own (RFC 5109 section 14.1, `StreamInfo::fec_session`) runs
/// on another transport: a cluster of the media's session is not filled with it (it would not
/// cross the path the cluster measures), and the NACK responder pads the cluster on the
/// media's RTX stream.
#[test]
fn ulpfec_in_a_fec_session_of_its_own_leaves_the_cluster_to_padding() {
    let epoch = Instant::now();
    let mut chain = Registry::new()
        .with(Slot::NackResponder, NackResponderBuilder::new().build())
        .with(Slot::FecEncoder, UlpfecSendBuilder::stream().build())
        .build();
    chain.bind_local_stream(&StreamInfo {
        fec_session: Some(FecSessionStream {
            ssrc: REPAIR_SSRC,
            payload_type: 98,
            one_level_only: false,
        }),
        ..red_stream_info()
    });
    send_frames(&mut chain, epoch, true);
    let (fec, padding, _) = ulpfec_probe(&mut chain, epoch + Duration::from_millis(100));
    assert_eq!(fec, 0, "no FEC in the other session");
    assert!(padding > 0, "the cluster is padded");
}
