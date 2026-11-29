//! FEC as the data of a bandwidth probe (RFC 8854 section 8: "when probing bandwidth, i.e.,
//! speculatively sending extra data to determine if additional link capacity exists, FEC data
//! SHOULD be used as the additional data").
//!
//! A probe cluster (`ProbeRequest`) reaches the NACK responder first on the read leg, then the
//! FEC encoder. With the pacer's `ProbeFill` on it (the padding the cluster needs beyond the
//! media the pacer holds), an RFC 8627 FlexFEC encoder fills it with repair packets over the
//! newest source packets, and the responder, told by the encoder that it fills that stream's
//! clusters, pads none of it. Without `ProbeFill` (no pacer in the chain) the responder pads
//! as before.

use bytes::Bytes;
use rtci_interceptor::{
    Attribute, AttributedPacket, FlexFecHeader, FlexFecSendBuilder, Interceptor,
    NackResponderBuilder, Packet, ProbeFill, ProbeRequest, RTCPFeedback, Registry, Slot,
    StreamInfo, TaggedPacket,
};
use shared::TransportContext;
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
/// packet is made for it; without the pacer's `ProbeFill` (no pacer to send a cluster from the
/// FEC) the responder pads it too.
#[test]
fn without_probe_fill_or_a_pacer_the_cluster_is_padding() {
    let epoch = Instant::now();
    let mut chain = make_chain(false);
    send_media(&mut chain, epoch);
    let (fec, padding, _) = probe(&mut chain, epoch + Duration::from_millis(100), true);
    assert_eq!(fec, 0, "probe_fill off: no repair packets");
    assert!(padding > 0, "probe_fill off: padding");

    let mut chain = make_chain(true);
    send_media(&mut chain, epoch);
    let (fec, padding, _) = probe(&mut chain, epoch + Duration::from_millis(100), false);
    assert_eq!(fec, 0, "no pacer: no repair packets");
    assert!(padding > 0, "no pacer: the responder pads the cluster");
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
