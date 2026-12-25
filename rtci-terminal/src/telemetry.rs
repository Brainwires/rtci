//! Pure-Rust sans-I/O robotics, drone, and Physical AI telemetry framing.
//!
//! Designed for high-rate unreliable PR-SCTP WebRTC DataChannels (`ordered = false`,
//! `max_retransmits = 0`) streaming low-latency sensor and control telemetry alongside
//! WebRTC video with monotonic microsecond capture timestamps and optional WebRTC
//! `abs-capture-time` NTP alignment:
//!
//! * **MAVLink v2** ([`MavlinkV2Frame`]): Magic `0xFD`, 24-bit `msgid`, flags, optional
//!   13-byte signing block, **CRC-16/MCRF4XX** with `CRC_EXTRA` seed, canonical trailing-zero
//!   truncation/extension, and typed payloads for [`Heartbeat`] (`msgid = 0`), [`Attitude`]
//!   (`msgid = 30`), [`GlobalPositionInt`] (`msgid = 33`), [`ManualControl`] (`msgid = 69`),
//!   and [`CommandLong`] (`msgid = 76`).
//! * **ROS 2 CDR** ([`CdrEncoder`] / [`CdrDecoder`]): OMG CDR v1 little-endian encapsulation
//!   (`0x00 0x01 0x00 0x00`) with payload-relative alignment for [`RosTime`], [`RosHeader`],
//!   [`Vector3`], [`Quaternion`], [`Twist`] (`/cmd_vel`), [`PoseStamped`], [`Imu`], and
//!   [`CompressedImageHeader`].
//! * **Telemetry Envelope** ([`TelemetryPacket`]): Compact binary framing carrying sequence
//!   number, monotonic `capture_ts_us`, optional 64-bit `abs_capture_time_ntp`, topic string,
//!   and typed [`TelemetryPayload`].

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Recommended unreliable PR-SCTP DataChannel label for robotics telemetry streams.
pub const TELEMETRY_CHANNEL_LABEL: &str = "rtci-telemetry";

/// Magic bytes identifying a binary [`TelemetryPacket`] envelope.
pub const TELEMETRY_MAGIC: [u8; 4] = *b"RTEL";

/// Current wire version for [`TelemetryPacket`].
pub const TELEMETRY_PROTOCOL_VERSION: u8 = 1;

/// Maximum permitted byte length of a [`TelemetryPacket`] frame (256 KiB).
pub const MAX_TELEMETRY_PACKET_BYTES: usize = 256 * 1024;

/// Maximum permitted byte length of a single CDR string or topic name (4 KiB).
pub const MAX_CDR_STRING_BYTES: usize = 4 * 1024;

/// MAVLink v2 start-of-frame marker (`STX`).
pub const MAVLINK_V2_STX: u8 = 0xFD;

/// MAVLink v2 incompatibility flag indicating a 13-byte signature follows the checksum.
pub const MAVLINK_IFLAG_SIGNED: u8 = 0x01;

/// Fixed byte length of the MAVLink v2 header (`STX` through 3-byte `msgid`).
pub const MAVLINK_V2_HEADER_LEN: usize = 10;

/// Byte length of the MAVLink v2 CRC-16/MCRF4XX checksum trailer.
pub const MAVLINK_V2_CHECKSUM_LEN: usize = 2;

/// Byte length of the optional MAVLink v2 signature trailer.
pub const MAVLINK_V2_SIGNATURE_LEN: usize = 13;

/// Maximum MAVLink v2 payload length in bytes.
pub const MAVLINK_V2_MAX_PAYLOAD_LEN: usize = 255;

/// Maximum 24-bit MAVLink v2 message identifier (`2^24 - 1`).
pub const MAVLINK_V2_MAX_MSGID: u32 = 0x00FF_FFFF;

/// Official MAVLink v2 `HEARTBEAT` message ID.
pub const MAVLINK_MSG_ID_HEARTBEAT: u32 = 0;
/// Official MAVLink v2 `ATTITUDE` message ID.
pub const MAVLINK_MSG_ID_ATTITUDE: u32 = 30;
/// Official MAVLink v2 `GLOBAL_POSITION_INT` message ID.
pub const MAVLINK_MSG_ID_GLOBAL_POSITION_INT: u32 = 33;
/// Official MAVLink v2 `MANUAL_CONTROL` message ID.
pub const MAVLINK_MSG_ID_MANUAL_CONTROL: u32 = 69;
/// Official MAVLink v2 `COMMAND_LONG` message ID.
pub const MAVLINK_MSG_ID_COMMAND_LONG: u32 = 76;

/// Official MAVLink `CRC_EXTRA` seed for `HEARTBEAT` (`msgid = 0`).
pub const MAVLINK_CRC_EXTRA_HEARTBEAT: u8 = 50;
/// Official MAVLink `CRC_EXTRA` seed for `ATTITUDE` (`msgid = 30`).
pub const MAVLINK_CRC_EXTRA_ATTITUDE: u8 = 39;
/// Official MAVLink `CRC_EXTRA` seed for `GLOBAL_POSITION_INT` (`msgid = 33`).
pub const MAVLINK_CRC_EXTRA_GLOBAL_POSITION_INT: u8 = 104;
/// Official MAVLink `CRC_EXTRA` seed for `MANUAL_CONTROL` (`msgid = 69`).
pub const MAVLINK_CRC_EXTRA_MANUAL_CONTROL: u8 = 243;
/// Official MAVLink `CRC_EXTRA` seed for `COMMAND_LONG` (`msgid = 76`).
pub const MAVLINK_CRC_EXTRA_COMMAND_LONG: u8 = 152;

/// OMG DDS-RTPS CDR v1 little-endian encapsulation header (`CDR_LE`).
pub const CDR_LE_HEADER: [u8; 4] = [0x00, 0x01, 0x00, 0x00];

const FLAG_HAS_ABS_CAPTURE_TIME_NTP: u8 = 1 << 0;
const PAYLOAD_KIND_MAVLINK_V2: u8 = 1;
const PAYLOAD_KIND_ROS2_CDR: u8 = 2;
const PAYLOAD_KIND_RAW: u8 = 3;

/// Errors returned by MAVLink v2, ROS 2 CDR, and [`TelemetryPacket`] codecs.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TelemetryError {
    /// Input buffer ended before the required number of bytes could be read.
    #[error(
        "unexpected end of telemetry buffer: needed {needed} bytes, only {available} available"
    )]
    UnexpectedEof {
        /// Minimum bytes required.
        needed: usize,
        /// Bytes remaining in the buffer.
        available: usize,
    },

    /// Wire packet or field exceeded a configured safety bound.
    #[error("telemetry payload too large: {size} bytes exceeds maximum {max} bytes")]
    TooLarge {
        /// Observed or declared length.
        size: usize,
        /// Maximum permitted length.
        max: usize,
    },

    /// MAVLink v2 magic byte was not `0xFD`.
    #[error("invalid MAVLink v2 magic byte 0x{got:02x} (expected 0xfd)")]
    InvalidMavlinkMagic {
        /// First byte encountered.
        got: u8,
    },

    /// MAVLink v2 message ID exceeded 24 bits (`> 0x00FF_FFFF`).
    #[error("MAVLink v2 msgid 0x{msgid:x} exceeds 24-bit maximum 0xffffff")]
    InvalidMavlinkMsgId {
        /// Out-of-range message ID.
        msgid: u32,
    },

    /// MAVLink v2 frame contained an unsupported incompatibility flag bit.
    #[error("unsupported MAVLink v2 incompatibility flags: 0x{flags:02x}")]
    UnsupportedMavlinkIncompatFlags {
        /// Raw `incompat_flags` byte.
        flags: u8,
    },

    /// MAVLink v2 frame CRC-16/MCRF4XX mismatch.
    #[error("MAVLink v2 CRC mismatch: expected 0x{expected:04x}, got 0x{actual:04x}")]
    CrcMismatch {
        /// Recomputed CRC-16/MCRF4XX over header, payload, and `CRC_EXTRA`.
        expected: u16,
        /// Checksum carried on the wire.
        actual: u16,
    },

    /// MAVLink v2 `msgid` is not among the built-in typed messages.
    #[error("unknown MAVLink v2 message id {msgid}")]
    UnknownMavlinkMsgId {
        /// Unrecognized 24-bit message ID.
        msgid: u32,
    },

    /// ROS 2 CDR encapsulation header was not `CDR_LE` (`[0x00, 0x01, 0x00, 0x00]`).
    #[error("unsupported CDR encapsulation header {got:02x?} (expected [00, 01, 00, 00])")]
    InvalidCdrHeader {
        /// Four-byte encapsulation header found on the wire.
        got: [u8; 4],
    },

    /// A CDR string was empty (missing NUL terminator), lacked trailing `0x00`, or contained invalid UTF-8.
    #[error("invalid CDR string: {reason}")]
    InvalidCdrString {
        /// Reason the CDR string failed validation.
        reason: &'static str,
    },

    /// A CDR boolean byte was neither `0` nor `1`.
    #[error("invalid CDR boolean byte 0x{got:02x} (expected 0 or 1)")]
    InvalidCdrBool {
        /// Raw wire byte.
        got: u8,
    },

    /// [`TelemetryPacket`] envelope magic, version, flags, or payload kind was invalid.
    #[error("invalid telemetry envelope: {reason}")]
    InvalidEnvelope {
        /// Diagnostic description.
        reason: &'static str,
    },
}

// =============================================================================
// MAVLink v2 Frame Codec & Typed Messages
// =============================================================================

/// Accumulates a single byte into a running MAVLink **CRC-16/MCRF4XX** (X.25) checksum.
#[inline]
#[must_use]
pub const fn crc16_mcrf4xx_accumulate(byte: u8, crc: u16) -> u16 {
    let mut tmp = byte ^ (crc as u8);
    tmp ^= tmp << 4;
    (crc >> 8) ^ (tmp as u16).wrapping_shl(8) ^ (tmp as u16).wrapping_shl(3) ^ ((tmp as u16) >> 4)
}

/// Computes the MAVLink **CRC-16/MCRF4XX** (X.25, init `0xFFFF`, no final XOR) over `bytes`.
#[must_use]
pub fn crc16_mcrf4xx(bytes: &[u8]) -> u16 {
    let mut crc = 0xFFFFu16;
    for &b in bytes {
        crc = crc16_mcrf4xx_accumulate(b, crc);
    }
    crc
}

