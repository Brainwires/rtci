//! Simulcast and SVC: each frame leaves with its layer, and comes back with it.

use std::time::Instant;

use rtp::codec::svc::{ScalabilityMode, ScalabilityPattern};
use rtp::packet::Packet;

use super::frame_test::{assemble, av1_unit, vp8_frame, vp9_frame};
use super::*;

/// The frames of `pictures` pictures of `mode`, made by `make(layer)`, packetized.
fn layered(
    packetizer: &mut FramePacketizer,
    mode: ScalabilityMode,
    pictures: u32,
    make: impl Fn(&LayerFrame, u8) -> bytes::Bytes,
) -> (Vec<EncodedFrame>, Vec<Vec<Packet>>) {
    let mut pattern = ScalabilityPattern::new(mode);
    let mut frames = vec![];
    let mut packets = vec![];
    for picture in 0..pictures {
        for layer in pattern.next_picture(picture == 0) {
            let frame = EncodedFrame::new(make(&layer, picture as u8), picture * 3000)
                .with_layer(layer.clone());
            packets.push(packetizer.packetize(&frame).expect("packetize"));
            frames.push(frame);
        }
    }
    (frames, packets)
}

fn check_markers(frames: &[EncodedFrame], packets: &[Vec<Packet>]) {
    for (frame, packets) in frames.iter().zip(packets) {
        for (i, p) in packets.iter().enumerate() {
            assert_eq!(
                p.header.marker,
                frame.info.end_of_picture() && i + 1 == packets.len(),
                "the marker is on the last packet of the picture's last frame only"
            );
        }
    }
}

#[test]
fn vp8_temporal_layers_carry_tid_and_come_back_with_it() {
    let mode = ScalabilityMode::L1T3;
    let mut packetizer = FramePacketizer::new(
        FrameCodec::Vp8,
        PacketizerConfig::new(0x10, 96)
            .with_mtu(400)
            .with_vp8_ignore_partitions(true),
    );
    packetizer.set_scalability_mode(Some(mode), None).unwrap();
    let (frames, packets) = layered(&mut packetizer, mode, 8, |layer, seed| {
        vp8_frame(layer.key_frame, 900, seed)
    });
    check_markers(&frames, &packets);
    let all: Vec<Packet> = packets.iter().flatten().cloned().collect();
    let mut assembler = FrameAssembler::new(FrameCodec::Vp8, AssemblerConfig::new());
    let received = assemble(&mut assembler, Instant::now(), &all);
    let tids: Vec<u8> = received.iter().map(|f| f.temporal_id).collect();
    // webrtc-svc section 9, L1T3: layers 0, 2, 1, 2.
    assert_eq!(tids, vec![0, 2, 1, 2, 0, 2, 1, 2]);
    for (sent, got) in frames.iter().zip(&received) {
        assert_eq!(got.data, sent.data);
        assert_eq!(got.temporal_id, sent.info.temporal_id());
    }
}

#[test]
fn vp9_l3t3_frames_carry_their_layers_and_one_marker_per_picture() {
    let mode = ScalabilityMode::L3T3;
    let mut packetizer = FramePacketizer::new(
        FrameCodec::Vp9,
        PacketizerConfig::new(0x20, 98).with_mtu(500),
    );
    packetizer
        .set_scalability_mode(Some(mode), Some((1280, 720)))
        .unwrap();
    let (frames, packets) = layered(&mut packetizer, mode, 4, |layer, seed| {
        vp9_frame(300 * (usize::from(layer.spatial_id) + 1), seed)
    });
    assert_eq!(frames.len(), 12);
    check_markers(&frames, &packets);
    let all: Vec<Packet> = packets.iter().flatten().cloned().collect();
    let mut assembler = FrameAssembler::new(FrameCodec::Vp9, AssemblerConfig::new());
    let received = assemble(&mut assembler, Instant::now(), &all);
    assert_eq!(received.len(), 12, "each spatial layer's frame is a frame");
    let layers: Vec<(u8, u8)> = received
        .iter()
        .map(|f| (f.spatial_id, f.temporal_id))
        .collect();
    let expected: Vec<(u8, u8)> = frames
        .iter()
        .map(|f| (f.info.spatial_id(), f.info.temporal_id()))
        .collect();
    assert_eq!(layers, expected);
    // The key picture: its base layer is the key frame; its other layers depend on it.
    assert!(received[0].keyframe);
    assert!(!received[1].keyframe && !received[2].keyframe);
    assert!(received[3..].iter().all(|f| !f.keyframe));
    let ends: Vec<bool> = received.iter().map(|f| f.end_of_picture).collect();
    assert_eq!(ends, [false, false, true].repeat(4));
    for (sent, got) in frames.iter().zip(&received) {
        assert_eq!(got.data, sent.data);
    }
}

