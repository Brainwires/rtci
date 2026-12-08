//! Packetize, put on the wire, depacketize: every codec of the frame API round trips.

use std::time::{Duration, Instant};

use bytes::Bytes;
use rtp::packet::Packet;
use shared::marshal::{Marshal, MarshalSize, Unmarshal};

use super::*;

/// Payload bytes with no zero octet (so no H.264 / H.265 start code appears inside a NAL unit).
pub(super) fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| ((i * 31 + seed as usize) % 255) as u8 + 1)
        .collect()
}

/// A VP8 frame: the frame tag's `P` bit is 0 on a key frame (RFC 6386 section 9.1).
pub(super) fn vp8_frame(key: bool, len: usize, seed: u8) -> Bytes {
    let mut data = pattern(len, seed);
    data[0] = if key { 0x10 } else { 0x11 };
    Bytes::from(data)
}

/// Bytes the VP9 payloader cannot read as a header (the frame marker is not 0b10), so that
/// only what the frame's info says counts.
pub(super) fn vp9_frame(len: usize, seed: u8) -> Bytes {
    let mut data = pattern(len, seed);
    data[0] = 0x01;
    Bytes::from(data)
}

fn leb128(mut value: usize, out: &mut Vec<u8>) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// One OBU with its size field (low-overhead format), with an extension header for `layer`
/// (`(temporal_id, spatial_id)`).
fn obu(obu_type: u8, layer: Option<(u8, u8)>, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![(obu_type << 3) | 0x02 | if layer.is_some() { 0x04 } else { 0 }];
    if let Some((temporal_id, spatial_id)) = layer {
        out.push((temporal_id << 5) | (spatial_id << 3));
    }
    leb128(payload.len(), &mut out);
    out.extend_from_slice(payload);
    out
}

/// An AV1 temporal unit (or one layer's frame of it): a key frame has a sequence header and a
/// frame OBU of `frame_type` KEY_FRAME, shown (AV1 specification 5.9.2, 7.5).
pub(super) fn av1_unit(key: bool, layer: Option<(u8, u8)>, len: usize, seed: u8) -> Bytes {
    let mut data = vec![];
    if key {
        // seq_profile 0, still_picture 0, reduced_still_picture_header 0.
        data.extend(obu(1, None, &[0x00, 0x00, 0x00, 0x0a]));
    }
    let mut frame = vec![if key { 0x10 } else { 0x30 }];
    frame.extend(pattern(len, seed));
    data.extend(obu(6, layer, &frame));
    Bytes::from(data)
}

/// An H.264 access unit in Annex B: SPS, PPS and an IDR slice, or a non-IDR slice.
pub(super) fn h264_unit(key: bool, len: usize, seed: u8) -> Bytes {
    let start = [0u8, 0, 0, 1];
    let mut data = vec![];
    if key {
        data.extend(start);
        data.extend([0x67, 0x42, 0xc0, 0x1f, 0x8c, 0x8d]);
        data.extend(start);
        data.extend([0x68, 0xce, 0x3c, 0x80]);
        data.extend(start);
        // nal_unit_type 5; first_mb_in_slice 0 is the first bit set.
        data.extend([0x65, 0x88]);
    } else {
        data.extend(start);
        data.extend([0x41, 0x9a]);
    }
    data.extend(pattern(len, seed));
    Bytes::from(data)
}

/// An H.265 access unit in Annex B: VPS, SPS, PPS and an IDR_W_RADL slice, or a TRAIL_R one.
pub(super) fn h265_unit(key: bool, len: usize, seed: u8) -> Bytes {
    let start = [0u8, 0, 0, 1];
    let mut data = vec![];
    if key {
        for (header, body) in [
            (32u8, [0x0c, 0x01, 0xff]),
            (33, [0x01, 0x01, 0x60]),
            (34, [0xc1, 0x73, 0xd0]),
        ] {
            data.extend(start);
            data.extend([header << 1, 0x01]);
            data.extend(body);
        }
        data.extend(start);
        // IDR_W_RADL (19); first_slice_segment_in_pic_flag set.
        data.extend([19 << 1, 0x01, 0xaf]);
    } else {
        data.extend(start);
        data.extend([1 << 1, 0x01, 0xd0]);
    }
    data.extend(pattern(len, seed));
    Bytes::from(data)
}

/// The packet as the peer reads it from the wire.
pub(super) fn wire(packet: &Packet) -> Packet {
    let raw = packet.marshal().expect("marshal");
    Packet::unmarshal(&mut raw.as_ref()).expect("unmarshal")
}

