//! The padding of a probe cluster belongs to the cluster.
//!
//! A probe cluster (`ProbeRequest`) is filled with what waits in the pacer's media queue
//! first, at the cluster's rate and with its mark, and with padding-only packets on the RTX
//! stream for the rest. The pacer says how much padding that is (`ProbeFill`), the NACK
//! responder makes that much, and padding that could not leave in its cluster is discarded
//! when the cluster ends.
//!
//! Before, the responder made a whole cluster of padding for every request and the pacer kept
//! what did not leave "until budget was spare": after a capacity drop, with a backlog in the
//! pacer, every cluster was filled by the backlog and its 22 padding packets stayed queued
//! (191 of them after ten clusters in `tests/capacity_cap_video_rtc2rtc.rs`). They left
//! seconds later inside later clusters, with the RTX sequence numbers they were given when
//! made, far behind the stream's newest: no feedback ever named them, so those clusters were
//! never reported in full and gave no result, and an estimate at its floor stayed there.

use bytes::Bytes;
use rtci_interceptor::compat::LegacyInterceptor as Interceptor;
use rtci_interceptor::{
    AttributedPacket, ControlMsg, Leg, NackResponderBuilder, PacerBuilder, Packet, PacketFlags,
    ProbeFill, ProbeRequest, RTCPFeedback, StreamInfo, TaggedPacket,
};
use sansio::Protocol;
use shared::TransportContext;
use std::time::{Duration, Instant};

const SSRC: u32 = 0x1234;
const RTX_SSRC: u32 = 0x5678;
/// The pacer's rate in these tests: 12 000 bits (one media packet) every 120 ms.
const TARGET: f64 = 100_000.0;

fn stream_info() -> StreamInfo {
    StreamInfo {
        ssrc: SSRC,
        ssrc_rtx: Some(RTX_SSRC),
        clock_rate: 90000,
        mime_type: "video/VP8".to_string(),
        payload_type: 96,
        payload_type_rtx: Some(97),
        rtcp_feedback: vec![RTCPFeedback {
            typ: "nack".to_string(),
            parameter: String::new(),
        }],
        ..Default::default()
    }
}

/// A media packet of 1500 octets (12 000 bits) on the wire.
fn media(now: Instant, sequence_number: u16) -> TaggedPacket {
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
            payload: Bytes::from(vec![0u8; 1488]),
        })),
    }
}

/// A padding-only packet of the RTX stream, as the responder fills a cluster with.
fn padding(now: Instant, sequence_number: u16) -> TaggedPacket {
    TaggedPacket {
        now,
        transport: TransportContext::default(),
        message: AttributedPacket::new(Packet::Rtp(rtp::Packet {
            header: rtp::header::Header {
                version: 2,
                padding: true,
                payload_type: 97,
                sequence_number,
                ssrc: RTX_SSRC,
                padding_size: 255,
                ..Default::default()
            },
            payload: Bytes::new(),
        }))
        .with_flags(PacketFlags::RETRANSMISSION),
    }
}

fn request(cluster: u32, at: Instant) -> ControlMsg {
    ProbeRequest {
        cluster,
        bits_per_second: 2.0 * TARGET,
        octets: 6000,
    }
    .into_control(at)
}

fn pacer() -> impl Interceptor {
    let mut pacer = rtci_interceptor::compat::Solo::new(
        PacerBuilder::new().with_target_bitrate(TARGET).build(),
    );
    pacer.bind_local_stream(&stream_info());
    pacer
}

/// Hands the request `msg` to the pacer (or chain) on its read leg and returns the padding the
/// pacer asks for with it (`ProbeFill`, attached to the request), if it says.
fn read_fill(chain: &mut impl Interceptor, msg: ControlMsg) -> Option<usize> {
    let mut fill = None;
    let mut note = |msg: &ControlMsg| {
        if let Some(asked) = msg.get::<ProbeFill>() {
            fill = Some(asked.octets);
        }
    };
    if let Some(passed) = chain.handle_control(Leg::Read, msg) {
        note(&passed);
    }
    while chain.poll_read().is_some() {}
    while let Some(msg) = chain.poll_control(Leg::Read) {
        note(&msg);
    }
    fill
}