#[test]
fn av1_l3t3_frames_carry_the_dependency_descriptor() {
    let mode = ScalabilityMode::L3T3;
    let mut packetizer = FramePacketizer::new(
        FrameCodec::Av1,
        PacketizerConfig::new(0x30, 45)
            .with_mtu(600)
            .with_dependency_descriptor(3, 500),
    );
    packetizer
        .set_scalability_mode(Some(mode), Some((1280, 720)))
        .unwrap();
    let (frames, packets) = layered(&mut packetizer, mode, 4, |layer, seed| {
        av1_unit(
            layer.key_frame,
            Some((layer.temporal_id, layer.spatial_id)),
            400 * (usize::from(layer.spatial_id) + 1),
            seed,
        )
    });
    check_markers(&frames, &packets);
    for p in packets.iter().flatten() {
        assert!(p.header.get_extension(3).is_some(), "every packet has one");
    }
    let all: Vec<Packet> = packets.iter().flatten().cloned().collect();
    let mut assembler = FrameAssembler::new(
        FrameCodec::Av1,
        AssemblerConfig::new().with_dependency_descriptor(3),
    );
    let received = assemble(&mut assembler, Instant::now(), &all);
    assert_eq!(received.len(), 12);
    for (n, (sent, got)) in frames.iter().zip(&received).enumerate() {
        assert_eq!(got.data, sent.data);
        let descriptor = got.dependency_descriptor.as_ref().expect("a descriptor");
        assert_eq!(descriptor.frame_number, 500 + n as u16);
        let layer = sent.info.layer.as_ref().unwrap();
        assert_eq!(
            (descriptor.spatial_id, descriptor.temporal_id),
            (layer.spatial_id, layer.temporal_id)
        );
        assert_eq!(descriptor.fdiffs, layer.fdiffs);
        assert_eq!(
            (got.spatial_id, got.temporal_id),
            (layer.spatial_id, layer.temporal_id)
        );
    }
    // The structure, with the layers' resolutions, on the key picture's first packet.
    let structure = received[0]
        .dependency_descriptor
        .as_ref()
        .and_then(|d| d.attached_structure.as_ref())
        .expect("the structure");
    let sizes: Vec<(u32, u32)> = structure
        .resolutions
        .iter()
        .map(|r| (r.width, r.height))
        .collect();
    assert_eq!(sizes, vec![(320, 180), (640, 360), (1280, 720)]);
    assert_eq!(structure.num_decode_targets, 9);
    assert!(received[1..].iter().all(|f| {
        f.dependency_descriptor
            .as_ref()
            .is_some_and(|d| d.attached_structure.is_none())
    }));
    assert!(received[0].keyframe);
}