/// Pushes `packets` (in the order given) through an assembler, one millisecond apart from
/// `t0`, and returns the frames it gave back.
pub(super) fn assemble(
    assembler: &mut FrameAssembler,
    t0: Instant,
    packets: &[Packet],
) -> Vec<ReceivedFrame> {
    let mut frames = vec![];
    for (i, packet) in packets.iter().enumerate() {
        assembler.push(t0 + Duration::from_millis(i as u64), wire(packet));
        while let Some(frame) = assembler.poll_frame() {
            frames.push(frame);
        }
    }
    frames
}

/// Packetizes `frames` and assembles them again; checks what every codec must hold.
fn round_trip(
    codec: FrameCodec,
    config: PacketizerConfig,
    assembler_config: AssemblerConfig,
    frames: &[EncodedFrame],
) -> (Vec<Vec<Packet>>, Vec<ReceivedFrame>) {
    let mut packetizer = FramePacketizer::new(codec, config.clone());
    let packets: Vec<Vec<Packet>> = frames
        .iter()
        .map(|f| packetizer.packetize(f).expect("packetize"))
        .collect();
    let mut sequence = config.first_sequence_number;
    for (frame, packets) in frames.iter().zip(&packets) {
        assert!(!packets.is_empty());
        for (i, p) in packets.iter().enumerate() {
            assert!(p.header.marshal_size() + p.payload.len() <= config.mtu);
            assert_eq!(p.header.sequence_number, sequence);
            sequence = sequence.wrapping_add(1);
            assert_eq!(p.header.ssrc, config.ssrc);
            assert_eq!(p.header.payload_type, config.payload_type);
            if codec.is_video() {
                assert_eq!(
                    p.header.timestamp,
                    config.timestamp_offset.wrapping_add(frame.timestamp)
                );
                assert_eq!(
                    p.header.marker,
                    i + 1 == packets.len() && frame.info.end_of_picture(),
                    "the marker is on the picture's last packet only"
                );
            }
        }
    }
    let mut assembler = FrameAssembler::new(codec, assembler_config);
    let all: Vec<Packet> = packets.iter().flatten().cloned().collect();
    let received = assemble(&mut assembler, Instant::now(), &all);
    assert_eq!(assembler.stats().packets_given_up, 0);
    assert_eq!(assembler.stats().key_frame_requests, 0);
    assert!(assembler.poll_key_frame_request().is_none());
    (packets, received)
}

fn check_same(frames: &[EncodedFrame], received: &[ReceivedFrame], offset: u32) {
    assert_eq!(received.len(), frames.len());
    for (sent, got) in frames.iter().zip(received) {
        assert_eq!(got.data, sent.data, "the bitstream comes back unchanged");
        assert_eq!(got.rtp_timestamp, offset.wrapping_add(sent.timestamp));
        assert_eq!(got.keyframe, sent.info.is_keyframe());
        assert!(!got.follows_loss);
    }
}

fn video_frames(make: impl Fn(bool, usize, u8) -> Bytes) -> Vec<EncodedFrame> {
    // A key frame over several packets, then delta frames of one and of several packets.
    [(true, 3500), (false, 200), (false, 2600), (false, 40)]
        .iter()
        .enumerate()
        .map(|(i, &(key, len))| {
            EncodedFrame::new(make(key, len, i as u8), i as u32 * 3000).with_keyframe(key)
        })
        .collect()
}

#[test]
fn vp8_frames_round_trip() {
    let config = PacketizerConfig::new(0x1111, 96)
        .with_start(65_534, 0xffff_fc00)
        .with_mtu(600)
        .with_vp8_ignore_partitions(true);
    let frames = video_frames(vp8_frame);
    let (packets, received) = round_trip(
        FrameCodec::Vp8,
        config.clone(),
        AssemblerConfig::new(),
        &frames,
    );
    assert!(packets[0].len() >= 6, "the key frame is fragmented");
    check_same(&frames, &received, config.timestamp_offset);
    // The sequence numbers wrapped inside the first frame, the timestamps in the second.
    assert_eq!(received[0].sequence_numbers.0, 65_534);
    assert!(received[1].rtp_timestamp < received[0].rtp_timestamp);
}

#[test]
fn vp9_frames_round_trip() {
    let config = PacketizerConfig::new(0x2222, 98)
        .with_start(100, 1)
        .with_mtu(500);
    let frames: Vec<EncodedFrame> = video_frames(|_, len, seed| vp9_frame(len, seed));
    let (_, received) = round_trip(FrameCodec::Vp9, config, AssemblerConfig::new(), &frames);
    check_same(&frames, &received, 1);
    assert!(received.iter().all(|f| f.end_of_picture));
}

