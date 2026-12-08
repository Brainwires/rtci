//! The sizes of what the interceptor chain moves per packet (the 0.7 packet-path redesign,
//! issue #123). A packet is moved several times per interceptor (a push, a pop and the moves
//! between them), so its size is paid at every hop.
//!
//! Each limit is the size on a 64-bit target when it was last changed: a change that grows a
//! type fails here, and a phase of the redesign that shrinks one lowers its limit in the same
//! change. The limits are checked when the test is compiled (`cargo check --all-targets`) as
//! well as when it runs.
//!
//! | type | 0.6.13 | now |
//! |---|---|---|
//! | `TaggedPacket` (`TransportMessage<AttributedPacket>`) | 224 | 248 |
//! | `AttributedPacket` | 136 | 160 |
//! | `PacketMeta` (was `Vec<Attribute>`, 24) | — | 48 |
//! | `Packet` | 112 | 112 |
//! | `rtp::header::Header` | 80 | 80 |
//! | `shared::TransportContext` | 68 | 68 |
//! | `ControlMsg` (phase 2; a carrier was a `TaggedPacket`) | — | 136 |
//! | `Control` | — | 88 |
//!
//! Phase 1 grew the packet by 24 bytes: `PacketMeta`'s typed fields (the session, the flags,
//! where a retransmission came from, the transport-wide sequence number, the probe cluster and
//! the extras, 48 bytes) replace a 24-byte `Vec` that allocated for every packet carrying
//! anything, the session tag every packet carries included. Phase 2 moves the control messages
//! off empty RTCP packets onto a lane of their own: a `ControlMsg` (136 bytes, its largest
//! body an `RtcpSessionControl` naming a stream's MID and RIDs) is what moved where a 248-byte
//! carrier did. Phase 3 takes the transport context (68 bytes) out of the packet for a 4-byte
//! path id.

use rtci_interceptor::{AttributedPacket, Control, ControlMsg, Packet, PacketMeta, TaggedPacket};
use std::mem::size_of;

/// `TransportMessage<AttributedPacket>`: the packet, its metadata, its arrival or send time
/// and its transport context.
const TAGGED_PACKET: usize = 248;
/// The packet and its metadata.
const ATTRIBUTED_PACKET: usize = 160;
/// What the interceptors know about a packet.
const PACKET_META: usize = 48;
/// An RTP packet (header and payload) or an RTCP compound packet.
const PACKET: usize = 112;
/// The RTP header: the fixed fields, the CSRC list and the header extensions.
const RTP_HEADER: usize = 80;
/// The transport context: local and peer address, ECN, protocol.
const TRANSPORT_CONTEXT: usize = 68;
/// A control message: its time, its session, its body and its companions.
const CONTROL_MSG: usize = 136;
/// A control message's body.
const CONTROL: usize = 88;

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<TaggedPacket>() <= TAGGED_PACKET);
    assert!(size_of::<AttributedPacket>() <= ATTRIBUTED_PACKET);
    assert!(size_of::<PacketMeta>() <= PACKET_META);
    assert!(size_of::<Packet>() <= PACKET);
    assert!(size_of::<rtp::header::Header>() <= RTP_HEADER);
    assert!(size_of::<shared::TransportContext>() <= TRANSPORT_CONTEXT);
    assert!(size_of::<ControlMsg>() <= CONTROL_MSG);
    assert!(size_of::<Control>() <= CONTROL);
};

#[test]
fn what_the_chain_moves_per_packet_does_not_grow() {
    let sizes = [
        ("TaggedPacket", size_of::<TaggedPacket>(), TAGGED_PACKET),
        (
            "AttributedPacket",
            size_of::<AttributedPacket>(),
            ATTRIBUTED_PACKET,
        ),
        ("PacketMeta", size_of::<PacketMeta>(), PACKET_META),
        ("Packet", size_of::<Packet>(), PACKET),
        (
            "rtp::header::Header",
            size_of::<rtp::header::Header>(),
            RTP_HEADER,
        ),
        (
            "shared::TransportContext",
            size_of::<shared::TransportContext>(),
            TRANSPORT_CONTEXT,
        ),
        ("ControlMsg", size_of::<ControlMsg>(), CONTROL_MSG),
        ("Control", size_of::<Control>(), CONTROL),
    ];
    for (name, size, limit) in sizes {
        eprintln!("packet_sizes: {name}: {size} bytes (limit {limit} on 64-bit targets)");
        if cfg!(target_pointer_width = "64") {
            assert!(size <= limit, "{name} is {size} bytes, over its {limit}");
        }
    }
}