/// Returns the official MAVLink `CRC_EXTRA` byte for built-in typed message IDs, or `None`
/// for custom/unsupported IDs.
#[inline]
#[must_use]
pub const fn mavlink_crc_extra(msgid: u32) -> Option<u8> {
    match msgid {
        MAVLINK_MSG_ID_HEARTBEAT => Some(MAVLINK_CRC_EXTRA_HEARTBEAT),
        MAVLINK_MSG_ID_ATTITUDE => Some(MAVLINK_CRC_EXTRA_ATTITUDE),
        MAVLINK_MSG_ID_GLOBAL_POSITION_INT => Some(MAVLINK_CRC_EXTRA_GLOBAL_POSITION_INT),
        MAVLINK_MSG_ID_MANUAL_CONTROL => Some(MAVLINK_CRC_EXTRA_MANUAL_CONTROL),
        MAVLINK_MSG_ID_COMMAND_LONG => Some(MAVLINK_CRC_EXTRA_COMMAND_LONG),
        _ => None,
    }
}

/// Applies canonical MAVLink v2 trailing-zero truncation to `payload` (retaining at least
/// 1 byte when non-empty, per MAVLink v2 serialization rules).
fn truncate_mavlink_v2_zeros(mut payload: Vec<u8>) -> Vec<u8> {
    while payload.len() > 1 && payload.last() == Some(&0) {
        payload.pop();
    }
    payload
}

/// Copies a possibly zero-truncated MAVLink v2 payload into a fixed-size zero-initialized array.
fn zero_extend_payload<const N: usize>(payload: &[u8]) -> [u8; N] {
    let mut out = [0u8; N];
    let copy_len = payload.len().min(N);
    out[..copy_len].copy_from_slice(&payload[..copy_len]);
    out
}

/// MAVLink v2 `HEARTBEAT` (`msgid = 0`, `CRC_EXTRA = 50`, 9-byte wire payload).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Heartbeat {
    /// Autopilot-specific bitfield.
    pub custom_mode: u32,
    /// Vehicle or component type (`MAV_TYPE`).
    pub mav_type: u8,
    /// Autopilot type (`MAV_AUTOPILOT`).
    pub autopilot: u8,
    /// System mode bitfield (`MAV_MODE_FLAG`).
    pub base_mode: u8,
    /// System status flag (`MAV_STATE`).
    pub system_status: u8,
    /// MAVLink protocol version (typically `3`).
    pub mavlink_version: u8,
}

impl Heartbeat {
    /// Full uncompressed wire length in bytes.
    pub const WIRE_LEN: usize = 9;

    /// Encodes this `HEARTBEAT` payload in MAVLink v2 wire order (with zero-truncation).
    #[must_use]
    pub fn encode_payload(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(Self::WIRE_LEN);
        buf.extend_from_slice(&self.custom_mode.to_le_bytes());
        buf.push(self.mav_type);
        buf.push(self.autopilot);
        buf.push(self.base_mode);
        buf.push(self.system_status);
        buf.push(self.mavlink_version);
        truncate_mavlink_v2_zeros(buf)
    }

    /// Decodes a `HEARTBEAT` payload (automatically zero-extending truncated trailing bytes).
    #[must_use]
    pub fn decode_payload(payload: &[u8]) -> Self {
        let raw = zero_extend_payload::<{ Self::WIRE_LEN }>(payload);
        Self {
            custom_mode: u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]),
            mav_type: raw[4],
            autopilot: raw[5],
            base_mode: raw[6],
            system_status: raw[7],
            mavlink_version: raw[8],
        }
    }
}

/// MAVLink v2 `ATTITUDE` (`msgid = 30`, `CRC_EXTRA = 39`, 28-byte wire payload).
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Attitude {
    /// Timestamp in milliseconds since system boot.
    pub time_boot_ms: u32,
    /// Roll angle in radians (`-pi..+pi`).
    pub roll: f32,
    /// Pitch angle in radians (`-pi..+pi`).
    pub pitch: f32,
    /// Yaw angle in radians (`-pi..+pi`).
    pub yaw: f32,
    /// Roll angular speed in rad/s.
    pub rollspeed: f32,
    /// Pitch angular speed in rad/s.
    pub pitchspeed: f32,
    /// Yaw angular speed in rad/s.
    pub yawspeed: f32,
}

impl Attitude {
    /// Full uncompressed wire length in bytes.
    pub const WIRE_LEN: usize = 28;

    /// Encodes this `ATTITUDE` payload in MAVLink v2 wire order (with zero-truncation).
    #[must_use]
    pub fn encode_payload(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(Self::WIRE_LEN);
        buf.extend_from_slice(&self.time_boot_ms.to_le_bytes());
        buf.extend_from_slice(&self.roll.to_le_bytes());
        buf.extend_from_slice(&self.pitch.to_le_bytes());
        buf.extend_from_slice(&self.yaw.to_le_bytes());
        buf.extend_from_slice(&self.rollspeed.to_le_bytes());
        buf.extend_from_slice(&self.pitchspeed.to_le_bytes());
        buf.extend_from_slice(&self.yawspeed.to_le_bytes());
        truncate_mavlink_v2_zeros(buf)
    }

    /// Decodes an `ATTITUDE` payload (automatically zero-extending truncated trailing bytes).
    #[must_use]
    pub fn decode_payload(payload: &[u8]) -> Self {
        let r = zero_extend_payload::<{ Self::WIRE_LEN }>(payload);
        Self {
            time_boot_ms: u32::from_le_bytes([r[0], r[1], r[2], r[3]]),
            roll: f32::from_le_bytes([r[4], r[5], r[6], r[7]]),
            pitch: f32::from_le_bytes([r[8], r[9], r[10], r[11]]),
            yaw: f32::from_le_bytes([r[12], r[13], r[14], r[15]]),
            rollspeed: f32::from_le_bytes([r[16], r[17], r[18], r[19]]),
            pitchspeed: f32::from_le_bytes([r[20], r[21], r[22], r[23]]),
            yawspeed: f32::from_le_bytes([r[24], r[25], r[26], r[27]]),
        }
    }
}

/// MAVLink v2 `GLOBAL_POSITION_INT` (`msgid = 33`, `CRC_EXTRA = 104`, 28-byte wire payload).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct GlobalPositionInt {
    /// Timestamp in milliseconds since system boot.
    pub time_boot_ms: u32,
    /// Latitude in `1e-7` degrees.
    pub lat: i32,
    /// Longitude in `1e-7` degrees.
    pub lon: i32,
    /// Altitude MSL in millimeters.
    pub alt: i32,
    /// Altitude above home/ground in millimeters.
    pub relative_alt: i32,
    /// Ground X velocity (North) in cm/s.
    pub vx: i16,
    /// Ground Y velocity (East) in cm/s.
    pub vy: i16,
    /// Ground Z velocity (Down) in cm/s.
    pub vz: i16,
    /// Vehicle heading (yaw) in centidegrees (`0..35999`, `65535` = unknown).
    pub hdg: u16,
}

impl GlobalPositionInt {
    /// Full uncompressed wire length in bytes.
    pub const WIRE_LEN: usize = 28;

    /// Encodes this `GLOBAL_POSITION_INT` payload in MAVLink v2 wire order (with zero-truncation).
    #[must_use]
    pub fn encode_payload(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(Self::WIRE_LEN);
        buf.extend_from_slice(&self.time_boot_ms.to_le_bytes());
        buf.extend_from_slice(&self.lat.to_le_bytes());
        buf.extend_from_slice(&self.lon.to_le_bytes());
        buf.extend_from_slice(&self.alt.to_le_bytes());
        buf.extend_from_slice(&self.relative_alt.to_le_bytes());
        buf.extend_from_slice(&self.vx.to_le_bytes());
        buf.extend_from_slice(&self.vy.to_le_bytes());
        buf.extend_from_slice(&self.vz.to_le_bytes());
        buf.extend_from_slice(&self.hdg.to_le_bytes());
        truncate_mavlink_v2_zeros(buf)
    }

    /// Decodes a `GLOBAL_POSITION_INT` payload (automatically zero-extending truncated trailing bytes).
    #[must_use]
    pub fn decode_payload(payload: &[u8]) -> Self {
        let r = zero_extend_payload::<{ Self::WIRE_LEN }>(payload);
        Self {
            time_boot_ms: u32::from_le_bytes([r[0], r[1], r[2], r[3]]),
            lat: i32::from_le_bytes([r[4], r[5], r[6], r[7]]),
            lon: i32::from_le_bytes([r[8], r[9], r[10], r[11]]),
            alt: i32::from_le_bytes([r[12], r[13], r[14], r[15]]),
            relative_alt: i32::from_le_bytes([r[16], r[17], r[18], r[19]]),
            vx: i16::from_le_bytes([r[20], r[21]]),
            vy: i16::from_le_bytes([r[22], r[23]]),
            vz: i16::from_le_bytes([r[24], r[25]]),
            hdg: u16::from_le_bytes([r[26], r[27]]),
        }
    }
}

/// MAVLink v2 `MANUAL_CONTROL` (`msgid = 69`, `CRC_EXTRA = 243`, 11-byte base wire payload).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ManualControl {
    /// Pitch / forward-backward axis (`-1000..=1000`, `i16::MAX` = invalid).
    pub x: i16,
    /// Roll / left-right axis (`-1000..=1000`, `i16::MAX` = invalid).
    pub y: i16,
    /// Collective thrust / throttle (`-1000..=1000` or `0..=1000`).
    pub z: i16,
    /// Yaw / rudder axis (`-1000..=1000`, `i16::MAX` = invalid).
    pub r: i16,
    /// Bitfield of up to 16 manual control buttons.
    pub buttons: u16,
    /// Target system ID to be controlled.
    pub target: u8,
}

impl ManualControl {
    /// Base uncompressed wire length in bytes.
    pub const WIRE_LEN: usize = 11;

    /// Encodes this `MANUAL_CONTROL` payload in MAVLink v2 wire order (with zero-truncation).
    #[must_use]
    pub fn encode_payload(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(Self::WIRE_LEN);
        buf.extend_from_slice(&self.x.to_le_bytes());
        buf.extend_from_slice(&self.y.to_le_bytes());
        buf.extend_from_slice(&self.z.to_le_bytes());
        buf.extend_from_slice(&self.r.to_le_bytes());
        buf.extend_from_slice(&self.buttons.to_le_bytes());
        buf.push(self.target);
        truncate_mavlink_v2_zeros(buf)
    }

    /// Decodes a `MANUAL_CONTROL` base payload (automatically zero-extending truncated bytes).
    #[must_use]
    pub fn decode_payload(payload: &[u8]) -> Self {
        let r = zero_extend_payload::<{ Self::WIRE_LEN }>(payload);
        Self {
            x: i16::from_le_bytes([r[0], r[1]]),
            y: i16::from_le_bytes([r[2], r[3]]),
            z: i16::from_le_bytes([r[4], r[5]]),
            r: i16::from_le_bytes([r[6], r[7]]),
            buttons: u16::from_le_bytes([r[8], r[9]]),
            target: r[10],
        }
    }
}

