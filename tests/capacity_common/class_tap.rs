//! DIAGNOSTIC (exp/fec-19-timeline): what a peer's chain puts on the wire and reads, by class,
//! counted in the clear at the wire-most slot (before SRTP), for the instrument's 100 ms trace.

use rtci::interceptor::{Attribute, Interceptor, Packet, StreamInfo, TaggedPacket};
use rtci::sansio::Protocol;
use rtci::shared::marshal::MarshalSize;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Cumulative counts (octets on the wire before SRTP, unless named otherwise).
#[derive(Debug, Default, Clone, Copy)]
pub struct ClassCounts {
    pub audio: u64,
    pub video: u64,
    /// RTX packets that carry a repaired packet.
    pub rtx_repair: u64,
    /// Padding-only RTX packets (probe padding).
    pub rtx_padding: u64,
    /// FlexFEC retransmissions (R=1, F=0).
    pub flexfec_r1: u64,
    /// FlexFEC parity repair packets.
    pub flexfec_parity: u64,
    /// Packets marked as a probe cluster's (`ProbePacket`), any class.
    pub probe_marked: u64,
    /// Retransmissions under the media SSRC (`Attribute::Retransmission` on a media packet).
    pub media_ssrc_repair: u64,
    /// Sequence numbers asked for by the NACKs read.
    pub nacked: u64,
    /// PLIs and FIRs read.
    pub key_requests: u64,
}

pub type Counts = Arc<Mutex<ClassCounts>>;

/// Counts what passes, changes nothing.
pub struct ClassTap {
    counts: Counts,
    read_queue: VecDeque<TaggedPacket>,
    write_queue: VecDeque<TaggedPacket>,
}

impl ClassTap {
    pub fn new(counts: Counts) -> Self {
        Self {
            counts,
            read_queue: VecDeque::new(),
            write_queue: VecDeque::new(),
        }
    }
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for ClassTap {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = rtci::shared::error::Error;
    type Time = Instant;

    fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), Self::Error> {
        if let Packet::Rtcp(packets) = &msg.message.packet {
            let mut counts = self.counts.lock().expect("counts");
            for packet in packets {
                let any = packet.as_any();
                if let Some(nack) = any.downcast_ref::<rtci::rtcp::transport_feedbacks::transport_layer_nack::TransportLayerNack>() {
                    counts.nacked += nack
                        .nacks
                        .iter()
                        .map(|pair| pair.packet_list().len() as u64)
                        .sum::<u64>();
                }
                if any.is::<rtci::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication>()
                    || any.is::<rtci::rtcp::payload_feedbacks::full_intra_request::FullIntraRequest>()
                {
                    counts.key_requests += 1;
                }
            }
        }
        self.read_queue.push_back(msg);
        Ok(())
    }

    fn poll_read(&mut self) -> Option<TaggedPacket> {
        self.read_queue.pop_front()
    }

    fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Self::Error> {
        if let Packet::Rtp(packet) = &msg.message.packet {
            let size = packet.marshal_size() as u64;
            let mut counts = self.counts.lock().expect("counts");
            if msg
                .message
                .custom::<rtci::interceptor::ProbePacket>()
                .is_some()
            {
                counts.probe_marked += size;
            }
            let retransmission = msg.message.has(&Attribute::Retransmission);
            match packet.header.payload_type {
                super::OPUS_PT => counts.audio += size,
                super::VP8_PT if retransmission => counts.media_ssrc_repair += size,
                super::VP8_PT => counts.video += size,
                super::RTX_PT | super::RED_RTX_PT if packet.header.padding => {
                    counts.rtx_padding += size;
                }
                super::RTX_PT | super::RED_RTX_PT => counts.rtx_repair += size,
                49 if packet.payload.first().is_some_and(|b| b & 0xC0 == 0x80) => {
                    counts.flexfec_r1 += size;
                }
                49 => counts.flexfec_parity += size,
                _ => {}
            }
        }
        self.write_queue.push_back(msg);
        Ok(())
    }

    fn poll_write(&mut self) -> Option<TaggedPacket> {
        self.write_queue.pop_front()
    }
}

impl Interceptor for ClassTap {
    fn bind_local_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_local_stream(&mut self, _info: &StreamInfo) {}
    fn bind_remote_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_remote_stream(&mut self, _info: &StreamInfo) {}
}
