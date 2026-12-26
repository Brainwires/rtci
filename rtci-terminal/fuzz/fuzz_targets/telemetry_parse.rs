#![no_main]
//! Parser target: MAVLink v2 framing & payload codecs (`MavlinkV2Frame::decode`,
//! `MavlinkMessage::decode_payload`), ROS 2 CDR geometry/sensor codecs (`Twist`, `PoseStamped`,
//! `Imu`, `CompressedImageHeader`), multiplexed `TelemetryPacket` framing, and JSON protocol
//! `Envelope` codecs (`ControlMessage`, `UiMessage`, `InputMessage`).

use libfuzzer_sys::fuzz_target;
use rtci_terminal::{
    CompressedImageHeader, ControlMessage, Imu, InputMessage, MAVLINK_CRC_EXTRA_ATTITUDE,
    MAVLINK_CRC_EXTRA_COMMAND_LONG, MAVLINK_CRC_EXTRA_GLOBAL_POSITION_INT,
    MAVLINK_CRC_EXTRA_HEARTBEAT, MAVLINK_CRC_EXTRA_MANUAL_CONTROL, MAVLINK_MSG_ID_ATTITUDE,
    MAVLINK_MSG_ID_COMMAND_LONG, MAVLINK_MSG_ID_GLOBAL_POSITION_INT, MAVLINK_MSG_ID_HEARTBEAT,
    MAVLINK_MSG_ID_MANUAL_CONTROL, MavlinkMessage, MavlinkV2Frame, PoseStamped, TelemetryPacket,
    Twist, UiMessage, decode_envelope, encode_envelope,
};

const KNOWN_CRC_EXTRAS: &[u8] = &[
    MAVLINK_CRC_EXTRA_HEARTBEAT,
    MAVLINK_CRC_EXTRA_ATTITUDE,
    MAVLINK_CRC_EXTRA_GLOBAL_POSITION_INT,
    MAVLINK_CRC_EXTRA_MANUAL_CONTROL,
    MAVLINK_CRC_EXTRA_COMMAND_LONG,
];

const KNOWN_MSG_IDS: &[u32] = &[
    MAVLINK_MSG_ID_HEARTBEAT,
    MAVLINK_MSG_ID_ATTITUDE,
    MAVLINK_MSG_ID_GLOBAL_POSITION_INT,
    MAVLINK_MSG_ID_MANUAL_CONTROL,
    MAVLINK_MSG_ID_COMMAND_LONG,
];

fuzz_target!(|data: &[u8]| {
    if data.len() > 64 * 1024 {
        return;
    }

    // 1. MAVLink v2 frame decode (known CRC extras + fuzz-selected byte) + round-trip.
    if let Some((&crc_extra, frame_bytes)) = data.split_first() {
        if let Ok((frame, consumed)) = MavlinkV2Frame::decode(frame_bytes, crc_extra) {
            assert!(consumed <= frame_bytes.len());
            if let Ok(reencoded) = frame.encode(crc_extra) {
                let (reparsed, _) = MavlinkV2Frame::decode(&reencoded, crc_extra)
                    .expect("re-encoded MAVLink v2 frame must decode");
                assert_eq!(reparsed, frame);
            }
            let _ = MavlinkMessage::decode_payload(frame.msgid, &frame.payload);
        }
    }
    for &crc_extra in KNOWN_CRC_EXTRAS {
        if let Ok((frame, consumed)) = MavlinkV2Frame::decode(data, crc_extra) {
            assert!(consumed <= data.len());
            let _ = MavlinkMessage::decode_payload(frame.msgid, &frame.payload);
        }
    }
    for &msgid in KNOWN_MSG_IDS {
        let _ = MavlinkMessage::decode_payload(msgid, data);
    }

    // 2. ROS 2 CDR message decoders + re-encoding.
    if let Ok(twist) = Twist::from_cdr_bytes(data) {
        let reencoded = twist.to_cdr_bytes();
        let _ = Twist::from_cdr_bytes(&reencoded);
    }
    if let Ok(pose) = PoseStamped::from_cdr_bytes(data) {
        if let Ok(reencoded) = pose.to_cdr_bytes() {
            let _ = PoseStamped::from_cdr_bytes(&reencoded);
        }
    }
    if let Ok(imu) = Imu::from_cdr_bytes(data) {
        if let Ok(reencoded) = imu.to_cdr_bytes() {
            let _ = Imu::from_cdr_bytes(&reencoded);
        }
    }
    if let Ok(hdr) = CompressedImageHeader::from_cdr_bytes(data) {
        let _ = hdr.to_cdr_bytes();
    }
    if let Ok((hdr, img_data)) = CompressedImageHeader::decode_with_data(data, 64 * 1024) {
        let _ = hdr.encode_with_data(&img_data);
    }

    // 3. TelemetryPacket envelope decode + canonical round-trip.
    if let Ok(pkt) = TelemetryPacket::decode(data) {
        if let Ok(reencoded) = pkt.encode() {
            let reparsed = TelemetryPacket::decode(&reencoded)
                .expect("re-encoded TelemetryPacket must decode");
            assert_eq!(reparsed, pkt);
        }
    }

    // 4. Terminal Fabric JSON Envelope codecs (Control, UI, Input).
    if let Ok(env) = decode_envelope::<ControlMessage>(data) {
        let _ = encode_envelope(&env);
    }
    if let Ok(env) = decode_envelope::<UiMessage>(data) {
        let _ = encode_envelope(&env);
    }
    if let Ok(env) = decode_envelope::<InputMessage>(data) {
        let _ = encode_envelope(&env);
    }
});