/// MAVLink v2 `COMMAND_LONG` (`msgid = 76`, `CRC_EXTRA = 152`, 33-byte wire payload).
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct CommandLong {
    /// Command parameter 1.
    pub param1: f32,
    /// Command parameter 2.
    pub param2: f32,
    /// Command parameter 3.
    pub param3: f32,
    /// Command parameter 4.
    pub param4: f32,
    /// Command parameter 5.
    pub param5: f32,
    /// Command parameter 6.
    pub param6: f32,
    /// Command parameter 7.
    pub param7: f32,
    /// Command ID (`MAV_CMD`).
    pub command: u16,
    /// System ID which should execute the command.
    pub target_system: u8,
    /// Component ID which should execute the command.
    pub target_component: u8,
    /// `0`: first transmission; `1..=255`: confirmation retransmission counter.
    pub confirmation: u8,
}

impl CommandLong {
    /// Full uncompressed wire length in bytes.
    pub const WIRE_LEN: usize = 33;

    /// Encodes this `COMMAND_LONG` payload in MAVLink v2 wire order (with zero-truncation).
    #[must_use]
    pub fn encode_payload(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(Self::WIRE_LEN);
        buf.extend_from_slice(&self.param1.to_le_bytes());
        buf.extend_from_slice(&self.param2.to_le_bytes());
        buf.extend_from_slice(&self.param3.to_le_bytes());
        buf.extend_from_slice(&self.param4.to_le_bytes());
        buf.extend_from_slice(&self.param5.to_le_bytes());
        buf.extend_from_slice(&self.param6.to_le_bytes());
        buf.extend_from_slice(&self.param7.to_le_bytes());
        buf.extend_from_slice(&self.command.to_le_bytes());
        buf.push(self.target_system);
        buf.push(self.target_component);
        buf.push(self.confirmation);
        truncate_mavlink_v2_zeros(buf)
    }

    /// Decodes a `COMMAND_LONG` payload (automatically zero-extending truncated trailing bytes).
    #[must_use]
    pub fn decode_payload(payload: &[u8]) -> Self {
        let r = zero_extend_payload::<{ Self::WIRE_LEN }>(payload);
        Self {
            param1: f32::from_le_bytes([r[0], r[1], r[2], r[3]]),
            param2: f32::from_le_bytes([r[4], r[5], r[6], r[7]]),
            param3: f32::from_le_bytes([r[8], r[9], r[10], r[11]]),
            param4: f32::from_le_bytes([r[12], r[13], r[14], r[15]]),
            param5: f32::from_le_bytes([r[16], r[17], r[18], r[19]]),
            param6: f32::from_le_bytes([r[20], r[21], r[22], r[23]]),
            param7: f32::from_le_bytes([r[24], r[25], r[26], r[27]]),
            command: u16::from_le_bytes([r[28], r[29]]),
            target_system: r[30],
            target_component: r[31],
            confirmation: r[32],
        }
    }
}

/// Typed MAVLink v2 message payloads supported directly by [`MavlinkV2Frame`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum MavlinkMessage {
    /// `HEARTBEAT` (`msgid = 0`).
    Heartbeat(Heartbeat),
    /// `ATTITUDE` (`msgid = 30`).
    Attitude(Attitude),
    /// `GLOBAL_POSITION_INT` (`msgid = 33`).
    GlobalPositionInt(GlobalPositionInt),
    /// `MANUAL_CONTROL` (`msgid = 69`).
    ManualControl(ManualControl),
    /// `COMMAND_LONG` (`msgid = 76`).
    CommandLong(CommandLong),
}

impl MavlinkMessage {
    /// Returns the 24-bit MAVLink message identifier for this variant.
    #[inline]
    #[must_use]
    pub const fn msgid(&self) -> u32 {
        match self {
            Self::Heartbeat(_) => MAVLINK_MSG_ID_HEARTBEAT,
            Self::Attitude(_) => MAVLINK_MSG_ID_ATTITUDE,
            Self::GlobalPositionInt(_) => MAVLINK_MSG_ID_GLOBAL_POSITION_INT,
            Self::ManualControl(_) => MAVLINK_MSG_ID_MANUAL_CONTROL,
            Self::CommandLong(_) => MAVLINK_MSG_ID_COMMAND_LONG,
        }
    }

    /// Returns the official MAVLink `CRC_EXTRA` byte for this message type.
    #[inline]
    #[must_use]
    pub const fn crc_extra(&self) -> u8 {
        match self {
            Self::Heartbeat(_) => MAVLINK_CRC_EXTRA_HEARTBEAT,
            Self::Attitude(_) => MAVLINK_CRC_EXTRA_ATTITUDE,
            Self::GlobalPositionInt(_) => MAVLINK_CRC_EXTRA_GLOBAL_POSITION_INT,
            Self::ManualControl(_) => MAVLINK_CRC_EXTRA_MANUAL_CONTROL,
            Self::CommandLong(_) => MAVLINK_CRC_EXTRA_COMMAND_LONG,
        }
    }

    /// Serializes this message's payload with MAVLink v2 trailing-zero truncation.
    #[must_use]
    pub fn encode_payload(&self) -> Vec<u8> {
        match self {
            Self::Heartbeat(m) => m.encode_payload(),
            Self::Attitude(m) => m.encode_payload(),
            Self::GlobalPositionInt(m) => m.encode_payload(),
            Self::ManualControl(m) => m.encode_payload(),
            Self::CommandLong(m) => m.encode_payload(),
        }
    }

    /// Decodes a typed message from `(msgid, payload)`.
    pub fn decode_payload(msgid: u32, payload: &[u8]) -> Result<Self, TelemetryError> {
        match msgid {
            MAVLINK_MSG_ID_HEARTBEAT => Ok(Self::Heartbeat(Heartbeat::decode_payload(payload))),
            MAVLINK_MSG_ID_ATTITUDE => Ok(Self::Attitude(Attitude::decode_payload(payload))),
            MAVLINK_MSG_ID_GLOBAL_POSITION_INT => Ok(Self::GlobalPositionInt(
                GlobalPositionInt::decode_payload(payload),
            )),
            MAVLINK_MSG_ID_MANUAL_CONTROL => {
                Ok(Self::ManualControl(ManualControl::decode_payload(payload)))
            }
            MAVLINK_MSG_ID_COMMAND_LONG => {
                Ok(Self::CommandLong(CommandLong::decode_payload(payload)))
            }
            _ => Err(TelemetryError::UnknownMavlinkMsgId { msgid }),
        }
    }
}

/// Wire representation of a MAVLink v2 frame (`STX = 0xFD`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MavlinkV2Frame {
    /// Incompatibility flags (`0x01` = signed frame with 13-byte signature).
    pub incompat_flags: u8,
    /// Compatibility flags.
    pub compat_flags: u8,
    /// Packet sequence number (`0..=255`).
    pub seq: u8,
    /// Sender system ID.
    pub sysid: u8,
    /// Sender component ID.
    pub compid: u8,
    /// 24-bit message identifier (`0..=0x00FF_FFFF`).
    pub msgid: u32,
    /// Payload bytes (`0..=255`).
    pub payload: Vec<u8>,
    /// Optional 13-byte MAVLink v2 signing block (`[link_id, timestamp[6], signature[6]]`).
    pub signature: Option<[u8; MAVLINK_V2_SIGNATURE_LEN]>,
}

impl MavlinkV2Frame {
    /// Constructs an unsigned MAVLink v2 frame after validating `msgid` and `payload.len()`.
    pub fn new(
        seq: u8,
        sysid: u8,
        compid: u8,
        msgid: u32,
        payload: Vec<u8>,
    ) -> Result<Self, TelemetryError> {
        if msgid > MAVLINK_V2_MAX_MSGID {
            return Err(TelemetryError::InvalidMavlinkMsgId { msgid });
        }
        if payload.len() > MAVLINK_V2_MAX_PAYLOAD_LEN {
            return Err(TelemetryError::TooLarge {
                size: payload.len(),
                max: MAVLINK_V2_MAX_PAYLOAD_LEN,
            });
        }
        Ok(Self {
            incompat_flags: 0,
            compat_flags: 0,
            seq,
            sysid,
            compid,
            msgid,
            payload,
            signature: None,
        })
    }

    /// Constructs a MAVLink v2 frame from a typed [`MavlinkMessage`].
    #[must_use]
    pub fn from_message(seq: u8, sysid: u8, compid: u8, msg: &MavlinkMessage) -> Self {
        Self {
            incompat_flags: 0,
            compat_flags: 0,
            seq,
            sysid,
            compid,
            msgid: msg.msgid(),
            payload: msg.encode_payload(),
            signature: None,
        }
    }

    /// Attaches a 13-byte MAVLink v2 signature block and sets [`MAVLINK_IFLAG_SIGNED`].
    #[must_use]
    pub fn with_signature(mut self, signature: [u8; MAVLINK_V2_SIGNATURE_LEN]) -> Self {
        self.incompat_flags |= MAVLINK_IFLAG_SIGNED;
        self.signature = Some(signature);
        self
    }

    /// Encodes the MAVLink v2 frame into wire bytes with CRC-16/MCRF4XX seeded by `crc_extra`.
    pub fn encode(&self, crc_extra: u8) -> Result<Vec<u8>, TelemetryError> {
        if self.msgid > MAVLINK_V2_MAX_MSGID {
            return Err(TelemetryError::InvalidMavlinkMsgId { msgid: self.msgid });
        }
        if self.payload.len() > MAVLINK_V2_MAX_PAYLOAD_LEN {
            return Err(TelemetryError::TooLarge {
                size: self.payload.len(),
                max: MAVLINK_V2_MAX_PAYLOAD_LEN,
            });
        }
        let incompat = if self.signature.is_some() {
            self.incompat_flags | MAVLINK_IFLAG_SIGNED
        } else {
            self.incompat_flags & !MAVLINK_IFLAG_SIGNED
        };
        let sig_len = if self.signature.is_some() {
            MAVLINK_V2_SIGNATURE_LEN
        } else {
            0
        };

        let mut out = Vec::with_capacity(
            MAVLINK_V2_HEADER_LEN + self.payload.len() + MAVLINK_V2_CHECKSUM_LEN + sig_len,
        );
        out.push(MAVLINK_V2_STX);
        out.push(self.payload.len() as u8);
        out.push(incompat);
        out.push(self.compat_flags);
        out.push(self.seq);
        out.push(self.sysid);
        out.push(self.compid);
        out.push((self.msgid & 0xFF) as u8);
        out.push(((self.msgid >> 8) & 0xFF) as u8);
        out.push(((self.msgid >> 16) & 0xFF) as u8);
        out.extend_from_slice(&self.payload);

        let mut crc = crc16_mcrf4xx(&out[1..]);
        crc = crc16_mcrf4xx_accumulate(crc_extra, crc);
        out.extend_from_slice(&crc.to_le_bytes());

        if let Some(sig) = self.signature {
            out.extend_from_slice(&sig);
        }
        Ok(out)
    }

