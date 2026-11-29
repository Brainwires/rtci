//! RFC 7941 sections 4.2.3 and 4.2.4 at the interceptor handler: the MID goes out on a stream's
//! packets until the peer's report on that stream arrives, then stops; a repair stream, on its
//! own SSRC, keeps it until it is reported on too.

use super::*;
use crate::peer_connection::configuration::media_engine::MediaEngineHeaderExtension;
use interceptor::StreamInfo;
use rtcp::reception_report::ReceptionReport;
use sansio::Protocol;
use shared::TransportContext;

const MID_ID: u8 = 4;
const MEDIA_SSRC: u32 = 0x5151_0001;
const RTX_SSRC: u32 = 0x5151_0002;

/// Hands out on `poll_write` whatever it was given on `handle_write`; reads go nowhere.
#[derive(Default)]
struct QueueChain {
    writes: VecDeque<TaggedPacket>,
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for QueueChain {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = Error;
    type Time = Instant;

    fn handle_read(&mut self, _: TaggedPacket) -> Result<()> {
        Ok(())
    }
    fn poll_read(&mut self) -> Option<TaggedPacket> {
        None
    }
    fn handle_write(&mut self, msg: TaggedPacket) -> Result<()> {
        self.writes.push_back(msg);
        Ok(())
    }
    fn poll_write(&mut self) -> Option<TaggedPacket> {
        self.writes.pop_front()
    }
    fn handle_event(&mut self, _: ()) -> Result<()> {
        Ok(())
    }
    fn poll_event(&mut self) -> Option<()> {
        None
    }
    fn handle_timeout(&mut self, _: Instant) -> Result<()> {
        Ok(())
    }
    fn poll_timeout(&mut self) -> Option<Instant> {
        None
    }
    fn close(&mut self) -> Result<()> {
        Ok(())
    }
}

impl Interceptor for QueueChain {
    fn bind_local_stream(&mut self, _: &StreamInfo) {}
    fn unbind_local_stream(&mut self, _: &StreamInfo) {}
    fn bind_remote_stream(&mut self, _: &StreamInfo) {}
    fn unbind_remote_stream(&mut self, _: &StreamInfo) {}
}

fn rtp_with_mid(ssrc: u32, sequence_number: u16) -> rtp::Packet {
    let mut header = rtp::Header {
        version: 2,
        payload_type: 96,
        ssrc,
        sequence_number,
        ..Default::default()
    };
    header
        .set_extension(MID_ID, bytes::Bytes::from_static(b"0"))
        .unwrap();
    rtp::Packet {
        header,
        payload: bytes::Bytes::from_static(&[1, 2, 3]),
    }
}

fn receiver_report(ssrc: u32, last_sequence_number: u32) -> Packet {
    Packet::Rtcp(vec![Box::new(ReceiverReport {
        ssrc: 0x0909_0909,
        reports: vec![ReceptionReport {
            ssrc,
            last_sequence_number,
            ..Default::default()
        }],
        ..Default::default()
    })])
}

/// The handler of a connection that negotiated the MID extension with id [`MID_ID`].
struct Rig {
    ctx: InterceptorHandlerContext,
    chain: QueueChain,
    transceivers: Vec<RTCRtpTransceiverInternal>,
    media_engine: MediaEngine,
    stats: RTCStatsAccumulator,
}

impl Rig {
    fn new(every_packet: bool) -> Self {
        let mut media_engine = MediaEngine::default();
        media_engine.negotiated_header_extensions.insert(
            u16::from(MID_ID),
            MediaEngineHeaderExtension {
                uri: ::sdp::extmap::SDES_MID_URI.to_owned(),
                is_audio: true,
                is_video: true,
                ..Default::default()
            },
        );
        Self {
            ctx: InterceptorHandlerContext {
                is_dtls_handshake_complete: true,
                ..Default::default()
            }
            .with_sdes_header_extensions_on_every_packet(every_packet),
            chain: QueueChain::default(),
            transceivers: vec![],
            media_engine,
            stats: RTCStatsAccumulator::default(),
        }
    }

    /// The packet as it leaves the handler for the transport.
    fn send(&mut self, packet: rtp::Packet) -> rtp::Packet {
        assert!(
            packet.header.get_extension(MID_ID).is_some(),
            "precondition: written with the MID"
        );
        let mut handler = InterceptorHandler::new(
            &mut self.ctx,
            &mut self.transceivers,
            &self.media_engine,
            &mut self.chain,
            &mut self.stats,
            None,
        );
        handler
            .handle_write(TaggedRTCMessageInternal {
                now: Instant::now(),
                transport: TransportContext::default(),
                message: RTCMessageInternal::Rtp(RTPMessage::Packet(Packet::Rtp(packet))),
            })
            .unwrap();
        let out =
            std::iter::from_fn(|| handler.poll_write()).find_map(|message| match message.message {
                RTCMessageInternal::Rtp(RTPMessage::Packet(Packet::Rtp(packet))) => Some(packet),
                _ => None,
            });
        out.expect("the packet goes out")
    }

    /// RTCP the peer sent, read through the handler.
    fn receive(&mut self, packet: Packet) {
        let mut handler = InterceptorHandler::new(
            &mut self.ctx,
            &mut self.transceivers,
            &self.media_engine,
            &mut self.chain,
            &mut self.stats,
            None,
        );
        handler
            .handle_read(TaggedRTCMessageInternal {
                now: Instant::now(),
                transport: TransportContext::default(),
                message: RTCMessageInternal::Rtp(RTPMessage::Packet(packet)),
            })
            .unwrap();
    }
}

#[test]
fn the_mid_stops_on_a_stream_once_the_peer_reports_on_it() {
    let mut rig = Rig::new(false);
    for sequence_number in 1..=5 {
        let sent = rig.send(rtp_with_mid(MEDIA_SSRC, sequence_number));
        assert_eq!(
            sent.header.get_extension(MID_ID).as_deref(),
            Some(&b"0"[..]),
            "packet {sequence_number} goes out before any report"
        );
    }
    // The repair stream's first packet, before any report.
    assert!(
        rig.send(rtp_with_mid(RTX_SSRC, 700))
            .header
            .get_extension(MID_ID)
            .is_some()
    );

    rig.receive(receiver_report(MEDIA_SSRC, 3));
    let sent = rig.send(rtp_with_mid(MEDIA_SSRC, 6));
    assert_eq!(None, sent.header.get_extension(MID_ID), "acknowledged");
    assert!(!sent.header.extension, "nothing else was in the block");
    assert_eq!(sent.payload.as_ref(), &[1, 2, 3]);

    // RFC 7941 4.2.4.1: the repair stream's SSRC has not been reported on.
    assert!(
        rig.send(rtp_with_mid(RTX_SSRC, 701))
            .header
            .get_extension(MID_ID)
            .is_some(),
        "the repair stream keeps its MID"
    );
    rig.receive(receiver_report(RTX_SSRC, 701));
    assert_eq!(
        None,
        rig.send(rtp_with_mid(RTX_SSRC, 702))
            .header
            .get_extension(MID_ID)
    );
}

#[test]
fn with_every_packet_the_mid_stays_after_the_report() {
    let mut rig = Rig::new(true);
    rig.send(rtp_with_mid(MEDIA_SSRC, 1));
    rig.receive(receiver_report(MEDIA_SSRC, 1));
    assert!(
        rig.send(rtp_with_mid(MEDIA_SSRC, 2))
            .header
            .get_extension(MID_ID)
            .is_some()
    );
}