/// Runs the chain's timers up to `until` and returns what left: (SSRC, sequence number,
/// the cluster it was marked with).
fn run_until(
    chain: &mut impl Interceptor,
    until: Instant,
    left: &mut Vec<(u32, u16, Option<u32>)>,
) {
    loop {
        while let Some(packet) = chain.poll_write() {
            if let Packet::Rtp(rtp) = &packet.message.packet {
                left.push((
                    rtp.header.ssrc,
                    rtp.header.sequence_number,
                    packet.message.meta.probe_cluster,
                ));
            }
        }
        match chain.poll_timeout() {
            Some(deadline) if deadline <= until => chain.handle_timeout(deadline).unwrap(),
            _ => break,
        }
    }
}

/// The pacer asks for the padding a cluster needs beyond the media it holds: all of the
/// cluster with nothing queued, the rest of it with a little queued, none with a backlog.
#[test]
fn the_pacer_asks_for_the_padding_its_queue_leaves_room_for() {
    let epoch = Instant::now();

    let mut idle = pacer();
    assert_eq!(Some(6000), read_fill(&mut idle, request(1, epoch)));

    // Four packets written: what the budget's burst lets out at once has left, the others
    // wait, 1500 octets each.
    let mut some = pacer();
    for sequence_number in 0..4 {
        some.handle_write(media(epoch, sequence_number)).unwrap();
    }
    let waiting = 4 - std::iter::from_fn(|| some.poll_write()).count();
    assert!((2..=3).contains(&waiting), "{waiting} packets wait");
    assert_eq!(
        Some(6000 - 1500 * waiting),
        read_fill(&mut some, request(1, epoch))
    );

    let mut backlog = pacer();
    for sequence_number in 0..20 {
        backlog.handle_write(media(epoch, sequence_number)).unwrap();
    }
    assert_eq!(Some(0), read_fill(&mut backlog, request(1, epoch)));
}

/// A cluster asked while a backlog waits is made of the backlog. Padding written for it all
/// the same (a responder that does not read `ProbeFill`) does not leave in it, and is not
/// kept for later: once the cluster has ended none of it ever leaves, in the next cluster or
/// from spare budget.
#[test]
fn padding_left_over_when_its_cluster_ends_is_discarded() {
    let epoch = Instant::now();
    let mut chain = pacer();
    let mut left = Vec::new();
    for sequence_number in 0..20 {
        chain.handle_write(media(epoch, sequence_number)).unwrap();
    }

    // The first cluster, during the backlog: 22 padding packets written for it.
    let first = epoch + Duration::from_millis(10);
    read_fill(&mut chain, request(1, first));
    for sequence_number in 100..122 {
        chain.handle_write(padding(first, sequence_number)).unwrap();
    }
    // The backlog leaves (19 packets at 100 kbit/s: 2.3 s), then the queue is empty for
    // seconds: spare budget, which the padding would have left from.
    run_until(&mut chain, epoch + Duration::from_secs(6), &mut left);
    assert_eq!(
        20,
        left.iter().filter(|(ssrc, ..)| *ssrc == SSRC).count(),
        "every media packet left: {left:?}"
    );
    assert!(
        left.iter()
            .any(|(ssrc, _, cluster)| *ssrc == SSRC && *cluster == Some(1)),
        "the backlog filled the cluster: {left:?}"
    );

    // A second cluster on the idle pacer, with its own padding.
    let second = epoch + Duration::from_secs(6);
    assert_eq!(Some(6000), read_fill(&mut chain, request(2, second)));
    for sequence_number in 200..222 {
        chain
            .handle_write(padding(second, sequence_number))
            .unwrap();
    }
    run_until(&mut chain, epoch + Duration::from_secs(12), &mut left);

    let stale: Vec<_> = left
        .iter()
        .filter(|(ssrc, sequence_number, _)| *ssrc == RTX_SSRC && *sequence_number < 200)
        .collect();
    assert!(
        stale.is_empty(),
        "padding of the first cluster left after it ended: {stale:?}"
    );
    let second_cluster: Vec<u16> = left
        .iter()
        .filter(|(_, _, cluster)| *cluster == Some(2))
        .map(|(_, sequence_number, _)| *sequence_number)
        .collect();
    assert!(
        second_cluster.len() >= 18 && second_cluster.iter().all(|seq| *seq >= 200),
        "the second cluster is made of the padding written for it: {second_cluster:?}"
    );
}