    /// Encodes a frame whose `msgid` is one of the built-in typed messages (looking up
    /// `CRC_EXTRA` automatically).
    pub fn encode_known(&self) -> Result<Vec<u8>, TelemetryError> {
        let crc_extra = mavlink_crc_extra(self.msgid)
            .ok_or(TelemetryError::UnknownMavlinkMsgId { msgid: self.msgid })?;
        self.encode(crc_extra)
    }

    /// Decodes a single MAVLink v2 frame from the start of `buf`, verifying its magic byte,
    /// length, incompatibility flags, and CRC-16/MCRF4XX using `crc_extra`.
    ///
    /// Returns `(frame, bytes_consumed)`.
    pub fn decode(buf: &[u8], crc_extra: u8) -> Result<(Self, usize), TelemetryError> {
        if buf.len() < MAVLINK_V2_HEADER_LEN + MAVLINK_V2_CHECKSUM_LEN {
            return Err(TelemetryError::UnexpectedEof {
                needed: MAVLINK_V2_HEADER_LEN + MAVLINK_V2_CHECKSUM_LEN,
                available: buf.len(),
            });
        }
        if buf[0] != MAVLINK_V2_STX {
            return Err(TelemetryError::InvalidMavlinkMagic { got: buf[0] });
        }

        let payload_len = usize::from(buf[1]);
        let incompat_flags = buf[2];
        if (incompat_flags & !MAVLINK_IFLAG_SIGNED) != 0 {
            return Err(TelemetryError::UnsupportedMavlinkIncompatFlags {
                flags: incompat_flags,
            });
        }
        let compat_flags = buf[3];
        let seq = buf[4];
        let sysid = buf[5];
        let compid = buf[6];
        let msgid = u32::from(buf[7]) | (u32::from(buf[8]) << 8) | (u32::from(buf[9]) << 16);

        let is_signed = (incompat_flags & MAVLINK_IFLAG_SIGNED) != 0;
        let sig_len = if is_signed {
            MAVLINK_V2_SIGNATURE_LEN
        } else {
            0
        };
        let total_len = MAVLINK_V2_HEADER_LEN + payload_len + MAVLINK_V2_CHECKSUM_LEN + sig_len;
        if buf.len() < total_len {
            return Err(TelemetryError::UnexpectedEof {
                needed: total_len,
                available: buf.len(),
            });
        }

        let crc_offset = MAVLINK_V2_HEADER_LEN + payload_len;
        let wire_crc = u16::from_le_bytes([buf[crc_offset], buf[crc_offset + 1]]);
        let mut expected_crc = crc16_mcrf4xx(&buf[1..crc_offset]);
        expected_crc = crc16_mcrf4xx_accumulate(crc_extra, expected_crc);
        if wire_crc != expected_crc {
            return Err(TelemetryError::CrcMismatch {
                expected: expected_crc,
                actual: wire_crc,
            });
        }

        let payload = buf[MAVLINK_V2_HEADER_LEN..crc_offset].to_vec();
        let signature = if is_signed {
            let mut sig = [0u8; MAVLINK_V2_SIGNATURE_LEN];
            sig.copy_from_slice(&buf[crc_offset + MAVLINK_V2_CHECKSUM_LEN..total_len]);
            Some(sig)
        } else {
            None
        };

        Ok((
            Self {
                incompat_flags,
                compat_flags,
                seq,
                sysid,
                compid,
                msgid,
                payload,
                signature,
            },
            total_len,
        ))
    }

    /// Decodes a MAVLink v2 frame whose `msgid` is one of the built-in typed messages
    /// (peeking `msgid` from bytes `7..10` to look up `CRC_EXTRA`).
    pub fn decode_known(buf: &[u8]) -> Result<(Self, usize), TelemetryError> {
        if buf.len() < MAVLINK_V2_HEADER_LEN + MAVLINK_V2_CHECKSUM_LEN {
            return Err(TelemetryError::UnexpectedEof {
                needed: MAVLINK_V2_HEADER_LEN + MAVLINK_V2_CHECKSUM_LEN,
                available: buf.len(),
            });
        }
        if buf[0] != MAVLINK_V2_STX {
            return Err(TelemetryError::InvalidMavlinkMagic { got: buf[0] });
        }
        let msgid = u32::from(buf[7]) | (u32::from(buf[8]) << 8) | (u32::from(buf[9]) << 16);
        let crc_extra =
            mavlink_crc_extra(msgid).ok_or(TelemetryError::UnknownMavlinkMsgId { msgid })?;
        Self::decode(buf, crc_extra)
    }

    /// Decodes this frame's payload into a typed [`MavlinkMessage`].
    pub fn decode_message(&self) -> Result<MavlinkMessage, TelemetryError> {
        MavlinkMessage::decode_payload(self.msgid, &self.payload)
    }
}

// =============================================================================
// ROS 2 CDR (Common Data Representation, Little-Endian) Codec & Standard Messages
// =============================================================================

/// Alignment-correct OMG CDR v1 little-endian (`0x00 0x01 0x00 0x00`) encoder for ROS 2.
///
/// Alignment padding is computed relative to the start of the serialized payload (offset 4,
/// immediately after the 4-byte encapsulation header), matching `rmw_fastrtps` and
/// `rmw_cyclonedds`.
#[derive(Debug, Clone)]
pub struct CdrEncoder {
    buf: Vec<u8>,
}

impl Default for CdrEncoder {
    fn default() -> Self {
        Self::new()
    }
}

