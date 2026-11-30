//! RFC 7741 section 4.4: "It is OPTIONAL for a packetizer implementing this RTP specification to
//! pay attention to the partition boundaries within an encoded frame." The payloader a
//! connection builds for a VP8 sender cuts each frame at MTU boundaries without regard to its
//! partitions by default, as libwebrtc's `RtpPacketizerVp8` does (`S` on the first packet only,
//! `PID` 0); under the `StrictRfc` behaviour profile (`set_vp8_ignore_partitions(false)`) it
//! starts each partition in a new packet, what section 3 RECOMMENDS. The default costs about
//! one packet fewer a frame (`partition_packets_cost_a_packet_a_frame_of_a_libvpx_stream`).

use anyhow::Result;
use bytes::Bytes;
use rtci::peer_connection::RTCPeerConnectionBuilder;
use rtci::peer_connection::configuration::BehaviourProfile;
use rtci::peer_connection::configuration::media_engine::{MIME_TYPE_VP8, MediaEngine};
use rtci::rtp::codec::vp8::Vp8Packet;
use rtci::rtp::packetizer::{Depacketizer, Payloader};
use rtci::rtp_transceiver::rtp_sender::{RTCRtpCodec, RtpCodecKind};
use std::time::Instant;

/// The frames of `examples/test-data/output_vp8.ivf` (libvpx, 176x144): 300 frames, 10 of
/// them key frames, each with one token partition.
fn libvpx_frames() -> Vec<Bytes> {
    let data = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/test-data/output_vp8.ivf"),
    )
    .expect("the VP8 fixture");
    let header_len = usize::from(u16::from_le_bytes([data[6], data[7]]));
    let mut offset = header_len;
    let mut frames = Vec::new();
    while offset + 12 <= data.len() {
        let size = u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap()) as usize;
        frames.push(Bytes::copy_from_slice(
            &data[offset + 12..offset + 12 + size],
        ));
        offset += 12 + size;
    }
    frames
}

/// The second frame of the stream: a 331-byte inter frame whose first partition is 152 bytes,
/// followed by one token partition.
fn libvpx_inter_frame() -> Bytes {
    let frame = libvpx_frames().swap_remove(1);
    assert_eq!(frame.len(), 331);
    assert_eq!(frame[0] & 0x01, 1, "an inter frame");
    frame
}

/// The payloader a VP8 sender of a connection built with `media_engine` uses.
fn payloader(mut media_engine: MediaEngine) -> Result<Box<dyn Payloader>> {
    media_engine.register_default_codecs()?;
    let mut pc = RTCPeerConnectionBuilder::new()
        .with_media_engine(media_engine)
        .build(Instant::now())?;
    let transceiver = pc.add_transceiver_from_kind(RtpCodecKind::Video, None)?;
    let sender = pc
        .rtp_transceiver(transceiver)
        .and_then(|t| t.sender())
        .expect("a video transceiver has a sender");
    let codec = RTCRtpCodec {
        mime_type: MIME_TYPE_VP8.to_owned(),
        clock_rate: 90_000,
        ..Default::default()
    };
    Ok(pc.rtp_sender(sender).expect("sender").payloader(&codec)?)
}

/// The `(S, PID)` of each packet a VP8 sender of a connection built with `media_engine` makes
/// of one frame.
fn packetization(media_engine: MediaEngine) -> Result<Vec<(u8, u8)>> {
    let payloads = payloader(media_engine)?.payload(1200, &libvpx_inter_frame())?;
    let mut descriptors = Vec::new();
    for payload in &payloads {
        let mut packet = Vp8Packet::default();
        packet.depacketize(payload)?;
        descriptors.push((packet.s, packet.pid));
    }
    Ok(descriptors)
}

/// By default, and under `Chrome`, the frame is cut without regard to its partitions: the
/// 331-octet frame is one packet, `S` 1 and `PID` 0 (RFC 7741 4.4; libwebrtc's form).
#[test]
fn by_default_a_vp8_frame_is_cut_without_regard_to_its_partitions() -> Result<()> {
    // The media engine an application builds without naming a profile.
    assert_eq!(packetization(MediaEngine::default())?, [(1, 0)]);
    assert_eq!(
        packetization(MediaEngine::for_profile(BehaviourProfile::Rfc))?,
        [(1, 0)]
    );
    assert_eq!(
        packetization(MediaEngine::for_profile(BehaviourProfile::Chrome))?,
        [(1, 0)]
    );
    Ok(())
}

/// RFC 7741 section 3's RECOMMENDED form, under `StrictRfc` or with
/// `set_vp8_ignore_partitions(false)`: each partition starts a packet of its own, labelled with
/// its `PID` and `S` (sections 4.2, 4.4).
#[test]
fn with_partitions_respected_each_vp8_partition_starts_a_packet() -> Result<()> {
    assert_eq!(
        packetization(MediaEngine::for_profile(BehaviourProfile::StrictRfc))?,
        [(1, 0), (1, 1)]
    );
    let mut media_engine = MediaEngine::for_profile(BehaviourProfile::Rfc);
    media_engine.set_vp8_ignore_partitions(false);
    assert_eq!(packetization(media_engine)?, [(1, 0), (1, 1)]);
    Ok(())
}

/// What respecting partitions costs, counted: the packets each form makes of the 300 frames of
/// the libvpx stream at 1200-octet payloads (the descriptor carries the PictureID, so 3 octets
/// of it for the first 128 frames and 4 after). Respecting partitions sends the first partition
/// (the frame header and the modes) and the token partition in packets of their own: 678
/// packets, 2.26 a frame; cut without regard to them the frame fills packets in turn: 389, 1.30
/// a frame. 289 of the 300 frames take one packet fewer, none more.
#[test]
fn partition_packets_cost_a_packet_a_frame_of_a_libvpx_stream() -> Result<()> {
    let frames = libvpx_frames();
    assert_eq!(frames.len(), 300);
    let mut respecting = payloader(MediaEngine::for_profile(BehaviourProfile::StrictRfc))?;
    let mut default = payloader(MediaEngine::for_profile(BehaviourProfile::Rfc))?;
    let (mut with_partitions, mut without, mut fewer) = (0, 0, 0);
    for frame in &frames {
        let a = respecting.payload(1200, frame)?;
        let b = default.payload(1200, frame)?;
        assert!(b.len() <= a.len(), "{} against {}", b.len(), a.len());
        assert_eq!(carried(&a), frame.len(), "every octet once");
        assert_eq!(carried(&b), frame.len(), "every octet once");
        if b.len() < a.len() {
            fewer += 1;
        }
        with_partitions += a.len();
        without += b.len();
    }
    println!(
        "VP8-PACKETS 300 libvpx frames at 1200 octets: partitions respected {with_partitions}, \
         ignored {without}, {fewer} frames one packet fewer"
    );
    assert_eq!((with_partitions, without, fewer), (678, 389, 289));
    Ok(())
}

/// The octets of the frame `payloads` carry, their descriptors (RFC 7741 4.2) taken off.
fn carried(payloads: &[Bytes]) -> usize {
    payloads
        .iter()
        .map(|payload| {
            Vp8Packet::default()
                .depacketize(payload)
                .expect("a VP8 payload")
                .len()
        })
        .sum()
}