/// Padding written while no cluster is being sent keeps its place until budget is spare.
#[test]
fn padding_outside_a_cluster_is_sent_when_budget_is_spare() {
    let epoch = Instant::now();
    let mut chain = pacer();
    let mut left = Vec::new();
    for sequence_number in 0..5 {
        chain.handle_write(media(epoch, sequence_number)).unwrap();
    }
    for sequence_number in 100..103 {
        chain.handle_write(padding(epoch, sequence_number)).unwrap();
    }
    run_until(&mut chain, epoch + Duration::from_secs(3), &mut left);
    assert_eq!(
        3,
        left.iter().filter(|(ssrc, ..)| *ssrc == RTX_SSRC).count(),
        "{left:?}"
    );
}

/// The NACK responder makes the padding the pacer asks for: the whole cluster without a
/// pacer's word, that much with it, none when the pacer's queue fills the cluster.
#[test]
fn the_responder_makes_the_padding_the_pacer_asks_for() {
    let epoch = Instant::now();
    let padding_made = |fill: Option<usize>| {
        let mut responder =
            rtci_interceptor::compat::Solo::new(NackResponderBuilder::new().build());
        responder.bind_local_stream(&stream_info());
        responder.handle_write(media(epoch, 1)).unwrap();
        while responder.poll_write().is_some() {}
        let at = epoch + Duration::from_millis(100);
        let mut carrier = request(1, at);
        if let Some(octets) = fill {
            carrier.add(ProbeFill { cluster: 1, octets });
        }
        responder.handle_control(Leg::Read, carrier);
        while responder.poll_read().is_some() {}
        responder.handle_timeout(at).unwrap();
        let mut count = 0;
        while let Some(packet) = responder.poll_write() {
            if matches!(&packet.message.packet, Packet::Rtp(rtp) if rtp.header.ssrc == RTX_SSRC && rtp.header.padding)
            {
                count += 1;
            }
        }
        count
    };
    let whole = padding_made(None);
    assert!(whole >= 20, "a 6000-octet cluster of padding: {whole}");
    assert_eq!(whole, padding_made(Some(6000)));
    let part = padding_made(Some(1500));
    assert!((5..=7).contains(&part), "1500 octets of padding: {part}");
    assert_eq!(0, padding_made(Some(0)));
    // A word about another cluster is not this one's.
    let other = {
        let mut responder =
            rtci_interceptor::compat::Solo::new(NackResponderBuilder::new().build());
        responder.bind_local_stream(&stream_info());
        responder.handle_write(media(epoch, 1)).unwrap();
        while responder.poll_write().is_some() {}
        let at = epoch + Duration::from_millis(100);
        let mut carrier = request(2, at);
        carrier.add(ProbeFill {
            cluster: 1,
            octets: 0,
        });
        responder.handle_control(Leg::Read, carrier);
        while responder.poll_read().is_some() {}
        responder.handle_timeout(at).unwrap();
        std::iter::from_fn(|| responder.poll_write()).count()
    };
    assert!(other >= 20, "{other}");
}

