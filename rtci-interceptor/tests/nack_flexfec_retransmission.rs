//! RFC 8627 section 1.1.7: an answer to an offer of FlexFEC and RTX keeps "only FLEX FEC",
//! whose retransmission takes RTX's place ("The retransmission includes the RTP header of the
//! source packet in addition to the payload"); RFC 8854 section 8 names "Flexible FEC
//! retransmissions" beside RTX. For a stream that negotiated FlexFEC and no RTX, the NACK
//! responder answers a NACK with a FlexFEC retransmission packet (R=1, F=0, section 4.2.2.3) on
//! the repair stream, with everything the responder does for RTX (its rate limit, its give-up,
//! the pacer's accounting). It never sends the packet again under the media SSRC, whose
//! transport-wide number a retransmission would have to share with the original. The repair
//! stream's sequence numbers are one space: the FEC encoder's packets and the retransmissions.

use bytes::Bytes;
use rtci_interceptor::{
    AttributedPacket, Interceptor, NackResponderBuilder, Packet, RTCPFeedback, Registry, Slot,
    StreamInfo, TaggedPacket,
};
use rtcp::transport_feedbacks::transport_layer_nack::{NackPair, TransportLayerNack};
use sansio::Protocol;
use shared::TransportContext;
use shared::marshal::Unmarshal;
use std::time::Instant;

const SSRC: u32 = 0x1234;
const REPAIR_SSRC: u32 = 0x9abc;
const REPAIR_PT: u8 = 49;

/// A video stream with `nack` and RFC 8627 FlexFEC, and no RTX.
fn stream_info() -> StreamInfo {
    StreamInfo {
        ssrc: SSRC,
        ssrc_fec: Some(REPAIR_SSRC),
        clock_rate: 90000,
        mime_type: "video/VP8".to_string(),
        payload_type: 96,
        payload_type_fec: Some(REPAIR_PT),
        mime_type_fec: "video/flexfec".to_string(),
        rtcp_feedback: vec![RTCPFeedback {
            typ: "nack".to_string(),
            parameter: String::new(),
        }],
        ..Default::default()
    }
}

fn rtp(now: Instant, ssrc: u32, payload_type: u8, sequence_number: u16) -> TaggedPacket {
    TaggedPacket {
        now,
        transport: TransportContext::default(),
        message: AttributedPacket::new(Packet::Rtp(rtp::Packet {
            header: rtp::header::Header {
                version: 2,
                marker: true,
                payload_type,
                sequence_number,
                timestamp: 3000 * u32::from(sequence_number),
                ssrc,
                ..Default::default()
            },
            payload: Bytes::from(vec![0x10, sequence_number as u8, 0xAA]),
        })),
    }
}

fn nack(now: Instant, sequence_number: u16) -> TaggedPacket {
    TaggedPacket {
        now,
        transport: TransportContext::default(),
        message: AttributedPacket::new(Packet::Rtcp(vec![Box::new(TransportLayerNack {
            sender_ssrc: 1,
            media_ssrc: SSRC,
            nacks: vec![NackPair {
                packet_id: sequence_number,
                lost_packets: 0,
            }],
        })])),
    }
}

/// A NACK for packet 104 of a FlexFEC-only stream: one packet leaves, on the repair stream
/// (its SSRC and payload type), numbered after the repair packet the encoder sent before it
/// (777, renumbered in the one space: 777, then 778), whose payload is packet 104 as it was
/// sent, header and payload ("Version 2 is binary 10, which is R=1 F=0"); nothing leaves under
/// the media SSRC.
#[test]
fn a_flexfec_only_stream_is_repaired_by_a_flexfec_retransmission_on_the_repair_stream() {
    let mut chain = Registry::new()
        .with(Slot::NackResponder, NackResponderBuilder::new().build())
        .build();
    chain.bind_local_stream(&stream_info());

    let now = Instant::now();
    for sequence_number in 100..110u16 {
        chain
            .handle_write(rtp(now, SSRC, 96, sequence_number))
            .unwrap();
    }
    // A repair packet of the FEC encoder passes the responder on its way to the wire.
    chain
        .handle_write(rtp(now, REPAIR_SSRC, REPAIR_PT, 777))
        .unwrap();
    let written: Vec<rtp::Packet> = std::iter::from_fn(|| chain.poll_write())
        .filter_map(|tagged| match tagged.message.packet {
            Packet::Rtp(packet) => Some(packet),
            _ => None,
        })
        .collect();
    let repair = written
        .iter()
        .find(|packet| packet.header.ssrc == REPAIR_SSRC)
        .expect("the encoder's repair packet passed");
    assert_eq!(777, repair.header.sequence_number, "the space starts at it");

    chain.handle_read(nack(now, 104)).unwrap();
    while chain.poll_read().is_some() {}
    let sent: Vec<rtp::Packet> = std::iter::from_fn(|| chain.poll_write())
        .filter_map(|tagged| match tagged.message.packet {
            Packet::Rtp(packet) => Some(packet),
            _ => None,
        })
        .collect();
    assert!(
        sent.iter().all(|packet| packet.header.ssrc != SSRC),
        "nothing again under the media SSRC: {sent:?}"
    );
    let retransmission = sent
        .iter()
        .find(|packet| packet.header.ssrc == REPAIR_SSRC)
        .expect("a retransmission on the repair stream");
    assert_eq!(REPAIR_PT, retransmission.header.payload_type);
    assert_eq!(778, retransmission.header.sequence_number);
    let source = rtp::Packet::unmarshal(&mut &retransmission.payload[..])
        .expect("the payload is the source packet");
    assert_eq!(SSRC, source.header.ssrc);
    assert_eq!(104, source.header.sequence_number);
    assert_eq!(96, source.header.payload_type);
    assert_eq!(&[0x10, 104, 0xAA], &source.payload[..]);
}