impl CdrEncoder {
    /// Creates a new [`CdrEncoder`] initialized with the 4-byte `CDR_LE` header.
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(64)
    }

    /// Creates a new [`CdrEncoder`] pre-allocated for `payload_capacity` payload bytes.
    #[must_use]
    pub fn with_capacity(payload_capacity: usize) -> Self {
        let mut buf = Vec::with_capacity(CDR_LE_HEADER.len().saturating_add(payload_capacity));
        buf.extend_from_slice(&CDR_LE_HEADER);
        Self { buf }
    }

    /// Returns the current serialized byte offset relative to the start of the CDR payload.
    #[inline]
    #[must_use]
    pub fn payload_offset(&self) -> usize {
        self.buf.len() - CDR_LE_HEADER.len()
    }

    /// Appends zero-padding bytes so [`Self::payload_offset`] is a multiple of `alignment`.
    #[inline]
    pub fn align(&mut self, alignment: usize) {
        if alignment <= 1 {
            return;
        }
        let rem = self.payload_offset() % alignment;
        if rem != 0 {
            let pad = alignment - rem;
            self.buf.resize(self.buf.len() + pad, 0);
        }
    }

    /// Writes a `u8` (1-byte aligned).
    #[inline]
    pub fn write_u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    /// Writes an `i8` (1-byte aligned).
    #[inline]
    pub fn write_i8(&mut self, v: i8) {
        self.buf.push(v as u8);
    }

    /// Writes a `bool` as `0u8` or `1u8` (1-byte aligned).
    #[inline]
    pub fn write_bool(&mut self, v: bool) {
        self.buf.push(u8::from(v));
    }

    /// Writes a little-endian `u16` (2-byte aligned).
    #[inline]
    pub fn write_u16(&mut self, v: u16) {
        self.align(2);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// Writes a little-endian `i16` (2-byte aligned).
    #[inline]
    pub fn write_i16(&mut self, v: i16) {
        self.align(2);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// Writes a little-endian `u32` (4-byte aligned).
    #[inline]
    pub fn write_u32(&mut self, v: u32) {
        self.align(4);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// Writes a little-endian `i32` (4-byte aligned).
    #[inline]
    pub fn write_i32(&mut self, v: i32) {
        self.align(4);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// Writes a little-endian `u64` (8-byte aligned).
    #[inline]
    pub fn write_u64(&mut self, v: u64) {
        self.align(8);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// Writes a little-endian `i64` (8-byte aligned).
    #[inline]
    pub fn write_i64(&mut self, v: i64) {
        self.align(8);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// Writes a little-endian `f32` (4-byte aligned).
    #[inline]
    pub fn write_f32(&mut self, v: f32) {
        self.align(4);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// Writes a little-endian `f64` (8-byte aligned).
    #[inline]
    pub fn write_f64(&mut self, v: f64) {
        self.align(8);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// Writes a fixed-size `[f64; N]` array (8-byte aligned).
    pub fn write_f64_array<const N: usize>(&mut self, values: &[f64; N]) {
        for &v in values {
            self.write_f64(v);
        }
    }

    /// Writes a ROS 2 CDR NUL-terminated string (`u32` length including trailing `0x00`).
    pub fn write_string(&mut self, s: &str) -> Result<(), TelemetryError> {
        if s.len() > MAX_CDR_STRING_BYTES {
            return Err(TelemetryError::TooLarge {
                size: s.len(),
                max: MAX_CDR_STRING_BYTES,
            });
        }
        let len_with_nul = (s.len() + 1) as u32;
        self.write_u32(len_with_nul);
        self.buf.extend_from_slice(s.as_bytes());
        self.buf.push(0);
        Ok(())
    }

    /// Writes a CDR byte sequence (`u32` element count followed by raw bytes).
    pub fn write_bytes(&mut self, data: &[u8]) -> Result<(), TelemetryError> {
        let len = u32::try_from(data.len()).map_err(|_| TelemetryError::TooLarge {
            size: data.len(),
            max: u32::MAX as usize,
        })?;
        self.write_u32(len);
        self.buf.extend_from_slice(data);
        Ok(())
    }

    /// Borrows the accumulated CDR wire bytes (including the 4-byte `CDR_LE` header).
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf
    }

    /// Consumes the encoder and returns the complete CDR wire byte vector.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }
}

/// Alignment-correct OMG CDR v1 little-endian (`0x00 0x01 0x00 0x00`) decoder for ROS 2.
#[derive(Debug, Clone)]
pub struct CdrDecoder<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> CdrDecoder<'a> {
    /// Creates a [`CdrDecoder`] after validating the 4-byte `CDR_LE` encapsulation header.
    pub fn new(buf: &'a [u8]) -> Result<Self, TelemetryError> {
        if buf.len() < CDR_LE_HEADER.len() {
            return Err(TelemetryError::UnexpectedEof {
                needed: CDR_LE_HEADER.len(),
                available: buf.len(),
            });
        }
        let header = [buf[0], buf[1], buf[2], buf[3]];
        if header != CDR_LE_HEADER {
            return Err(TelemetryError::InvalidCdrHeader { got: header });
        }
        Ok(Self {
            buf,
            pos: CDR_LE_HEADER.len(),
        })
    }

    /// Returns the current read offset relative to the start of the CDR payload.
    #[inline]
    #[must_use]
    pub const fn payload_offset(&self) -> usize {
        self.pos - CDR_LE_HEADER.len()
    }

    /// Returns the number of unread bytes remaining in the buffer.
    #[inline]
    #[must_use]
    pub const fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    /// Advances past alignment padding so [`Self::payload_offset`] is a multiple of `alignment`.
    #[inline]
    pub fn align(&mut self, alignment: usize) -> Result<(), TelemetryError> {
        if alignment <= 1 {
            return Ok(());
        }
        let rem = self.payload_offset() % alignment;
        if rem != 0 {
            let pad = alignment - rem;
            if self.remaining() < pad {
                return Err(TelemetryError::UnexpectedEof {
                    needed: pad,
                    available: self.remaining(),
                });
            }
            self.pos += pad;
        }
        Ok(())
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], TelemetryError> {
        if self.remaining() < n {
            return Err(TelemetryError::UnexpectedEof {
                needed: n,
                available: self.remaining(),
            });
        }
        let slice = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(slice)
    }

    /// Reads a `u8` (1-byte aligned).
    pub fn read_u8(&mut self) -> Result<u8, TelemetryError> {
        Ok(self.take(1)?[0])
    }

    /// Reads an `i8` (1-byte aligned).
    pub fn read_i8(&mut self) -> Result<i8, TelemetryError> {
        Ok(self.take(1)?[0] as i8)
    }

    /// Reads a `bool` (`0` or `1`, 1-byte aligned).
    pub fn read_bool(&mut self) -> Result<bool, TelemetryError> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            got => Err(TelemetryError::InvalidCdrBool { got }),
        }
    }

    /// Reads a little-endian `u16` (2-byte aligned).
    pub fn read_u16(&mut self) -> Result<u16, TelemetryError> {
        self.align(2)?;
        let s = self.take(2)?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    }

    /// Reads a little-endian `i16` (2-byte aligned).
    pub fn read_i16(&mut self) -> Result<i16, TelemetryError> {
        self.align(2)?;
        let s = self.take(2)?;
        Ok(i16::from_le_bytes([s[0], s[1]]))
    }

    /// Reads a little-endian `u32` (4-byte aligned).
    pub fn read_u32(&mut self) -> Result<u32, TelemetryError> {
        self.align(4)?;
        let s = self.take(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    /// Reads a little-endian `i32` (4-byte aligned).
    pub fn read_i32(&mut self) -> Result<i32, TelemetryError> {
        self.align(4)?;
        let s = self.take(4)?;
        Ok(i32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    /// Reads a little-endian `u64` (8-byte aligned).
    pub fn read_u64(&mut self) -> Result<u64, TelemetryError> {
        self.align(8)?;
        let s = self.take(8)?;
        Ok(u64::from_le_bytes([
            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
        ]))
    }

    /// Reads a little-endian `i64` (8-byte aligned).
    pub fn read_i64(&mut self) -> Result<i64, TelemetryError> {
        self.align(8)?;
        let s = self.take(8)?;
        Ok(i64::from_le_bytes([
            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
        ]))
    }

    /// Reads a little-endian `f32` (4-byte aligned).
    pub fn read_f32(&mut self) -> Result<f32, TelemetryError> {
        self.align(4)?;
        let s = self.take(4)?;
        Ok(f32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    /// Reads a little-endian `f64` (8-byte aligned).
    pub fn read_f64(&mut self) -> Result<f64, TelemetryError> {
        self.align(8)?;
        let s = self.take(8)?;
        Ok(f64::from_le_bytes([
            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
        ]))
    }

    /// Reads a fixed-size `[f64; N]` array (8-byte aligned).
    pub fn read_f64_array<const N: usize>(&mut self) -> Result<[f64; N], TelemetryError> {
        let mut out = [0.0f64; N];
        for slot in &mut out {
            *slot = self.read_f64()?;
        }
        Ok(out)
    }

    /// Reads a ROS 2 CDR NUL-terminated UTF-8 string.
    pub fn read_string(&mut self) -> Result<String, TelemetryError> {
        let len_with_nul = self.read_u32()? as usize;
        if len_with_nul == 0 {
            return Err(TelemetryError::InvalidCdrString {
                reason: "CDR string length must include trailing NUL terminator (>= 1)",
            });
        }
        if len_with_nul > MAX_CDR_STRING_BYTES + 1 {
            return Err(TelemetryError::TooLarge {
                size: len_with_nul,
                max: MAX_CDR_STRING_BYTES + 1,
            });
        }
        let raw = self.take(len_with_nul)?;
        if raw.last() != Some(&0) {
            return Err(TelemetryError::InvalidCdrString {
                reason: "CDR string missing trailing NUL terminator",
            });
        }
        let s = std::str::from_utf8(&raw[..len_with_nul - 1]).map_err(|_| {
            TelemetryError::InvalidCdrString {
                reason: "CDR string contains invalid UTF-8",
            }
        })?;
        Ok(s.to_owned())
    }

    /// Reads a CDR byte sequence (`u32` count followed by bytes), capped at `max_len`.
    pub fn read_bytes(&mut self, max_len: usize) -> Result<Vec<u8>, TelemetryError> {
        let len = self.read_u32()? as usize;
        if len > max_len {
            return Err(TelemetryError::TooLarge {
                size: len,
                max: max_len,
            });
        }
        Ok(self.take(len)?.to_vec())
    }
}

/// ROS 2 `builtin_interfaces/msg/Time`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RosTime {
    /// Whole seconds component.
    pub sec: i32,
    /// Nanoseconds component (`0..1_000_000_000`).
    pub nanosec: u32,
}

impl RosTime {
    /// Encodes `RosTime` into an existing [`CdrEncoder`].
    pub fn encode_cdr(&self, enc: &mut CdrEncoder) {
        enc.write_i32(self.sec);
        enc.write_u32(self.nanosec);
    }

    /// Decodes `RosTime` from a [`CdrDecoder`].
    pub fn decode_cdr(dec: &mut CdrDecoder<'_>) -> Result<Self, TelemetryError> {
        Ok(Self {
            sec: dec.read_i32()?,
            nanosec: dec.read_u32()?,
        })
    }
}

/// ROS 2 `std_msgs/msg/Header`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RosHeader {
    /// Capture timestamp.
    pub stamp: RosTime,
    /// Coordinate frame identifier (e.g. `"base_link"`, `"imu_link"`, `"camera_optical_frame"`).
    pub frame_id: String,
}

impl RosHeader {
    /// Encodes `RosHeader` into an existing [`CdrEncoder`].
    pub fn encode_cdr(&self, enc: &mut CdrEncoder) -> Result<(), TelemetryError> {
        self.stamp.encode_cdr(enc);
        enc.write_string(&self.frame_id)
    }

    /// Decodes `RosHeader` from a [`CdrDecoder`].
    pub fn decode_cdr(dec: &mut CdrDecoder<'_>) -> Result<Self, TelemetryError> {
        let stamp = RosTime::decode_cdr(dec)?;
        let frame_id = dec.read_string()?;
        Ok(Self { stamp, frame_id })
    }
}

/// ROS 2 `geometry_msgs/msg/Vector3` (and wire-identical `geometry_msgs/msg/Point`).
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Vector3 {
    /// X axis value.
    pub x: f64,
    /// Y axis value.
    pub y: f64,
    /// Z axis value.
    pub z: f64,
}

impl Vector3 {
    /// Encodes `Vector3` into an existing [`CdrEncoder`].
    pub fn encode_cdr(&self, enc: &mut CdrEncoder) {
        enc.write_f64(self.x);
        enc.write_f64(self.y);
        enc.write_f64(self.z);
    }

    /// Decodes `Vector3` from a [`CdrDecoder`].
    pub fn decode_cdr(dec: &mut CdrDecoder<'_>) -> Result<Self, TelemetryError> {
        Ok(Self {
            x: dec.read_f64()?,
            y: dec.read_f64()?,
            z: dec.read_f64()?,
        })
    }
}

/// ROS 2 `geometry_msgs/msg/Quaternion`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Quaternion {
    /// X imaginary component.
    pub x: f64,
    /// Y imaginary component.
    pub y: f64,
    /// Z imaginary component.
    pub z: f64,
    /// W scalar component.
    pub w: f64,
}

impl Default for Quaternion {
    fn default() -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            w: 1.0,
        }
    }
}

impl Quaternion {
    /// Encodes `Quaternion` into an existing [`CdrEncoder`].
    pub fn encode_cdr(&self, enc: &mut CdrEncoder) {
        enc.write_f64(self.x);
        enc.write_f64(self.y);
        enc.write_f64(self.z);
        enc.write_f64(self.w);
    }

    /// Decodes `Quaternion` from a [`CdrDecoder`].
    pub fn decode_cdr(dec: &mut CdrDecoder<'_>) -> Result<Self, TelemetryError> {
        Ok(Self {
            x: dec.read_f64()?,
            y: dec.read_f64()?,
            z: dec.read_f64()?,
            w: dec.read_f64()?,
        })
    }
}

/// ROS 2 `geometry_msgs/msg/Twist` (standard `/cmd_vel` velocity command).
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Twist {
    /// Linear velocity in m/s (`x`, `y`, `z`).
    pub linear: Vector3,
    /// Angular velocity in rad/s (`x`, `y`, `z`).
    pub angular: Vector3,
}

impl Twist {
    /// Encodes `Twist` into an existing [`CdrEncoder`].
    pub fn encode_cdr(&self, enc: &mut CdrEncoder) {
        self.linear.encode_cdr(enc);
        self.angular.encode_cdr(enc);
    }

    /// Decodes `Twist` from a [`CdrDecoder`].
    pub fn decode_cdr(dec: &mut CdrDecoder<'_>) -> Result<Self, TelemetryError> {
        let linear = Vector3::decode_cdr(dec)?;
        let angular = Vector3::decode_cdr(dec)?;
        Ok(Self { linear, angular })
    }

    /// Serializes `Twist` as a complete standalone `CDR_LE` byte buffer.
    #[must_use]
    pub fn to_cdr_bytes(&self) -> Vec<u8> {
        let mut enc = CdrEncoder::with_capacity(48);
        self.encode_cdr(&mut enc);
        enc.into_bytes()
    }

    /// Deserializes `Twist` from a standalone `CDR_LE` byte buffer.
    pub fn from_cdr_bytes(bytes: &[u8]) -> Result<Self, TelemetryError> {
        let mut dec = CdrDecoder::new(bytes)?;
        Self::decode_cdr(&mut dec)
    }
}

/// ROS 2 `geometry_msgs/msg/PoseStamped` (wire-compatible `Header` + `Point` + `Quaternion`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct PoseStamped {
    /// Timestamp and coordinate frame.
    pub header: RosHeader,
    /// 3D Cartesian position in meters.
    pub position: Vector3,
    /// 3D orientation quaternion.
    pub orientation: Quaternion,
}

impl PoseStamped {
    /// Encodes `PoseStamped` into an existing [`CdrEncoder`].
    pub fn encode_cdr(&self, enc: &mut CdrEncoder) -> Result<(), TelemetryError> {
        self.header.encode_cdr(enc)?;
        self.position.encode_cdr(enc);
        self.orientation.encode_cdr(enc);
        Ok(())
    }

    /// Decodes `PoseStamped` from a [`CdrDecoder`].
    pub fn decode_cdr(dec: &mut CdrDecoder<'_>) -> Result<Self, TelemetryError> {
        let header = RosHeader::decode_cdr(dec)?;
        let position = Vector3::decode_cdr(dec)?;
        let orientation = Quaternion::decode_cdr(dec)?;
        Ok(Self {
            header,
            position,
            orientation,
        })
    }

    /// Serializes `PoseStamped` as a complete standalone `CDR_LE` byte buffer.
    pub fn to_cdr_bytes(&self) -> Result<Vec<u8>, TelemetryError> {
        let mut enc = CdrEncoder::with_capacity(96);
        self.encode_cdr(&mut enc)?;
        Ok(enc.into_bytes())
    }

    /// Deserializes `PoseStamped` from a standalone `CDR_LE` byte buffer.
    pub fn from_cdr_bytes(bytes: &[u8]) -> Result<Self, TelemetryError> {
        let mut dec = CdrDecoder::new(bytes)?;
        Self::decode_cdr(&mut dec)
    }
}

/// ROS 2 `sensor_msgs/msg/Imu`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Imu {
    /// Timestamp and IMU coordinate frame.
    pub header: RosHeader,
    /// Estimated orientation quaternion.
    pub orientation: Quaternion,
    /// Row-major 3x3 covariance matrix for orientation (about x, y, z axes).
    pub orientation_covariance: [f64; 9],
    /// Angular velocity in rad/s.
    pub angular_velocity: Vector3,
    /// Row-major 3x3 covariance matrix for angular velocity.
    pub angular_velocity_covariance: [f64; 9],
    /// Linear acceleration in m/s^2.
    pub linear_acceleration: Vector3,
    /// Row-major 3x3 covariance matrix for linear acceleration.
    pub linear_acceleration_covariance: [f64; 9],
}

impl Imu {
    /// Encodes `Imu` into an existing [`CdrEncoder`].
    pub fn encode_cdr(&self, enc: &mut CdrEncoder) -> Result<(), TelemetryError> {
        self.header.encode_cdr(enc)?;
        self.orientation.encode_cdr(enc);
        enc.write_f64_array(&self.orientation_covariance);
        self.angular_velocity.encode_cdr(enc);
        enc.write_f64_array(&self.angular_velocity_covariance);
        self.linear_acceleration.encode_cdr(enc);
        enc.write_f64_array(&self.linear_acceleration_covariance);
        Ok(())
    }

    /// Decodes `Imu` from a [`CdrDecoder`].
    pub fn decode_cdr(dec: &mut CdrDecoder<'_>) -> Result<Self, TelemetryError> {
        let header = RosHeader::decode_cdr(dec)?;
        let orientation = Quaternion::decode_cdr(dec)?;
        let orientation_covariance = dec.read_f64_array::<9>()?;
        let angular_velocity = Vector3::decode_cdr(dec)?;
        let angular_velocity_covariance = dec.read_f64_array::<9>()?;
        let linear_acceleration = Vector3::decode_cdr(dec)?;
        let linear_acceleration_covariance = dec.read_f64_array::<9>()?;
        Ok(Self {
            header,
            orientation,
            orientation_covariance,
            angular_velocity,
            angular_velocity_covariance,
            linear_acceleration,
            linear_acceleration_covariance,
        })
    }

    /// Serializes `Imu` as a complete standalone `CDR_LE` byte buffer.
    pub fn to_cdr_bytes(&self) -> Result<Vec<u8>, TelemetryError> {
        let mut enc = CdrEncoder::with_capacity(320);
        self.encode_cdr(&mut enc)?;
        Ok(enc.into_bytes())
    }

    /// Deserializes `Imu` from a standalone `CDR_LE` byte buffer.
    pub fn from_cdr_bytes(bytes: &[u8]) -> Result<Self, TelemetryError> {
        let mut dec = CdrDecoder::new(bytes)?;
        Self::decode_cdr(&mut dec)
    }
}

/// ROS 2 `sensor_msgs/msg/CompressedImage` header (`header` + `format` + `data` length prefix).
///
/// Serializes identically to the prefix of `sensor_msgs/msg/CompressedImage` up to and
/// including the `uint8[] data` CDR length field so zero-copy video/image pipelines can
/// parse metadata without copying the compressed frame bytes.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CompressedImageHeader {
    /// Capture timestamp and camera optical frame ID.
    pub header: RosHeader,
    /// Compression format descriptor (e.g. `"jpeg"`, `"png"`, `"h264"`).
    pub format: String,
    /// Declared compressed payload byte length (`uint8[] data` CDR sequence length).
    pub data_len: u32,
}

impl CompressedImageHeader {
    /// Encodes `CompressedImageHeader` into an existing [`CdrEncoder`].
    pub fn encode_cdr(&self, enc: &mut CdrEncoder) -> Result<(), TelemetryError> {
        self.header.encode_cdr(enc)?;
        enc.write_string(&self.format)?;
        enc.write_u32(self.data_len);
        Ok(())
    }

    /// Decodes `CompressedImageHeader` from a [`CdrDecoder`].
    pub fn decode_cdr(dec: &mut CdrDecoder<'_>) -> Result<Self, TelemetryError> {
        let header = RosHeader::decode_cdr(dec)?;
        let format = dec.read_string()?;
        let data_len = dec.read_u32()?;
        Ok(Self {
            header,
            format,
            data_len,
        })
    }

    /// Serializes `CompressedImageHeader` as a standalone `CDR_LE` byte buffer.
    pub fn to_cdr_bytes(&self) -> Result<Vec<u8>, TelemetryError> {
        let mut enc = CdrEncoder::with_capacity(64);
        self.encode_cdr(&mut enc)?;
        Ok(enc.into_bytes())
    }

    /// Deserializes `CompressedImageHeader` from a `CDR_LE` byte buffer (ignoring any trailing
    /// compressed image bytes).
    pub fn from_cdr_bytes(bytes: &[u8]) -> Result<Self, TelemetryError> {
        let mut dec = CdrDecoder::new(bytes)?;
        Self::decode_cdr(&mut dec)
    }

    /// Encodes a complete ROS 2 `sensor_msgs/msg/CompressedImage` (`header` + `format` + `data`).
    pub fn encode_with_data(&self, data: &[u8]) -> Result<Vec<u8>, TelemetryError> {
        let mut enc = CdrEncoder::with_capacity(64 + data.len());
        self.header.encode_cdr(&mut enc)?;
        enc.write_string(&self.format)?;
        enc.write_bytes(data)?;
        Ok(enc.into_bytes())
    }

    /// Decodes a complete ROS 2 `sensor_msgs/msg/CompressedImage`, returning `(header, data)`.
    pub fn decode_with_data(
        bytes: &[u8],
        max_data_len: usize,
    ) -> Result<(Self, Vec<u8>), TelemetryError> {
        let mut dec = CdrDecoder::new(bytes)?;
        let header = RosHeader::decode_cdr(&mut dec)?;
        let format = dec.read_string()?;
        let data = dec.read_bytes(max_data_len)?;
        let meta = Self {
            header,
            format,
            data_len: data.len() as u32,
        };
        Ok((meta, data))
    }
}

// =============================================================================
// High-Rate PR-SCTP Telemetry Envelope
// =============================================================================

/// Framed payload carried inside a [`TelemetryPacket`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum TelemetryPayload {
    /// Complete wire-encoded MAVLink v2 frame (starting with `0xFD`).
    MavlinkV2(Vec<u8>),
    /// Complete wire-encoded ROS 2 `CDR_LE` message (starting with `[0x00, 0x01, 0x00, 0x00]`).
    Ros2Cdr(Vec<u8>),
    /// Application-defined raw binary telemetry payload.
    Raw(Vec<u8>),
}