/// RFC 4588 section 4: "If padding of the retransmission packet is needed, padding MUST be
/// performed as with any RTP packets and the padding bit MUST be set." The responder's probe
/// packets are padded RTX packets: on the wire each has the P bit, no payload, and the
/// padding of RFC 3550 section 5.1 (the last octet counts the padding octets, itself
/// included), and it parses back as such.
#[test]
fn a_probe_on_the_rtx_stream_is_padded_as_any_rtp_packet() {
    use shared::marshal::{Marshal, MarshalSize, Unmarshal};
    let epoch = Instant::now();
    let mut responder = rtci_interceptor::compat::Solo::new(NackResponderBuilder::new().build());
    responder.bind_local_stream(&stream_info());
    responder.handle_write(media(epoch, 1)).unwrap();
    while responder.poll_write().is_some() {}
    let at = epoch + Duration::from_millis(100);
    responder.handle_control(Leg::Read, request(1, at));
    while responder.poll_read().is_some() {}
    responder.handle_timeout(at).unwrap();
    // Every packet on the RTX stream without a payload: what the cluster was filled with,
    // whatever its header says.
    let probes: Vec<rtp::Packet> = std::iter::from_fn(|| responder.poll_write())
        .filter_map(|out| match out.message.packet {
            Packet::Rtp(rtp) if rtp.header.ssrc == RTX_SSRC && rtp.payload.is_empty() => Some(rtp),
            _ => None,
        })
        .collect();
    assert!(probes.len() >= 20, "a cluster of probes: {}", probes.len());
    for probe in &probes {
        let wire = probe.marshal().unwrap();
        let header_len = probe.header.marshal_size();
        assert_eq!(wire[0] & 0x20, 0x20, "the P bit is set: {:02x}", wire[0]);
        assert!(wire.len() > header_len, "padding follows the header");
        let count = usize::from(wire[wire.len() - 1]);
        assert_eq!(
            wire.len() - header_len,
            count,
            "the last octet counts every octet after the header, itself included"
        );
        let mut buf = &wire[..];
        let parsed = rtp::Packet::unmarshal(&mut buf).unwrap();
        assert!(parsed.header.padding);
        assert!(parsed.payload.is_empty(), "the padding is not payload");
        assert_eq!(parsed.header.ssrc, RTX_SSRC);
        assert_eq!(parsed.header.payload_type, 97);
    }
}

/// RFC 7714 section 7.2: "It is RECOMMENDED that the RTP padding mechanism not be used unless
/// it is necessary to disguise the length of the underlying Plaintext." With
/// `with_probe_padding(false)` the responder makes no padding-only packet for a probe
/// cluster, whether the pacer asks for some (`ProbeFill`) or there is no pacer; the default
/// fills the same cluster with padding.
#[test]
fn without_probe_padding_no_cluster_is_filled_with_padding() {
    let epoch = Instant::now();
    let padding_made = |probe_padding: bool, fill: Option<usize>| {
        let mut responder = rtci_interceptor::compat::Solo::new(
            NackResponderBuilder::new()
                .with_probe_padding(probe_padding)
                .build(),
        );
        responder.bind_local_stream(&stream_info());
        responder.handle_write(media(epoch, 1)).unwrap();
        while responder.poll_write().is_some() {}
        let at = epoch + Duration::from_millis(100);
        let mut carrier = request(1, at);
        if let Some(octets) = fill {
            carrier.add(ProbeFill { cluster: 1, octets });
        }
        responder.handle_control(Leg::Read, carrier);
        while responder.poll_read().is_some() {}
        responder.handle_timeout(at).unwrap();
        std::iter::from_fn(|| responder.poll_write())
            .filter(
                |packet| matches!(&packet.message.packet, Packet::Rtp(rtp) if rtp.header.padding),
            )
            .count()
    };
    assert!(
        padding_made(true, None) >= 20,
        "the default pads the cluster"
    );
    assert!(
        padding_made(true, Some(6000)) >= 20,
        "the default pads the cluster"
    );
    assert_eq!(0, padding_made(false, None), "no pacer: no padding");
    assert_eq!(
        0,
        padding_made(false, Some(6000)),
        "a pacer's fill: no padding"
    );
}