#[test]
fn av1_temporal_units_round_trip_with_and_without_the_dependency_descriptor() {
    let frames = video_frames(|key, len, seed| av1_unit(key, None, len, seed));
    for descriptor in [None, Some(5u8)] {
        let mut config = PacketizerConfig::new(0x3333, 45)
            .with_start(7, 0)
            .with_mtu(700);
        let mut assembler = AssemblerConfig::new();
        if let Some(id) = descriptor {
            config = config.with_dependency_descriptor(id, 1000);
            assembler = assembler.with_dependency_descriptor(id);
        }
        let (packets, received) = round_trip(FrameCodec::Av1, config, assembler, &frames);
        check_same(&frames, &received, 0);
        // The descriptor goes on every packet when negotiated; its structure on the key
        // frame's first packet only (AV1 RTP specification A.4).
        for p in packets.iter().flatten() {
            assert_eq!(p.header.get_extension(5).is_some(), descriptor.is_some());
        }
        if descriptor.is_some() {
            let numbers: Vec<u16> = received
                .iter()
                .map(|f| f.dependency_descriptor.as_ref().unwrap().frame_number)
                .collect();
            assert_eq!(numbers, vec![1000, 1001, 1002, 1003]);
            let first = packets[0][0].header.get_extension(5).unwrap();
            let second = packets[0][1].header.get_extension(5).unwrap();
            assert!(
                first.len() > second.len(),
                "the structure rides the first packet"
            );
        }
    }
}

#[test]
fn h264_access_units_round_trip() {
    let config = PacketizerConfig::new(0x4444, 102)
        .with_start(9, 12_345)
        .with_mtu(800);
    let frames = video_frames(h264_unit);
    let (_, received) = round_trip(FrameCodec::H264, config, AssemblerConfig::new(), &frames);
    check_same(&frames, &received, 12_345);
}

#[test]
fn h265_access_units_round_trip() {
    let config = PacketizerConfig::new(0x5555, 104)
        .with_start(40_000, 3)
        .with_mtu(800);
    let frames = video_frames(h265_unit);
    let (_, received) = round_trip(FrameCodec::H265, config, AssemblerConfig::new(), &frames);
    check_same(&frames, &received, 3);
}

#[test]
fn opus_frames_round_trip_with_the_talkspurt_marker() {
    let ticks = FrameCodec::Opus.ticks(Duration::from_millis(20));
    assert_eq!(ticks, 960);
    // Frames at 0, 20 and 40 ms, then a silence (DTX) and a talkspurt at 100 ms.
    let frames: Vec<EncodedFrame> = [0u32, 1, 2, 5]
        .iter()
        .map(|&i| {
            EncodedFrame::new(Bytes::from(pattern(80, i as u8)), i * ticks)
                .with_talkspurt_start(i == 5)
        })
        .collect();
    let config = PacketizerConfig::new(0x6666, 111).with_start(1, 480);
    let (packets, received) = round_trip(FrameCodec::Opus, config, AssemblerConfig::new(), &frames);
    let markers: Vec<bool> = packets.iter().map(|p| p[0].header.marker).collect();
    assert_eq!(markers, vec![false, false, false, true]);
    let timestamps: Vec<u32> = packets.iter().map(|p| p[0].header.timestamp).collect();
    assert_eq!(timestamps, vec![480, 1440, 2400, 5280]);
    assert_eq!(received.len(), 4);
    for (sent, got) in frames.iter().zip(&received) {
        assert_eq!(got.data, sent.data);
        assert!(!got.keyframe);
    }
}

#[test]
fn codecs_know_their_clock_and_mime_type() {
    for codec in [
        FrameCodec::Opus,
        FrameCodec::Vp8,
        FrameCodec::Vp9,
        FrameCodec::Av1,
        FrameCodec::H264,
        FrameCodec::H265,
    ] {
        assert_eq!(FrameCodec::from_mime_type(codec.mime_type()), Some(codec));
        assert_eq!(codec.is_video(), codec.clock_rate() == 90_000);
    }
    assert_eq!(
        FrameCodec::from_mime_type("video/hevc"),
        Some(FrameCodec::H265)
    );
    assert_eq!(
        FrameCodec::from_mime_type("VIDEO/vp8"),
        Some(FrameCodec::Vp8)
    );
    assert_eq!(FrameCodec::from_mime_type("video/rtx"), None);
    assert_eq!(FrameCodec::from_mime_type("audio/vp8"), None);
    assert_eq!(FrameCodec::Vp8.ticks(Duration::from_secs(1) / 30), 3000);
    assert_eq!(FrameCodec::Opus.clock_rate(), 48_000);
}

#[test]
fn an_mtu_without_room_for_a_payload_is_refused() {
    let mut packetizer =
        FramePacketizer::new(FrameCodec::Vp8, PacketizerConfig::new(1, 96).with_mtu(12));
    assert!(
        packetizer
            .packetize(&EncodedFrame::new(vp8_frame(true, 10, 0), 0))
            .is_err()
    );
    assert_eq!(packetizer.next_sequence_number(), 0);
}