#[test]
fn active_decode_targets_are_signalled_from_the_next_packet() {
    let mode = ScalabilityMode::L3T3;
    let mut packetizer = FramePacketizer::new(
        FrameCodec::Av1,
        PacketizerConfig::new(0x31, 45).with_dependency_descriptor(4, 0),
    );
    packetizer.set_scalability_mode(Some(mode), None).unwrap();
    let mut pattern = ScalabilityPattern::new(mode);
    let mut all = vec![];
    for layer in pattern.next_picture(true) {
        let frame = EncodedFrame::new(
            av1_unit(
                layer.key_frame,
                Some((layer.temporal_id, layer.spatial_id)),
                100,
                0,
            ),
            0,
        )
        .with_layer(layer);
        all.extend(packetizer.packetize(&frame).unwrap());
    }
    // Only the base spatial layer from now on: its decode targets are the last three
    // (highest spatial layer first, ScalabilityPattern::decode_target_layers).
    let base_only = 0b1_1100_0000;
    packetizer.set_active_decode_targets(base_only).unwrap();
    let layer = pattern.next_picture(false).remove(0);
    let frame = EncodedFrame::new(
        av1_unit(false, Some((layer.temporal_id, layer.spatial_id)), 100, 1),
        3000,
    )
    .with_layer(layer);
    all.extend(packetizer.packetize(&frame).unwrap());
    let mut assembler = FrameAssembler::new(
        FrameCodec::Av1,
        AssemblerConfig::new().with_dependency_descriptor(4),
    );
    let received = assemble(&mut assembler, Instant::now(), &all);
    assert_eq!(received.len(), 4);
    assert_eq!(
        received[3]
            .dependency_descriptor
            .as_ref()
            .unwrap()
            .active_decode_targets_bitmask,
        Some(base_only)
    );
}

#[test]
fn simulcast_is_one_stream_per_encoding() {
    // Three encodings of one source (RFC 8853): each its own SSRC, sequence numbers and
    // timestamp offset; the application submits each picture to each encoding.
    let sizes = [200usize, 800, 3000];
    let mut packetizers: Vec<FramePacketizer> = (0..3u32)
        .map(|i| {
            FramePacketizer::new(
                FrameCodec::Vp8,
                PacketizerConfig::new(0x100 + i, 96)
                    .with_start(1000 * i as u16, 77_000 * i)
                    .with_mtu(500)
                    .with_vp8_ignore_partitions(true),
            )
        })
        .collect();
    let mut sent: Vec<Vec<EncodedFrame>> = vec![vec![]; 3];
    let mut packets: Vec<Vec<Packet>> = vec![vec![]; 3];
    for picture in 0..5u32 {
        for (i, packetizer) in packetizers.iter_mut().enumerate() {
            let frame = EncodedFrame::new(
                vp8_frame(picture == 0, sizes[i], picture as u8 + i as u8),
                picture * 3000,
            )
            .with_keyframe(picture == 0);
            packets[i].extend(packetizer.packetize(&frame).unwrap());
            sent[i].push(frame);
        }
    }
    for i in 0..3 {
        assert!(packets[i].iter().all(|p| p.header.ssrc == 0x100 + i as u32));
        let mut assembler = FrameAssembler::new(FrameCodec::Vp8, AssemblerConfig::new());
        let received = assemble(&mut assembler, Instant::now(), &packets[i]);
        assert_eq!(received.len(), 5);
        for (s, r) in sent[i].iter().zip(&received) {
            assert_eq!(r.data, s.data);
            assert_eq!(r.ssrc, 0x100 + i as u32);
            assert_eq!(
                r.rtp_timestamp,
                (77_000 * i as u32).wrapping_add(s.timestamp)
            );
        }
    }
}

#[test]
fn modes_a_codec_cannot_carry_and_frames_without_a_layer_are_refused() {
    let mut vp8 = FramePacketizer::new(FrameCodec::Vp8, PacketizerConfig::new(1, 96));
    assert!(
        vp8.set_scalability_mode(Some(ScalabilityMode::L3T3), None)
            .is_err()
    );
    assert_eq!(vp8.scalability_mode(), None);
    let mut opus = FramePacketizer::new(FrameCodec::Opus, PacketizerConfig::new(2, 111));
    assert!(
        opus.set_scalability_mode(Some(ScalabilityMode::L1T2), None)
            .is_err()
    );

    let mut vp9 = FramePacketizer::new(FrameCodec::Vp9, PacketizerConfig::new(3, 98));
    vp9.set_scalability_mode(Some(ScalabilityMode::L2T2), None)
        .unwrap();
    assert!(
        vp9.packetize(&EncodedFrame::new(vp9_frame(100, 0), 0).with_keyframe(true))
            .is_err()
    );
    assert_eq!(vp9.next_sequence_number(), 0, "nothing was sent");

    // The descriptor's writer needs a descriptor id.
    let mut av1 = FramePacketizer::new(FrameCodec::Av1, PacketizerConfig::new(4, 45));
    assert!(av1.set_active_decode_targets(1).is_err());
}