/// Low-overhead binary telemetry envelope for unreliable PR-SCTP DataChannels with
/// monotonic microsecond capture timestamps and optional WebRTC `abs-capture-time` NTP sync.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelemetryPacket {
    /// Monotonic packet sequence number (wraps naturally at `u32::MAX`).
    pub seq: u32,
    /// Monotonic capture timestamp in microseconds from the robot/drone's local clock.
    pub capture_ts_us: u64,
    /// Optional 64-bit UQ32.32 NTP timestamp matching the WebRTC `abs-capture-time` RTP
    /// header extension for sub-millisecond sensor-to-video alignment.
    pub abs_capture_time_ntp: Option<u64>,
    /// Logical topic name (e.g. `"/cmd_vel"`, `"/imu/data"`, `"/mavlink/attitude"`).
    pub topic: String,
    /// Encoded telemetry payload.
    pub payload: TelemetryPayload,
}

impl TelemetryPacket {
    /// Creates a [`TelemetryPacket`] carrying a wire-encoded MAVLink v2 frame.
    #[must_use]
    pub fn mavlink(
        seq: u32,
        capture_ts_us: u64,
        topic: impl Into<String>,
        mavlink_bytes: Vec<u8>,
    ) -> Self {
        Self {
            seq,
            capture_ts_us,
            abs_capture_time_ntp: None,
            topic: topic.into(),
            payload: TelemetryPayload::MavlinkV2(mavlink_bytes),
        }
    }

    /// Creates a [`TelemetryPacket`] carrying a wire-encoded ROS 2 `CDR_LE` payload.
    #[must_use]
    pub fn ros2_cdr(
        seq: u32,
        capture_ts_us: u64,
        topic: impl Into<String>,
        cdr_bytes: Vec<u8>,
    ) -> Self {
        Self {
            seq,
            capture_ts_us,
            abs_capture_time_ntp: None,
            topic: topic.into(),
            payload: TelemetryPayload::Ros2Cdr(cdr_bytes),
        }
    }

    /// Attaches an optional 64-bit UQ32.32 NTP `abs-capture-time` timestamp.
    #[must_use]
    pub const fn with_abs_capture_time_ntp(mut self, ntp: u64) -> Self {
        self.abs_capture_time_ntp = Some(ntp);
        self
    }

    /// Encodes this envelope into compact binary wire bytes.
    ///
    /// Wire layout (all integers little-endian):
    /// - `[0..4]`: `TELEMETRY_MAGIC` (`b"RTEL"`)
    /// - `[4]`: `TELEMETRY_PROTOCOL_VERSION` (`1`)
    /// - `[5]`: `flags` (`bit 0`: `abs_capture_time_ntp` present)
    /// - `[6]`: `payload_kind` (`1 = MavlinkV2`, `2 = Ros2Cdr`, `3 = Raw`)
    /// - `[7]`: reserved (`0`)
    /// - `[8..12]`: `seq: u32`
    /// - `[12..20]`: `capture_ts_us: u64`
    /// - `[optional 8 bytes]`: `abs_capture_time_ntp: u64` (if `flags & 1 != 0`)
    /// - `[2 bytes]`: `topic_len: u16`, followed by `topic` UTF-8 bytes
    /// - `[4 bytes]`: `payload_len: u32`, followed by `payload` bytes
    pub fn encode(&self) -> Result<Vec<u8>, TelemetryError> {
        if self.topic.len() > MAX_CDR_STRING_BYTES {
            return Err(TelemetryError::TooLarge {
                size: self.topic.len(),
                max: MAX_CDR_STRING_BYTES,
            });
        }
        let (kind, body): (u8, &[u8]) = match &self.payload {
            TelemetryPayload::MavlinkV2(b) => (PAYLOAD_KIND_MAVLINK_V2, b),
            TelemetryPayload::Ros2Cdr(b) => (PAYLOAD_KIND_ROS2_CDR, b),
            TelemetryPayload::Raw(b) => (PAYLOAD_KIND_RAW, b),
        };
        let opt_ntp_len = if self.abs_capture_time_ntp.is_some() {
            8
        } else {
            0
        };
        let total_len = 20 + opt_ntp_len + 2 + self.topic.len() + 4 + body.len();
        if total_len > MAX_TELEMETRY_PACKET_BYTES {
            return Err(TelemetryError::TooLarge {
                size: total_len,
                max: MAX_TELEMETRY_PACKET_BYTES,
            });
        }

        let mut flags = 0u8;
        if self.abs_capture_time_ntp.is_some() {
            flags |= FLAG_HAS_ABS_CAPTURE_TIME_NTP;
        }

        let mut out = Vec::with_capacity(total_len);
        out.extend_from_slice(&TELEMETRY_MAGIC);
        out.push(TELEMETRY_PROTOCOL_VERSION);
        out.push(flags);
        out.push(kind);
        out.push(0);
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&self.capture_ts_us.to_le_bytes());
        if let Some(ntp) = self.abs_capture_time_ntp {
            out.extend_from_slice(&ntp.to_le_bytes());
        }
        out.extend_from_slice(&(self.topic.len() as u16).to_le_bytes());
        out.extend_from_slice(self.topic.as_bytes());
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(body);
        Ok(out)
    }

    /// Decodes a binary [`TelemetryPacket`] envelope with strict bounds and version checks.
    pub fn decode(bytes: &[u8]) -> Result<Self, TelemetryError> {
        if bytes.len() > MAX_TELEMETRY_PACKET_BYTES {
            return Err(TelemetryError::TooLarge {
                size: bytes.len(),
                max: MAX_TELEMETRY_PACKET_BYTES,
            });
        }
        if bytes.len() < 26 {
            return Err(TelemetryError::UnexpectedEof {
                needed: 26,
                available: bytes.len(),
            });
        }
        if bytes[0..4] != TELEMETRY_MAGIC {
            return Err(TelemetryError::InvalidEnvelope {
                reason: "bad magic bytes (expected RTEL)",
            });
        }
        if bytes[4] != TELEMETRY_PROTOCOL_VERSION {
            return Err(TelemetryError::InvalidEnvelope {
                reason: "unsupported telemetry protocol version",
            });
        }
        let flags = bytes[5];
        if (flags & !FLAG_HAS_ABS_CAPTURE_TIME_NTP) != 0 {
            return Err(TelemetryError::InvalidEnvelope {
                reason: "unknown telemetry envelope flags",
            });
        }
        let kind = bytes[6];
        let seq = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        let capture_ts_us = u64::from_le_bytes([
            bytes[12], bytes[13], bytes[14], bytes[15], bytes[16], bytes[17], bytes[18], bytes[19],
        ]);
        let mut pos = 20usize;

        let abs_capture_time_ntp = if (flags & FLAG_HAS_ABS_CAPTURE_TIME_NTP) != 0 {
            if bytes.len() - pos < 8 {
                return Err(TelemetryError::UnexpectedEof {
                    needed: 8,
                    available: bytes.len() - pos,
                });
            }
            let ntp = u64::from_le_bytes([
                bytes[pos],
                bytes[pos + 1],
                bytes[pos + 2],
                bytes[pos + 3],
                bytes[pos + 4],
                bytes[pos + 5],
                bytes[pos + 6],
                bytes[pos + 7],
            ]);
            pos += 8;
            Some(ntp)
        } else {
            None
        };

        if bytes.len() - pos < 2 {
            return Err(TelemetryError::UnexpectedEof {
                needed: 2,
                available: bytes.len() - pos,
            });
        }
        let topic_len = usize::from(u16::from_le_bytes([bytes[pos], bytes[pos + 1]]));
        pos += 2;
        if topic_len > MAX_CDR_STRING_BYTES {
            return Err(TelemetryError::TooLarge {
                size: topic_len,
                max: MAX_CDR_STRING_BYTES,
            });
        }
        if bytes.len() - pos < topic_len + 4 {
            return Err(TelemetryError::UnexpectedEof {
                needed: topic_len + 4,
                available: bytes.len() - pos,
            });
        }
        let topic = std::str::from_utf8(&bytes[pos..pos + topic_len])
            .map_err(|_| TelemetryError::InvalidEnvelope {
                reason: "invalid UTF-8 in telemetry topic",
            })?
            .to_owned();
        pos += topic_len;

        let payload_len =
            u32::from_le_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
                as usize;
        pos += 4;
        if bytes.len() - pos < payload_len {
            return Err(TelemetryError::UnexpectedEof {
                needed: payload_len,
                available: bytes.len() - pos,
            });
        }
        let body = bytes[pos..pos + payload_len].to_vec();
        let payload = match kind {
            PAYLOAD_KIND_MAVLINK_V2 => TelemetryPayload::MavlinkV2(body),
            PAYLOAD_KIND_ROS2_CDR => TelemetryPayload::Ros2Cdr(body),
            PAYLOAD_KIND_RAW => TelemetryPayload::Raw(body),
            _ => {
                return Err(TelemetryError::InvalidEnvelope {
                    reason: "unknown telemetry payload kind",
                });
            }
        };

        Ok(Self {
            seq,
            capture_ts_us,
            abs_capture_time_ntp,
            topic,
            payload,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mavlink_crc16_mcrf4xx_matches_official_check_and_crc_extra_vectors() {
        // Standard CRC-16/MCRF4XX check value for ASCII "123456789" is 0x6F91.
        assert_eq!(crc16_mcrf4xx(b"123456789"), 0x6F91);

        // Verify MAVLink v2 CRC_EXTRA derivation formula matches all 5 official constants.
        fn compute_crc_extra(name: &str, fields: &[(&str, &str)]) -> u8 {
            let mut crc = 0xFFFFu16;
            for b in name.bytes().chain(std::iter::once(b' ')) {
                crc = crc16_mcrf4xx_accumulate(b, crc);
            }
            for &(ty, fname) in fields {
                for b in ty
                    .bytes()
                    .chain(std::iter::once(b' '))
                    .chain(fname.bytes())
                    .chain(std::iter::once(b' '))
                {
                    crc = crc16_mcrf4xx_accumulate(b, crc);
                }
            }
            ((crc & 0xFF) ^ (crc >> 8)) as u8
        }

        assert_eq!(
            compute_crc_extra(
                "HEARTBEAT",
                &[
                    ("uint32_t", "custom_mode"),
                    ("uint8_t", "type"),
                    ("uint8_t", "autopilot"),
                    ("uint8_t", "base_mode"),
                    ("uint8_t", "system_status"),
                    ("uint8_t", "mavlink_version"),
                ]
            ),
            MAVLINK_CRC_EXTRA_HEARTBEAT
        );
        assert_eq!(
            compute_crc_extra(
                "ATTITUDE",
                &[
                    ("uint32_t", "time_boot_ms"),
                    ("float", "roll"),
                    ("float", "pitch"),
                    ("float", "yaw"),
                    ("float", "rollspeed"),
                    ("float", "pitchspeed"),
                    ("float", "yawspeed"),
                ]
            ),
            MAVLINK_CRC_EXTRA_ATTITUDE
        );
        assert_eq!(
            compute_crc_extra(
                "GLOBAL_POSITION_INT",
                &[
                    ("uint32_t", "time_boot_ms"),
                    ("int32_t", "lat"),
                    ("int32_t", "lon"),
                    ("int32_t", "alt"),
                    ("int32_t", "relative_alt"),
                    ("int16_t", "vx"),
                    ("int16_t", "vy"),
                    ("int16_t", "vz"),
                    ("uint16_t", "hdg"),
                ]
            ),
            MAVLINK_CRC_EXTRA_GLOBAL_POSITION_INT
        );
        assert_eq!(
            compute_crc_extra(
                "MANUAL_CONTROL",
                &[
                    ("int16_t", "x"),
                    ("int16_t", "y"),
                    ("int16_t", "z"),
                    ("int16_t", "r"),
                    ("uint16_t", "buttons"),
                    ("uint8_t", "target"),
                ]
            ),
            MAVLINK_CRC_EXTRA_MANUAL_CONTROL
        );
        assert_eq!(
            compute_crc_extra(
                "COMMAND_LONG",
                &[
                    ("float", "param1"),
                    ("float", "param2"),
                    ("float", "param3"),
                    ("float", "param4"),
                    ("float", "param5"),
                    ("float", "param6"),
                    ("float", "param7"),
                    ("uint16_t", "command"),
                    ("uint8_t", "target_system"),
                    ("uint8_t", "target_component"),
                    ("uint8_t", "confirmation"),
                ]
            ),
            MAVLINK_CRC_EXTRA_COMMAND_LONG
        );
    }

    #[test]
    fn mavlink_v2_heartbeat_official_wire_vector() {
        // Real MAVLink v2 HEARTBEAT frame:
        // STX=0xFD, len=9, incompat=0, compat=0, seq=0, sysid=1, compid=1, msgid=0,
        // payload: custom_mode=0, type=2 (QUADROTOR), autopilot=3 (ARDUPILOTMEGA),
        // base_mode=0x51, system_status=4 (ACTIVE), mavlink_version=3.
        let hb = Heartbeat {
            custom_mode: 0,
            mav_type: 2,
            autopilot: 3,
            base_mode: 0x51,
            system_status: 4,
            mavlink_version: 3,
        };
        let frame = MavlinkV2Frame::from_message(0, 1, 1, &MavlinkMessage::Heartbeat(hb));
        let wire = frame.encode_known().expect("encode heartbeat");
        assert_eq!(wire[0], 0xFD);
        assert_eq!(wire[1], 9);
        assert_eq!(&wire[2..10], &[0, 0, 0, 1, 1, 0, 0, 0]);
        assert_eq!(&wire[10..19], &[0, 0, 0, 0, 2, 3, 0x51, 4, 3]);

        // Recompute CRC independently over bytes 1..19 + CRC_EXTRA(50).
        let mut crc = crc16_mcrf4xx(&wire[1..19]);
        crc = crc16_mcrf4xx_accumulate(50, crc);
        assert_eq!(u16::from_le_bytes([wire[19], wire[20]]), crc);

        let (decoded, used) = MavlinkV2Frame::decode_known(&wire).expect("decode heartbeat");
        assert_eq!(used, wire.len());
        assert_eq!(
            decoded.decode_message().unwrap(),
            MavlinkMessage::Heartbeat(hb)
        );
    }

    #[test]
    fn mavlink_v2_all_five_messages_round_trip_with_zero_truncation_and_signing() {
        let messages = [
            MavlinkMessage::Heartbeat(Heartbeat {
                custom_mode: 0x0000_0005,
                mav_type: 2,
                autopilot: 12,
                base_mode: 0x81,
                system_status: 4,
                mavlink_version: 3,
            }),
            MavlinkMessage::Attitude(Attitude {
                time_boot_ms: 42_123,
                roll: 0.125,
                pitch: -0.25,
                yaw: 1.5,
                rollspeed: 0.01,
                pitchspeed: -0.02,
                yawspeed: 0.0, // Exercises trailing-zero truncation!
            }),
            MavlinkMessage::GlobalPositionInt(GlobalPositionInt {
                time_boot_ms: 98_765,
                lat: 377_749_295,
                lon: -1_224_194_155,
                alt: 120_500,
                relative_alt: 45_200,
                vx: 350,
                vy: -120,
                vz: 0,
                hdg: 18_000,
            }),
            MavlinkMessage::ManualControl(ManualControl {
                x: 500,
                y: -250,
                z: 750,
                r: -100,
                buttons: 0x00A5,
                target: 1,
            }),
            MavlinkMessage::CommandLong(CommandLong {
                param1: 1.0,
                param2: 0.0,
                param3: 0.0,
                param4: 0.0,
                param5: 37.7749,
                param6: -122.4194,
                param7: 50.0,
                command: 400, // MAV_CMD_COMPONENT_ARM_DISARM
                target_system: 1,
                target_component: 1,
                confirmation: 0, // Exercises trailing-zero truncation!
            }),
        ];

        for (i, msg) in messages.iter().enumerate() {
            let mut frame = MavlinkV2Frame::from_message(i as u8, 1, 1, msg);
            if i == 0 {
                frame = frame.with_signature([0xAB; MAVLINK_V2_SIGNATURE_LEN]);
            }
            let wire = frame.encode_known().expect("encode");
            let (decoded, consumed) = MavlinkV2Frame::decode_known(&wire).expect("decode");
            assert_eq!(consumed, wire.len());
            assert_eq!(decoded, frame);
            assert_eq!(decoded.decode_message().expect("typed"), *msg);

            // Corrupting any byte in header, payload, or CRC must be rejected.
            let mut corrupted = wire.clone();
            corrupted[10] ^= 0x01;
            assert!(matches!(
                MavlinkV2Frame::decode_known(&corrupted),
                Err(TelemetryError::CrcMismatch { .. })
            ));
        }

        // Bad magic byte and truncated frame are rejected cleanly.
        assert!(matches!(
            MavlinkV2Frame::decode_known(&[0xFE; 16]),
            Err(TelemetryError::InvalidMavlinkMagic { got: 0xFE })
        ));
        assert!(matches!(
            MavlinkV2Frame::decode_known(&[0xFD, 5, 0]),
            Err(TelemetryError::UnexpectedEof { .. })
        ));
    }

    #[test]
    fn ros2_cdr_alignment_is_relative_to_post_header_origin() {
        // After the 4-byte CDR_LE header, payload offset is 0 (which IS 8-byte aligned in CDR,
        // even though the buffer offset is 4!). Writing an f64 immediately must add ZERO padding.
        let mut enc = CdrEncoder::new();
        enc.write_f64(1.5);
        assert_eq!(enc.as_bytes().len(), 4 + 8);
        assert_eq!(&enc.as_bytes()[0..4], &CDR_LE_HEADER);

        // Writing a u8 puts payload offset at 9 -> next f64 must pad 7 bytes to payload offset 16.
        enc.write_u8(0x7F);
        assert_eq!(enc.payload_offset(), 9);
        enc.write_f64(-2.25);
        assert_eq!(enc.payload_offset(), 24);
        assert_eq!(&enc.as_bytes()[4 + 9..4 + 16], &[0u8; 7]);

        let mut dec = CdrDecoder::new(enc.as_bytes()).expect("decoder");
        assert_eq!(dec.read_f64().unwrap(), 1.5);
        assert_eq!(dec.read_u8().unwrap(), 0x7F);
        assert_eq!(dec.read_f64().unwrap(), -2.25);
        assert_eq!(dec.remaining(), 0);
    }

    #[test]
    fn ros2_cdr_twist_pose_imu_and_compressed_image_round_trip() {
        // 1. Twist (/cmd_vel)
        let twist = Twist {
            linear: Vector3 {
                x: 1.25,
                y: -0.5,
                z: 0.0,
            },
            angular: Vector3 {
                x: 0.0,
                y: 0.0,
                z: 0.75,
            },
        };
        let twist_bytes = twist.to_cdr_bytes();
        // 4-byte header + 6 * 8-byte f64 = 52 bytes exact (zero padding after header).
        assert_eq!(twist_bytes.len(), 52);
        assert_eq!(Twist::from_cdr_bytes(&twist_bytes).unwrap(), twist);

        // 2. PoseStamped with odd-length frame_id to exercise 8-byte alignment padding before f64!
        let pose = PoseStamped {
            header: RosHeader {
                stamp: RosTime {
                    sec: 1_700_000_000,
                    nanosec: 123_456_789,
                },
                frame_id: "map".to_owned(), // 4-byte len + 4 bytes ("map\0") -> offset 16 (aligned)
            },
            position: Vector3 {
                x: 10.5,
                y: -3.25,
                z: 2.0,
            },
            orientation: Quaternion {
                x: 0.0,
                y: 0.0,
                z: std::f64::consts::FRAC_1_SQRT_2,
                w: std::f64::consts::FRAC_1_SQRT_2,
            },
        };
        let pose_bytes = pose.to_cdr_bytes().unwrap();
        assert_eq!(PoseStamped::from_cdr_bytes(&pose_bytes).unwrap(), pose);

        // Also test unaligned frame_id ("base_link" = 9 chars + NUL = 10 bytes -> offset 22 -> pads 2 bytes to 24).
        let mut pose2 = pose.clone();
        pose2.header.frame_id = "base_link".to_owned();
        let pose2_bytes = pose2.to_cdr_bytes().unwrap();
        // Header: 4 + (8 stamp + 4 str_len + 10 "base_link\0" + 2 pad) = 4 + 24; Pose: 7*8 = 56 -> total 84.
        assert_eq!(pose2_bytes.len(), 84);
        assert_eq!(PoseStamped::from_cdr_bytes(&pose2_bytes).unwrap(), pose2);

        // 3. Imu
        let imu = Imu {
            header: RosHeader {
                stamp: RosTime {
                    sec: 1_700_000_001,
                    nanosec: 500_000_000,
                },
                frame_id: "imu_link".to_owned(),
            },
            orientation: Quaternion {
                x: 0.01,
                y: -0.02,
                z: 0.03,
                w: 0.999,
            },
            orientation_covariance: [0.01, 0.0, 0.0, 0.0, 0.01, 0.0, 0.0, 0.0, 0.02],
            angular_velocity: Vector3 {
                x: 0.1,
                y: -0.2,
                z: 0.3,
            },
            angular_velocity_covariance: [0.001; 9],
            linear_acceleration: Vector3 {
                x: 0.0,
                y: 0.0,
                z: 9.806_65,
            },
            linear_acceleration_covariance: [0.05; 9],
        };
        let imu_bytes = imu.to_cdr_bytes().unwrap();
        assert_eq!(Imu::from_cdr_bytes(&imu_bytes).unwrap(), imu);

        // 4. CompressedImageHeader standalone and with attached JPEG bytes.
        let img_hdr = CompressedImageHeader {
            header: RosHeader {
                stamp: RosTime {
                    sec: 1_700_000_002,
                    nanosec: 33_333_333,
                },
                frame_id: "cam0_optical".to_owned(),
            },
            format: "jpeg".to_owned(),
            data_len: 6,
        };
        let hdr_only = img_hdr.to_cdr_bytes().unwrap();
        assert_eq!(
            CompressedImageHeader::from_cdr_bytes(&hdr_only).unwrap(),
            img_hdr
        );

        let fake_jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0xFF, 0xD9];
        let full_img = img_hdr.encode_with_data(&fake_jpeg).unwrap();
        let (decoded_hdr, decoded_data) =
            CompressedImageHeader::decode_with_data(&full_img, 1024).unwrap();
        assert_eq!(decoded_hdr, img_hdr);
        assert_eq!(decoded_data, fake_jpeg);
        // Header-only parser works directly on the full CompressedImage buffer too.
        assert_eq!(
            CompressedImageHeader::from_cdr_bytes(&full_img).unwrap(),
            img_hdr
        );
    }

    #[test]
    fn telemetry_packet_envelope_round_trip_with_mavlink_and_ros2_cdr() {
        let att = MavlinkMessage::Attitude(Attitude {
            time_boot_ms: 12_345,
            roll: 0.1,
            pitch: 0.2,
            yaw: 0.3,
            rollspeed: 0.01,
            pitchspeed: 0.02,
            yawspeed: 0.03,
        });
        let mav_wire = MavlinkV2Frame::from_message(7, 1, 1, &att)
            .encode_known()
            .unwrap();
        let pkt_mav = TelemetryPacket::mavlink(42, 1_234_567_890, "/mavlink/attitude", mav_wire)
            .with_abs_capture_time_ntp(0xE9A1_2345_8000_0000);

        let encoded = pkt_mav.encode().expect("encode envelope");
        let decoded = TelemetryPacket::decode(&encoded).expect("decode envelope");
        assert_eq!(decoded, pkt_mav);
        if let TelemetryPayload::MavlinkV2(ref raw) = decoded.payload {
            let (frame, _) = MavlinkV2Frame::decode_known(raw).unwrap();
            assert_eq!(frame.decode_message().unwrap(), att);
        } else {
            panic!("expected MavlinkV2 payload");
        }

        let twist = Twist {
            linear: Vector3 {
                x: 2.0,
                y: 0.0,
                z: 0.0,
            },
            angular: Vector3 {
                x: 0.0,
                y: 0.0,
                z: -0.5,
            },
        };
        let pkt_ros =
            TelemetryPacket::ros2_cdr(43, 1_234_568_000, "/cmd_vel", twist.to_cdr_bytes());
        let encoded_ros = pkt_ros.encode().unwrap();
        let decoded_ros = TelemetryPacket::decode(&encoded_ros).unwrap();
        assert_eq!(decoded_ros, pkt_ros);
        assert!(decoded_ros.abs_capture_time_ntp.is_none());
    }
}
