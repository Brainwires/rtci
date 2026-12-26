//! Production flight recorder and deterministic incident replayer (`RTCIFLT1`).
//!
//! [`FlightRecorder`] maintains a bounded-memory ring buffer of timestamped protocol inputs,
//! signaling API calls, congestion-control samples, and state markers so operators can capture
//! a self-contained `.rtciflt` snapshot when an incident happens — even hours into a call —
//! without unbounded memory growth.
//!
//! # Key properties
//!
//! - **Pinned prefix + rolling ring buffer**: [`FlightRecord::SessionHeader`] and initial
//!   signaling/SDP [`FlightRecord::ApiCall`] records are pinned in a protected prefix while
//!   older datagrams, BWE samples, and state markers roll off the front of the ring buffer so
//!   total memory remains strictly `<= max_bytes`.
//! - **Optional payload scrubbing**: with [`FlightRecorderConfig::scrub_payloads`] enabled,
//!   media/application payloads are zeroed in place while preserving exact packet lengths and
//!   RFC 7983 protocol headers (STUN, DTLS, RTP with CSRC/extensions, RTCP, TURN ChannelData,
//!   and SCTP headers).
//! - **Integrity-checked binary format (`RTCIFLT1`)**: versioned, compact, varint-framed
//!   records protected by a trailing IEEE CRC-32 checksum.
//! - **Deterministic offline replay**: [`FlightReplayer`] decodes `.rtciflt` traces, computes
//!   [`FlightSummary`] metrics and anomaly timelines (BWE collapses, prolonged packet gaps,
//!   high packet loss, ECN bursts, ICE disconnects), and drives a deterministic
//!   [`RTCPeerConnection`] at exact recorded microsecond offsets via
//!   [`FlightReplayer::replay_into_peer_connection`].
//! - **Sans-I/O time discipline**: neither the recorder nor the replayer reads any ambient
//!   clock; every timestamp is supplied explicitly by the caller.

use crate::peer_connection::RTCPeerConnection;
use crate::peer_connection::event::RTCPeerConnectionEvent;
use crate::peer_connection::sdp::{RTCSdpType, RTCSessionDescription};
use crate::peer_connection::state::{
    RTCIceConnectionState, RTCPeerConnectionState, RTCSignalingState,
};
use crate::peer_connection::transport::RTCIceCandidateInit;
use bytes::BytesMut;
use sansio::Protocol;
use shared::{EcnCodepoint, TaggedBytesMut, TransportContext, TransportProtocol};
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::ops::{Bound, RangeBounds};
use std::time::{Duration, Instant};

/// Eight-byte magic header identifying an `rtci` flight-recorder binary trace.
pub const FLIGHT_RECORD_MAGIC: [u8; 8] = *b"RTCIFLT1";

/// Current binary format version written and decoded by [`FlightRecordFormat::V1`].
pub const FLIGHT_RECORD_VERSION: u16 = 1;

const TRACE_HEADER_LEN: usize = 8 + 2 + 2 + 4 + 4 + 8 + 8; // 36 bytes
const TRACE_FOOTER_LEN: usize = 4; // CRC-32
const FLAG_SCRUBBED: u16 = 1 << 0;

/// Default ring-buffer budget (4 MiB).
pub const DEFAULT_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Default maximum header prefix stored for outbound datagrams.
pub const DEFAULT_MAX_HEADER_PREFIX: usize = 64;

/// Binary format selector and codec entry point for `.rtciflt` flight-recorder traces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum FlightRecordFormat {
    /// Version 1 binary format (`RTCIFLT1` magic, varint-framed records, trailing CRC-32).
    #[default]
    V1,
}

impl FlightRecordFormat {
    /// Magic bytes for this format.
    pub const fn magic(self) -> [u8; 8] {
        FLIGHT_RECORD_MAGIC
    }

    /// Numeric version identifier for this format.
    pub const fn version(self) -> u16 {
        FLIGHT_RECORD_VERSION
    }

    /// Encodes a [`FlightTrace`] into binary `.rtciflt` bytes.
    pub fn encode(self, trace: &FlightTrace) -> Vec<u8> {
        trace.encode()
    }

    /// Decodes and validates a binary `.rtciflt` trace.
    pub fn decode(self, input: &[u8]) -> Result<FlightTrace, FlightRecorderError> {
        FlightTrace::decode(input)
    }
}

/// Role of the recorded endpoint within a WebRTC session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum FlightRole {
    /// Endpoint created the initial offer.
    Offerer,
    /// Endpoint answered a remote offer.
    Answerer,
    /// Selective Forwarding Unit or server relay endpoint.
    Sfu,
    /// Unspecified role.
    #[default]
    Unknown,
}

impl FlightRole {
    const fn code(self) -> u8 {
        match self {
            Self::Offerer => 1,
            Self::Answerer => 2,
            Self::Sfu => 3,
            Self::Unknown => 0,
        }
    }

    const fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            0 => Self::Unknown,
            1 => Self::Offerer,
            2 => Self::Answerer,
            3 => Self::Sfu,
            _ => return None,
        })
    }

    /// Short display label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Offerer => "offerer",
            Self::Answerer => "answerer",
            Self::Sfu => "sfu",
            Self::Unknown => "unknown",
        }
    }
}

impl fmt::Display for FlightRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Configuration for a [`FlightRecorder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlightRecorderConfig {
    /// Hard upper bound on serialized bytes retained across pinned + rolling records.
    pub max_bytes: usize,
    /// When `true`, scrubs media/application payloads while preserving protocol headers and
    /// exact packet lengths (STUN, DTLS, RTP, RTCP, TURN ChannelData, SCTP).
    pub scrub_payloads: bool,
    /// Maximum number of leading bytes retained in [`FlightRecord::OutboundDatagram::header_prefix`].
    pub max_header_prefix: usize,
}

impl Default for FlightRecorderConfig {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_BYTES,
            scrub_payloads: false,
            max_header_prefix: DEFAULT_MAX_HEADER_PREFIX,
        }
    }
}

impl FlightRecorderConfig {
    /// Creates a configuration with the given byte budget and default flags.
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            ..Self::default()
        }
    }

    /// Enables or disables PII/media payload scrubbing.
    pub fn with_scrub_payloads(mut self, scrub: bool) -> Self {
        self.scrub_payloads = scrub;
        self
    }

    /// Sets the maximum header prefix retained for outbound datagrams.
    pub fn with_max_header_prefix(mut self, max_header_prefix: usize) -> Self {
        self.max_header_prefix = max_header_prefix;
        self
    }
}

/// Pinned session metadata recorded at the beginning of a flight trace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionHeader {
    /// Deterministic PRNG seed associated with the session (0 when non-deterministic).
    pub seed: u64,
    /// Role of the recorded peer.
    pub role: FlightRole,
    /// Wall-clock creation time in Unix milliseconds (provided by the caller).
    pub created_unix_ms: u64,
    /// Behaviour profile or deployment label (e.g. `"chrome"`, `"rfc"`, `"performance"`).
    pub profile: String,
}

/// Application API call captured by the flight recorder.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ApiCallKind {
    /// `RTCPeerConnection::create_offer`.
    CreateOffer,
    /// `RTCPeerConnection::create_answer`.
    CreateAnswer,
    /// `RTCPeerConnection::set_local_description` with the SDP text.
    SetLocalDescription(String),
    /// `RTCPeerConnection::set_remote_description` with the SDP text.
    SetRemoteDescription(String),
    /// `RTCPeerConnection::add_remote_candidate` with the candidate string.
    AddIceCandidate(String),
    /// `RTCPeerConnection::restart_ice`.
    RestartIce,
    /// `RTCDataChannel::send` / `send_text` metadata (label and payload byte length).
    DataChannelSend {
        /// Data channel label.
        label: String,
        /// Payload size in bytes.
        len: usize,
    },
    /// `RTCPeerConnection::close`.
    Close,
}

impl ApiCallKind {
    /// Whether this API call carries initial signaling/SDP state that should be pinned in the
    /// protected prefix so replay remains self-contained after ring-buffer wraparound.
    pub fn is_pinned_signaling(&self) -> bool {
        matches!(
            self,
            Self::CreateOffer
                | Self::CreateAnswer
                | Self::SetLocalDescription(_)
                | Self::SetRemoteDescription(_)
                | Self::AddIceCandidate(_)
                | Self::RestartIce
        )
    }

    /// Short canonical name of the API call.
    pub const fn name(&self) -> &'static str {
        match self {
            Self::CreateOffer => "createOffer",
            Self::CreateAnswer => "createAnswer",
            Self::SetLocalDescription(_) => "setLocalDescription",
            Self::SetRemoteDescription(_) => "setRemoteDescription",
            Self::AddIceCandidate(_) => "addIceCandidate",
            Self::RestartIce => "restartIce",
            Self::DataChannelSend { .. } => "dataChannelSend",
            Self::Close => "close",
        }
    }
}

/// One timestamped event stored in a flight-recorder trace.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FlightRecord {
    /// Pinned session header (always first in a trace).
    SessionHeader(SessionHeader),
    /// Inbound network datagram handed into the peer connection.
    InboundDatagram {
        /// Microseconds since recording start.
        ts_us: u64,
        /// Opaque source endpoint identifier.
        src_id: u32,
        /// Opaque destination endpoint identifier.
        dst_id: u32,
        /// Optional IP ECN codepoint received on the datagram.
        ecn: Option<EcnCodepoint>,
        /// Datagram bytes (payload zeroed if scrubbed while headers & length are preserved).
        bytes: Vec<u8>,
    },
    /// Outbound network datagram emitted by the peer connection.
    OutboundDatagram {
        /// Microseconds since recording start.
        ts_us: u64,
        /// Opaque source endpoint identifier.
        src_id: u32,
        /// Opaque destination endpoint identifier.
        dst_id: u32,
        /// Optional IP ECN codepoint requested on the datagram.
        ecn: Option<EcnCodepoint>,
        /// Full byte length of the outbound datagram.
        len: u32,
        /// Leading header prefix (up to `max_header_prefix` bytes, scrubbed if enabled).
        header_prefix: Vec<u8>,
    },
    /// Application API call issued against the peer connection.
    ApiCall {
        /// Microseconds since recording start.
        ts_us: u64,
        /// Which API call occurred.
        kind: ApiCallKind,
    },
    /// Bandwidth estimator / congestion-control telemetry sample.
    BweSample {
        /// Microseconds since recording start.
        ts_us: u64,
        /// Estimated target sending bitrate in bits per second.
        target_bps: u64,
        /// Smoothed or instantaneous round-trip time in microseconds.
        rtt_us: u64,
        /// Loss fraction in RFC 3550 Q0.8 format (`0` = 0%, `255` ≈ 99.6%).
        loss_fraction_q8: u8,
        /// Cumulative or interval ECN-CE mark count.
        ecn_ce_count: u32,
    },
    /// Protocol or application state transition marker.
    StateMarker {
        /// Microseconds since recording start.
        ts_us: u64,
        /// Category (e.g. `"ice"`, `"dtls"`, `"connection"`, `"signaling"`, `"sctp"`).
        category: String,
        /// State value or human-readable detail (e.g. `"connected"`, `"disconnected"`).
        detail: String,
    },
}

impl FlightRecord {
    /// Timestamp in microseconds since start (`0` for [`Self::SessionHeader`]).
    pub const fn ts_us(&self) -> u64 {
        match self {
            Self::SessionHeader(_) => 0,
            Self::InboundDatagram { ts_us, .. }
            | Self::OutboundDatagram { ts_us, .. }
            | Self::ApiCall { ts_us, .. }
            | Self::BweSample { ts_us, .. }
            | Self::StateMarker { ts_us, .. } => *ts_us,
        }
    }

    const fn tag(&self) -> u8 {
        match self {
            Self::SessionHeader(_) => 1,
            Self::InboundDatagram { .. } => 2,
            Self::OutboundDatagram { .. } => 3,
            Self::ApiCall { .. } => 4,
            Self::BweSample { .. } => 5,
            Self::StateMarker { .. } => 6,
        }
    }

    /// Exact serialized byte footprint of this record in `RTCIFLT1` framing.
    pub fn encoded_size(&self) -> usize {
        let mut body = Vec::new();
        self.encode_body(&mut body);
        1 + varint_len(body.len() as u64) + body.len()
    }

    fn encode_into(&self, out: &mut Vec<u8>) {
        let mut body = Vec::new();
        self.encode_body(&mut body);
        out.push(self.tag());
        put_varint(out, body.len() as u64);
        out.extend_from_slice(&body);
    }

    fn encode_body(&self, out: &mut Vec<u8>) {
        match self {
            Self::SessionHeader(h) => {
                out.extend_from_slice(&h.seed.to_be_bytes());
                out.push(h.role.code());
                out.extend_from_slice(&h.created_unix_ms.to_be_bytes());
                put_str(out, &h.profile);
            }
            Self::InboundDatagram {
                ts_us,
                src_id,
                dst_id,
                ecn,
                bytes,
            } => {
                put_varint(out, *ts_us);
                put_varint(out, u64::from(*src_id));
                put_varint(out, u64::from(*dst_id));
                out.push(encode_ecn(*ecn));
                put_bytes(out, bytes);
            }
            Self::OutboundDatagram {
                ts_us,
                src_id,
                dst_id,
                ecn,
                len,
                header_prefix,
            } => {
                put_varint(out, *ts_us);
                put_varint(out, u64::from(*src_id));
                put_varint(out, u64::from(*dst_id));
                out.push(encode_ecn(*ecn));
                put_varint(out, u64::from(*len));
                put_bytes(out, header_prefix);
            }
            Self::ApiCall { ts_us, kind } => {
                put_varint(out, *ts_us);
                match kind {
                    ApiCallKind::CreateOffer => out.push(1),
                    ApiCallKind::CreateAnswer => out.push(2),
                    ApiCallKind::SetLocalDescription(sdp) => {
                        out.push(3);
                        put_str(out, sdp);
                    }
                    ApiCallKind::SetRemoteDescription(sdp) => {
                        out.push(4);
                        put_str(out, sdp);
                    }
                    ApiCallKind::AddIceCandidate(cand) => {
                        out.push(5);
                        put_str(out, cand);
                    }
                    ApiCallKind::RestartIce => out.push(6),
                    ApiCallKind::DataChannelSend { label, len } => {
                        out.push(7);
                        put_str(out, label);
                        put_varint(out, *len as u64);
                    }
                    ApiCallKind::Close => out.push(8),
                }
            }
            Self::BweSample {
                ts_us,
                target_bps,
                rtt_us,
                loss_fraction_q8,
                ecn_ce_count,
            } => {
                put_varint(out, *ts_us);
                put_varint(out, *target_bps);
                put_varint(out, *rtt_us);
                out.push(*loss_fraction_q8);
                put_varint(out, u64::from(*ecn_ce_count));
            }
            Self::StateMarker {
                ts_us,
                category,
                detail,
            } => {
                put_varint(out, *ts_us);
                put_str(out, category);
                put_str(out, detail);
            }
        }
    }

    fn decode_from(input: &mut &[u8]) -> Result<Self, FlightRecorderError> {
        let tag = get_u8(input)?;
        let len = usize::try_from(get_varint(input)?)
            .map_err(|_| FlightRecorderError::Malformed("record length"))?;
        let mut body = get_slice(input, len)?;
        let record = match tag {
            1 => {
                let seed = get_u64(&mut body)?;
                let role = FlightRole::from_code(get_u8(&mut body)?)
                    .ok_or(FlightRecorderError::Malformed("session role"))?;
                let created_unix_ms = get_u64(&mut body)?;
                let profile = get_str(&mut body)?;
                Self::SessionHeader(SessionHeader {
                    seed,
                    role,
                    created_unix_ms,
                    profile,
                })
            }
            2 => {
                let ts_us = get_varint(&mut body)?;
                let src_id = u32::try_from(get_varint(&mut body)?)
                    .map_err(|_| FlightRecorderError::Malformed("src_id"))?;
                let dst_id = u32::try_from(get_varint(&mut body)?)
                    .map_err(|_| FlightRecorderError::Malformed("dst_id"))?;
                let ecn = decode_ecn(get_u8(&mut body)?)?;
                let bytes = get_bytes_vec(&mut body)?;
                Self::InboundDatagram {
                    ts_us,
                    src_id,
                    dst_id,
                    ecn,
                    bytes,
                }
            }
            3 => {
                let ts_us = get_varint(&mut body)?;
                let src_id = u32::try_from(get_varint(&mut body)?)
                    .map_err(|_| FlightRecorderError::Malformed("src_id"))?;
                let dst_id = u32::try_from(get_varint(&mut body)?)
                    .map_err(|_| FlightRecorderError::Malformed("dst_id"))?;
                let ecn = decode_ecn(get_u8(&mut body)?)?;
                let len = u32::try_from(get_varint(&mut body)?)
                    .map_err(|_| FlightRecorderError::Malformed("outbound len"))?;
                let header_prefix = get_bytes_vec(&mut body)?;
                Self::OutboundDatagram {
                    ts_us,
                    src_id,
                    dst_id,
                    ecn,
                    len,
                    header_prefix,
                }
            }
            4 => {
                let ts_us = get_varint(&mut body)?;
                let kind = match get_u8(&mut body)? {
                    1 => ApiCallKind::CreateOffer,
                    2 => ApiCallKind::CreateAnswer,
                    3 => ApiCallKind::SetLocalDescription(get_str(&mut body)?),
                    4 => ApiCallKind::SetRemoteDescription(get_str(&mut body)?),
                    5 => ApiCallKind::AddIceCandidate(get_str(&mut body)?),
                    6 => ApiCallKind::RestartIce,
                    7 => ApiCallKind::DataChannelSend {
                        label: get_str(&mut body)?,
                        len: usize::try_from(get_varint(&mut body)?)
                            .map_err(|_| FlightRecorderError::Malformed("data channel len"))?,
                    },
                    8 => ApiCallKind::Close,
                    _ => return Err(FlightRecorderError::Malformed("api call kind")),
                };
                Self::ApiCall { ts_us, kind }
            }
            5 => {
                let ts_us = get_varint(&mut body)?;
                let target_bps = get_varint(&mut body)?;
                let rtt_us = get_varint(&mut body)?;
                let loss_fraction_q8 = get_u8(&mut body)?;
                let ecn_ce_count = u32::try_from(get_varint(&mut body)?)
                    .map_err(|_| FlightRecorderError::Malformed("ecn_ce_count"))?;
                Self::BweSample {
                    ts_us,
                    target_bps,
                    rtt_us,
                    loss_fraction_q8,
                    ecn_ce_count,
                }
            }
            6 => {
                let ts_us = get_varint(&mut body)?;
                let category = get_str(&mut body)?;
                let detail = get_str(&mut body)?;
                Self::StateMarker {
                    ts_us,
                    category,
                    detail,
                }
            }
            _ => return Err(FlightRecorderError::Malformed("unknown record tag")),
        };
        Ok(record)
    }
}

impl fmt::Display for FlightRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ts = self.ts_us();
        let secs = ts / 1_000_000;
        let micros = ts % 1_000_000;
        match self {
            Self::SessionHeader(h) => write!(
                f,
                "{secs:>6}.{micros:06} session-header role={} seed={} created_unix_ms={} profile={:?}",
                h.role, h.seed, h.created_unix_ms, h.profile
            ),
            Self::InboundDatagram {
                src_id,
                dst_id,
                ecn,
                bytes,
                ..
            } => write!(
                f,
                "{secs:>6}.{micros:06} inbound-datagram src={src_id} dst={dst_id} len={} ecn={ecn:?}",
                bytes.len()
            ),
            Self::OutboundDatagram {
                src_id,
                dst_id,
                ecn,
                len,
                header_prefix,
                ..
            } => write!(
                f,
                "{secs:>6}.{micros:06} outbound-datagram src={src_id} dst={dst_id} len={len} prefix={} ecn={ecn:?}",
                header_prefix.len()
            ),
            Self::ApiCall { kind, .. } => match kind {
                ApiCallKind::SetLocalDescription(sdp) | ApiCallKind::SetRemoteDescription(sdp) => {
                    write!(
                        f,
                        "{secs:>6}.{micros:06} api-call {} sdp_bytes={}",
                        kind.name(),
                        sdp.len()
                    )
                }
                ApiCallKind::AddIceCandidate(cand) => {
                    write!(
                        f,
                        "{secs:>6}.{micros:06} api-call addIceCandidate len={}",
                        cand.len()
                    )
                }
                ApiCallKind::DataChannelSend { label, len } => write!(
                    f,
                    "{secs:>6}.{micros:06} api-call dataChannelSend label={label:?} len={len}"
                ),
                other => write!(f, "{secs:>6}.{micros:06} api-call {}", other.name()),
            },
            Self::BweSample {
                target_bps,
                rtt_us,
                loss_fraction_q8,
                ecn_ce_count,
                ..
            } => write!(
                f,
                "{secs:>6}.{micros:06} bwe-sample target_bps={target_bps} rtt_us={rtt_us} loss_q8={loss_fraction_q8} ecn_ce={ecn_ce_count}"
            ),
            Self::StateMarker {
                category, detail, ..
            } => write!(f, "{secs:>6}.{micros:06} state-marker {category} {detail}"),
        }
    }
}

/// Scrubs PII and media payload bytes in place while preserving protocol headers and exact
/// datagram length.
///
/// Demultiplexes packets per RFC 7983 §7:
/// - **STUN (`0..=3`)**: preserves the 20-byte STUN header (type, length, magic cookie,
///   transaction ID) and zeroes attributes beyond byte 20.
/// - **ZRTP (`16..=19`)**: preserves the 12-byte header.
/// - **DTLS 1.2 (`20..=25`)**: preserves the 13-byte DTLS record header (content type, version,
///   epoch, sequence number, length) and zeroes ciphertext/fragment payload.
/// - **DTLS 1.3 short header (`32..=63`)**: preserves the unified header (`flags`, sequence
///   number, optional length) and zeroes ciphertext.
/// - **TURN ChannelData (`64..=79`)**: preserves the 4-byte channel header and recursively
///   scrubs the encapsulated datagram.
/// - **RTP / RTCP (`128..=191`)**: per RFC 5761, preserves RTCP 8-byte common headers (walking
///   compound RTCP packets safely) and preserves full RTP headers including CSRC lists and
///   header extensions (TWCC, abs-send-time, MID, RID) while zeroing media payload bytes.
/// - **SCTP / other**: preserves up to the 12-byte SCTP common header plus 4-byte first chunk
///   header (`16` bytes) and zeroes user data.
pub fn scrub_datagram_payload(bytes: &mut [u8]) {
    if bytes.is_empty() {
        return;
    }
    let b0 = bytes[0];
    match b0 {
        // STUN (RFC 5389 / RFC 8489): 20-byte fixed header with magic cookie 0x2112A442.
        0..=3 if bytes.len() >= 8 && bytes[4..8] == [0x21, 0x12, 0xa4, 0x42] => {
            zero_after(bytes, 20);
        }
        // ZRTP (RFC 6189): 12-byte header with "ZRTP" magic cookie at bytes 4..8.
        16..=19 if bytes.len() >= 8 && &bytes[4..8] == b"ZRTP" => {
            zero_after(bytes, 12);
        }
        // DTLS 1.2 record layer (RFC 6347): 13-byte header.
        20..=25 => {
            zero_after(bytes, 13);
        }
        // DTLS 1.3 unified header (RFC 9147 §4): 001C_SL..
        32..=63 => {
            let has_long_seq = (b0 & 0x08) != 0;
            let has_length = (b0 & 0x04) != 0;
            let header_len = 1 + if has_long_seq { 2 } else { 1 } + if has_length { 2 } else { 0 };
            zero_after(bytes, header_len);
        }
        // TURN ChannelData (RFC 8656 §12.4): 4-byte header + inner packet.
        64..=79 => {
            if bytes.len() > 4 {
                scrub_datagram_payload(&mut bytes[4..]);
            }
        }
        // RTP / RTCP (RFC 3550 / RFC 5761).
        128..=191 => {
            if bytes.len() >= 2 && (192..=223).contains(&bytes[1]) {
                scrub_rtcp_compound(bytes);
            } else {
                let header_len = rtp_header_len(bytes);
                zero_after(bytes, header_len);
            }
        }
        // Plaintext SCTP (12-byte common header + 4-byte chunk header) or unknown protocol.
        _ => {
            zero_after(bytes, 16);
        }
    }
}

fn rtp_header_len(bytes: &[u8]) -> usize {
    if bytes.len() < 12 {
        return bytes.len();
    }
    let cc = usize::from(bytes[0] & 0x0f);
    let has_ext = (bytes[0] & 0x10) != 0;
    let mut offset = 12 + cc * 4;
    if offset > bytes.len() {
        return bytes.len();
    }
    if has_ext && offset + 4 <= bytes.len() {
        let ext_words = usize::from(u16::from_be_bytes([bytes[offset + 2], bytes[offset + 3]]));
        offset = offset.saturating_add(4 + ext_words.saturating_mul(4));
    }
    offset.min(bytes.len())
}

fn scrub_rtcp_compound(bytes: &mut [u8]) {
    let mut offset = 0usize;
    while offset + 4 <= bytes.len() {
        let len_words = usize::from(u16::from_be_bytes([bytes[offset + 2], bytes[offset + 3]]));
        let pkt_len = (len_words + 1).saturating_mul(4);
        if pkt_len < 4 || offset + pkt_len > bytes.len() {
            // Malformed or truncated RTCP compound: keep 8-byte header of current chunk and zero rest.
            zero_after(&mut bytes[offset..], 8);
            break;
        }
        let header_keep = 8.min(pkt_len);
        zero_after(&mut bytes[offset..offset + pkt_len], header_keep);
        offset += pkt_len;
    }
}

fn zero_after(bytes: &mut [u8], keep: usize) {
    if keep < bytes.len() {
        bytes[keep..].fill(0);
    }
}

#[derive(Debug, Clone)]
struct StoredRecord {
    record: FlightRecord,
    encoded_size: usize,
}

impl StoredRecord {
    fn new(record: FlightRecord) -> Self {
        let encoded_size = record.encoded_size();
        Self {
            record,
            encoded_size,
        }
    }
}

/// Bounded-memory ring-buffered production flight recorder.
///
/// Keeps [`FlightRecord::SessionHeader`] and initial signaling/SDP records in a pinned prefix
/// while rolling older datagrams, BWE samples, and markers off the front of a ring buffer so
/// memory never exceeds [`FlightRecorderConfig::max_bytes`].
#[derive(Debug, Clone)]
pub struct FlightRecorder {
    config: FlightRecorderConfig,
    pinned: Vec<StoredRecord>,
    pinned_bytes: usize,
    rolling: VecDeque<StoredRecord>,
    rolling_bytes: usize,
    evicted_records: u64,
    evicted_bytes: u64,
}

impl FlightRecorder {
    /// Creates an empty flight recorder with `config`.
    pub fn new(config: FlightRecorderConfig) -> Self {
        Self {
            config,
            pinned: Vec::new(),
            pinned_bytes: 0,
            rolling: VecDeque::new(),
            rolling_bytes: 0,
            evicted_records: 0,
            evicted_bytes: 0,
        }
    }

    /// Creates a flight recorder pre-populated with a pinned [`SessionHeader`].
    pub fn with_header(config: FlightRecorderConfig, header: SessionHeader) -> Self {
        let mut recorder = Self::new(config);
        recorder.record_header(header);
        recorder
    }

    /// Returns the recorder's configuration.
    pub fn config(&self) -> &FlightRecorderConfig {
        &self.config
    }

    /// Records (or updates) the pinned [`SessionHeader`].
    pub fn record_header(&mut self, header: SessionHeader) {
        self.record(FlightRecord::SessionHeader(header));
    }

    /// Records an inbound datagram (applying payload scrubbing when configured).
    pub fn record_inbound_datagram(
        &mut self,
        ts_us: u64,
        src_id: u32,
        dst_id: u32,
        ecn: Option<EcnCodepoint>,
        bytes: &[u8],
    ) {
        let data = bytes.to_vec();
        self.record(FlightRecord::InboundDatagram {
            ts_us,
            src_id,
            dst_id,
            ecn,
            bytes: data,
        });
    }

    /// Records an outbound datagram (storing its full length and bounded header prefix,
    /// scrubbed when configured).
    pub fn record_outbound_datagram(
        &mut self,
        ts_us: u64,
        src_id: u32,
        dst_id: u32,
        ecn: Option<EcnCodepoint>,
        bytes: &[u8],
    ) {
        let prefix_len = bytes.len().min(self.config.max_header_prefix);
        let mut prefix = bytes[..prefix_len].to_vec();
        if self.config.scrub_payloads {
            scrub_datagram_payload(&mut prefix);
        }
        let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
        self.push_prepared(FlightRecord::OutboundDatagram {
            ts_us,
            src_id,
            dst_id,
            ecn,
            len,
            header_prefix: prefix,
        });
    }

    /// Records an application API call. Signaling/SDP calls are pinned in the protected prefix
    /// whenever the byte budget allows.
    pub fn record_api_call(&mut self, ts_us: u64, kind: ApiCallKind) {
        self.record(FlightRecord::ApiCall { ts_us, kind });
    }

    /// Records a bandwidth-estimation / congestion-control telemetry sample.
    pub fn record_bwe_sample(
        &mut self,
        ts_us: u64,
        target_bps: u64,
        rtt_us: u64,
        loss_fraction_q8: u8,
        ecn_ce_count: u32,
    ) {
        self.record(FlightRecord::BweSample {
            ts_us,
            target_bps,
            rtt_us,
            loss_fraction_q8,
            ecn_ce_count,
        });
    }

    /// Records a protocol or application state marker.
    pub fn record_state_marker(
        &mut self,
        ts_us: u64,
        category: impl Into<String>,
        detail: impl Into<String>,
    ) {
        self.record(FlightRecord::StateMarker {
            ts_us,
            category: category.into(),
            detail: detail.into(),
        });
    }

    /// Records any [`FlightRecord`], applying payload scrubbing, pinning rules, and ring-buffer
    /// eviction to enforce `used_bytes() <= config.max_bytes`.
    pub fn record(&mut self, mut record: FlightRecord) {
        if self.config.scrub_payloads {
            match &mut record {
                FlightRecord::InboundDatagram { bytes, .. } => scrub_datagram_payload(bytes),
                FlightRecord::OutboundDatagram { header_prefix, .. } => {
                    if header_prefix.len() > self.config.max_header_prefix {
                        header_prefix.truncate(self.config.max_header_prefix);
                    }
                    scrub_datagram_payload(header_prefix);
                }
                _ => {}
            }
        } else if let FlightRecord::OutboundDatagram { header_prefix, .. } = &mut record
            && header_prefix.len() > self.config.max_header_prefix
        {
            header_prefix.truncate(self.config.max_header_prefix);
        }
        self.push_prepared(record);
    }

    fn push_prepared(&mut self, record: FlightRecord) {
        let stored = StoredRecord::new(record);
        let rec_size = stored.encoded_size;
        match &stored.record {
            FlightRecord::SessionHeader(_) => {
                // Enforce used_bytes() <= config.max_bytes strictly even for SessionHeader.
                // If SessionHeader alone exceeds the configured budget, drop it and count it
                // as evicted rather than violating the memory invariant.
                if rec_size > self.config.max_bytes {
                    self.evicted_records = self.evicted_records.saturating_add(1);
                    self.evicted_bytes = self.evicted_bytes.saturating_add(rec_size as u64);
                    return;
                }

                // Compute bytes held by non-header pinned records.
                let has_existing_header = matches!(
                    self.pinned.first().map(|s| &s.record),
                    Some(FlightRecord::SessionHeader(_))
                );
                let existing_header_size = if has_existing_header {
                    self.pinned[0].encoded_size
                } else {
                    0
                };
                let mut non_header_pinned_bytes =
                    self.pinned_bytes.saturating_sub(existing_header_size);

                // If adding/growing SessionHeader would exceed max_bytes alongside other pinned
                // records, evict newest non-header pinned records first so SessionHeader remains
                // pinned at index 0 while maintaining pinned_bytes <= config.max_bytes.
                let header_floor = usize::from(has_existing_header);
                while non_header_pinned_bytes.saturating_add(rec_size) > self.config.max_bytes
                    && self.pinned.len() > header_floor
                {
                    if let Some(evicted) = self.pinned.pop() {
                        non_header_pinned_bytes =
                            non_header_pinned_bytes.saturating_sub(evicted.encoded_size);
                        self.pinned_bytes = self.pinned_bytes.saturating_sub(evicted.encoded_size);
                        self.evicted_records = self.evicted_records.saturating_add(1);
                        self.evicted_bytes = self
                            .evicted_bytes
                            .saturating_add(evicted.encoded_size as u64);
                    }
                }

                // Replace or insert SessionHeader at index 0.
                if has_existing_header {
                    self.pinned_bytes = self.pinned_bytes.saturating_sub(existing_header_size);
                    self.pinned[0] = stored;
                } else {
                    self.pinned.insert(0, stored);
                }
                self.pinned_bytes = self.pinned_bytes.saturating_add(rec_size);
                self.evict_rolling_to_budget(0);
                debug_assert_eq!(
                    self.pinned_bytes,
                    self.pinned.iter().map(|s| s.encoded_size).sum::<usize>()
                );
                debug_assert!(self.used_bytes() <= self.config.max_bytes);
                return;
            }
            FlightRecord::ApiCall { kind, .. }
                if kind.is_pinned_signaling()
                    && self.pinned_bytes.saturating_add(rec_size) <= self.config.max_bytes =>
            {
                self.evict_rolling_to_budget(rec_size);
                self.pinned.push(stored);
                self.pinned_bytes = self.pinned_bytes.saturating_add(rec_size);
                debug_assert!(self.used_bytes() <= self.config.max_bytes);
                return;
            }
            _ => {}
        }

        // Rolling record: must fit alongside pinned prefix within max_bytes.
        if self.pinned_bytes.saturating_add(rec_size) > self.config.max_bytes {
            self.evicted_records = self.evicted_records.saturating_add(1);
            self.evicted_bytes = self.evicted_bytes.saturating_add(rec_size as u64);
            return;
        }
        self.evict_rolling_to_budget(rec_size);
        self.rolling.push_back(stored);
        self.rolling_bytes = self.rolling_bytes.saturating_add(rec_size);
        debug_assert_eq!(
            self.rolling_bytes,
            self.rolling.iter().map(|s| s.encoded_size).sum::<usize>()
        );
        debug_assert!(self.used_bytes() <= self.config.max_bytes);
    }

    fn evict_rolling_to_budget(&mut self, incoming_bytes: usize) {
        while self
            .pinned_bytes
            .saturating_add(self.rolling_bytes)
            .saturating_add(incoming_bytes)
            > self.config.max_bytes
        {
            let Some(evicted) = self.rolling.pop_front() else {
                break;
            };
            let sz = evicted.encoded_size;
            self.rolling_bytes = self.rolling_bytes.saturating_sub(sz);
            self.evicted_records = self.evicted_records.saturating_add(1);
            self.evicted_bytes = self.evicted_bytes.saturating_add(sz as u64);
        }
    }

    /// Total serialized record bytes currently retained (`pinned_bytes() + rolling_bytes()`).
    pub fn used_bytes(&self) -> usize {
        self.pinned_bytes + self.rolling_bytes
    }

    /// Bytes occupied by the pinned prefix (`SessionHeader` + initial signaling).
    pub fn pinned_bytes(&self) -> usize {
        self.pinned_bytes
    }

    /// Bytes occupied by the rolling ring buffer.
    pub fn rolling_bytes(&self) -> usize {
        self.rolling_bytes
    }

    /// Configured maximum byte budget.
    pub fn max_bytes(&self) -> usize {
        self.config.max_bytes
    }

    /// Number of pinned records currently retained.
    pub fn pinned_len(&self) -> usize {
        self.pinned.len()
    }

    /// Number of rolling records currently retained.
    pub fn rolling_len(&self) -> usize {
        self.rolling.len()
    }

    /// Total records currently retained (pinned + rolling).
    pub fn len(&self) -> usize {
        self.pinned.len() + self.rolling.len()
    }

    /// Returns `true` when no records have been recorded yet.
    pub fn is_empty(&self) -> bool {
        self.pinned.is_empty() && self.rolling.is_empty()
    }

    /// Total number of rolling records evicted due to ring-buffer wraparound.
    pub fn evicted_records(&self) -> u64 {
        self.evicted_records
    }

    /// Total serialized bytes evicted from the ring buffer.
    pub fn evicted_bytes(&self) -> u64 {
        self.evicted_bytes
    }

    /// Captures an immutable [`FlightTrace`] snapshot of the current recorder state without
    /// draining the ring buffer.
    pub fn snapshot(&self) -> FlightTrace {
        let mut records = Vec::with_capacity(self.len());
        records.extend(self.pinned.iter().map(|s| s.record.clone()));
        records.extend(self.rolling.iter().map(|s| s.record.clone()));
        FlightTrace {
            scrubbed: self.config.scrub_payloads,
            pinned_count: self.pinned.len(),
            evicted_records: self.evicted_records,
            evicted_bytes: self.evicted_bytes,
            records,
        }
    }

    /// Encodes a snapshot of the current recorder state into binary `RTCIFLT1` bytes.
    pub fn encode(&self) -> Vec<u8> {
        self.snapshot().encode()
    }
}

/// Decoded or snapshotted flight-recorder trace (`.rtciflt`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlightTrace {
    scrubbed: bool,
    pinned_count: usize,
    evicted_records: u64,
    evicted_bytes: u64,
    records: Vec<FlightRecord>,
}

impl FlightTrace {
    /// Returns the pinned [`SessionHeader`], if present.
    pub fn header(&self) -> Option<&SessionHeader> {
        self.records.iter().find_map(|r| match r {
            FlightRecord::SessionHeader(h) => Some(h),
            _ => None,
        })
    }

    /// Whether datagram payloads in this trace were scrubbed during recording.
    pub fn scrubbed(&self) -> bool {
        self.scrubbed
    }

    /// Number of pinned prefix records at the start of [`Self::records`].
    pub fn pinned_count(&self) -> usize {
        self.pinned_count
    }

    /// Slice of pinned prefix records (`SessionHeader` + pinned signaling/SDP records).
    pub fn pinned_records(&self) -> &[FlightRecord] {
        let end = self.pinned_count.min(self.records.len());
        &self.records[..end]
    }

    /// Slice of rolling ring-buffer records following the pinned prefix.
    pub fn rolling_records(&self) -> &[FlightRecord] {
        let start = self.pinned_count.min(self.records.len());
        &self.records[start..]
    }

    /// All records in storage order (pinned prefix followed by rolling ring).
    pub fn records(&self) -> &[FlightRecord] {
        &self.records
    }

    /// Number of rolling records evicted before this trace was snapshotted.
    pub fn evicted_records(&self) -> u64 {
        self.evicted_records
    }

    /// Number of rolling bytes evicted before this trace was snapshotted.
    pub fn evicted_bytes(&self) -> u64 {
        self.evicted_bytes
    }

    /// Encodes the trace into the `RTCIFLT1` binary format with a trailing CRC-32 checksum.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(TRACE_HEADER_LEN + TRACE_FOOTER_LEN);
        out.extend_from_slice(&FLIGHT_RECORD_MAGIC);
        out.extend_from_slice(&FLIGHT_RECORD_VERSION.to_be_bytes());
        let flags: u16 = if self.scrubbed { FLAG_SCRUBBED } else { 0 };
        out.extend_from_slice(&flags.to_be_bytes());
        let pinned_count = u32::try_from(self.pinned_count.min(self.records.len())).unwrap_or(0);
        let record_count = u32::try_from(self.records.len()).unwrap_or(u32::MAX);
        out.extend_from_slice(&pinned_count.to_be_bytes());
        out.extend_from_slice(&record_count.to_be_bytes());
        out.extend_from_slice(&self.evicted_records.to_be_bytes());
        out.extend_from_slice(&self.evicted_bytes.to_be_bytes());
        for record in &self.records {
            record.encode_into(&mut out);
        }
        let checksum = crc32_ieee(&out);
        out.extend_from_slice(&checksum.to_be_bytes());
        out
    }

    /// Decodes and integrity-checks a binary `RTCIFLT1` trace.
    pub fn decode(input: &[u8]) -> Result<Self, FlightRecorderError> {
        if input.len() < FLIGHT_RECORD_MAGIC.len()
            || input[..FLIGHT_RECORD_MAGIC.len()] != FLIGHT_RECORD_MAGIC
        {
            return Err(FlightRecorderError::NotAFlightTrace);
        }
        if input.len() < TRACE_HEADER_LEN + TRACE_FOOTER_LEN {
            return Err(FlightRecorderError::Truncated);
        }
        let version = u16::from_be_bytes([input[8], input[9]]);
        if version != FLIGHT_RECORD_VERSION {
            return Err(FlightRecorderError::UnsupportedVersion(version));
        }

        // Verify IEEE CRC-32 footer before parsing body records.
        let payload_end = input.len() - TRACE_FOOTER_LEN;
        let expected_crc = u32::from_be_bytes([
            input[payload_end],
            input[payload_end + 1],
            input[payload_end + 2],
            input[payload_end + 3],
        ]);
        let actual_crc = crc32_ieee(&input[..payload_end]);
        if actual_crc != expected_crc {
            return Err(FlightRecorderError::ChecksumMismatch {
                expected: expected_crc,
                actual: actual_crc,
            });
        }

        let flags = u16::from_be_bytes([input[10], input[11]]);
        let pinned_count =
            u32::from_be_bytes([input[12], input[13], input[14], input[15]]) as usize;
        let record_count =
            u32::from_be_bytes([input[16], input[17], input[18], input[19]]) as usize;
        if pinned_count > record_count {
            return Err(FlightRecorderError::Malformed(
                "pinned_count exceeds record_count",
            ));
        }
        let mut evicted_records_bytes = [0u8; 8];
        evicted_records_bytes.copy_from_slice(&input[20..28]);
        let evicted_records = u64::from_be_bytes(evicted_records_bytes);
        let mut evicted_bytes_raw = [0u8; 8];
        evicted_bytes_raw.copy_from_slice(&input[28..36]);
        let evicted_bytes = u64::from_be_bytes(evicted_bytes_raw);

        let mut cursor = &input[TRACE_HEADER_LEN..payload_end];
        let mut records = Vec::with_capacity(record_count.min(4096));
        for _ in 0..record_count {
            records.push(FlightRecord::decode_from(&mut cursor)?);
        }
        if !cursor.is_empty() {
            return Err(FlightRecorderError::Malformed(
                "trailing bytes after records",
            ));
        }

        Ok(Self {
            scrubbed: (flags & FLAG_SCRUBBED) != 0,
            pinned_count,
            evicted_records,
            evicted_bytes,
            records,
        })
    }
}

/// Errors returned when decoding a `.rtciflt` binary trace.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FlightRecorderError {
    /// Input does not begin with [`FLIGHT_RECORD_MAGIC`] (`RTCIFLT1`).
    NotAFlightTrace,
    /// Trace format version is unsupported.
    UnsupportedVersion(u16),
    /// Input ended before the header, footer, or a record completed.
    Truncated,
    /// Trailing IEEE CRC-32 checksum did not match the trace payload.
    ChecksumMismatch {
        /// Checksum stored in the trace footer.
        expected: u32,
        /// Checksum computed over the payload bytes.
        actual: u32,
    },
    /// A record field held an invalid or inconsistent value.
    Malformed(&'static str),
}

impl fmt::Display for FlightRecorderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAFlightTrace => write!(f, "not an rtci flight trace (missing RTCIFLT1 magic)"),
            Self::UnsupportedVersion(v) => {
                write!(f, "flight trace format version {v} is not supported")
            }
            Self::Truncated => write!(f, "flight trace is truncated"),
            Self::ChecksumMismatch { expected, actual } => write!(
                f,
                "flight trace checksum mismatch (expected 0x{expected:08x}, computed 0x{actual:08x})"
            ),
            Self::Malformed(what) => write!(f, "malformed flight trace field: {what}"),
        }
    }
}

impl std::error::Error for FlightRecorderError {}

/// A state transition recorded in a [`FlightSummary`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateTransition {
    /// Timestamp in microseconds since start.
    pub ts_us: u64,
    /// State category (e.g. `"ice"`, `"dtls"`, `"connection"`).
    pub category: String,
    /// New state value or detail.
    pub detail: String,
}

/// Kind of anomaly detected automatically by [`FlightReplayer::summary`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FlightAnomalyKind {
    /// Target bitrate collapsed sharply (`>= 50%` drop between samples).
    BweCollapse {
        /// Prior target bitrate in bits per second.
        from_bps: u64,
        /// Collapsed target bitrate in bits per second.
        to_bps: u64,
        /// Percentage drop (`50..=100`).
        drop_percent: u8,
    },
    /// Prolonged silence between consecutive datagrams (`>= 2_000_000` us).
    ProlongedPacketGap {
        /// Gap duration in microseconds.
        gap_us: u64,
        /// `true` for inbound datagram stream, `false` for outbound.
        inbound: bool,
    },
    /// ICE or connection entered a `disconnected` or `failed` state.
    IceDisconnect {
        /// Category of the marker.
        category: String,
        /// Recorded state detail.
        detail: String,
    },
    /// BWE sample reported severe packet loss (`>= 10%`, i.e. `loss_fraction_q8 >= 26`).
    HighPacketLoss {
        /// RFC 3550 Q0.8 loss fraction.
        loss_fraction_q8: u8,
    },
    /// Sharp ECN-CE congestion burst (`>= 10` CE marks in one sample interval).
    EcnCongestionBurst {
        /// ECN-CE mark count observed in the sample.
        ce_count: u32,
    },
    /// Ring buffer evicted older rolling records before snapshot.
    EvictedRecords {
        /// Count of evicted records.
        count: u64,
    },
}

/// Timestamped anomaly surfaced in [`FlightSummary::anomalies`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlightAnomaly {
    /// Microseconds since recording start when the anomaly occurred.
    pub ts_us: u64,
    /// Classification and parameters of the anomaly.
    pub kind: FlightAnomalyKind,
}

impl fmt::Display for FlightAnomaly {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let secs = self.ts_us / 1_000_000;
        let micros = self.ts_us % 1_000_000;
        write!(f, "{secs:>6}.{micros:06} ")?;
        match &self.kind {
            FlightAnomalyKind::BweCollapse {
                from_bps,
                to_bps,
                drop_percent,
            } => write!(
                f,
                "BWE collapse: {from_bps} bps -> {to_bps} bps (-{drop_percent}%)"
            ),
            FlightAnomalyKind::ProlongedPacketGap { gap_us, inbound } => write!(
                f,
                "prolonged {} packet gap: {:.3} s",
                if *inbound { "inbound" } else { "outbound" },
                *gap_us as f64 / 1_000_000.0
            ),
            FlightAnomalyKind::IceDisconnect { category, detail } => {
                write!(f, "ICE/connection disruption: {category}={detail}")
            }
            FlightAnomalyKind::HighPacketLoss { loss_fraction_q8 } => write!(
                f,
                "high packet loss: {:.1}% (q8={loss_fraction_q8})",
                f64::from(*loss_fraction_q8) * 100.0 / 256.0
            ),
            FlightAnomalyKind::EcnCongestionBurst { ce_count } => {
                write!(f, "ECN-CE congestion burst: {ce_count} marks")
            }
            FlightAnomalyKind::EvictedRecords { count } => {
                write!(f, "ring buffer evicted {count} earlier records")
            }
        }
    }
}

/// Aggregate diagnostics, BWE statistics, state timeline, and detected anomalies for a trace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlightSummary {
    /// Pinned session header, if recorded.
    pub header: Option<SessionHeader>,
    /// Total records present in the trace.
    pub total_records: usize,
    /// Number of pinned prefix records.
    pub pinned_records: usize,
    /// Number of rolling records evicted before snapshot.
    pub evicted_records: u64,
    /// Whether datagram payloads were scrubbed.
    pub scrubbed: bool,
    /// Span from timestamp `0` to the latest record timestamp, in microseconds.
    pub duration_us: u64,
    /// Count of inbound datagrams in the trace.
    pub inbound_datagrams: u64,
    /// Sum of inbound datagram lengths in bytes.
    pub inbound_bytes: u64,
    /// Count of outbound datagrams in the trace.
    pub outbound_datagrams: u64,
    /// Sum of outbound datagram lengths in bytes.
    pub outbound_bytes: u64,
    /// Count of recorded API calls.
    pub api_calls: u64,
    /// Count of BWE telemetry samples.
    pub bwe_samples: u64,
    /// Minimum observed target bitrate (bps).
    pub bwe_min_bps: Option<u64>,
    /// Median (p50) observed target bitrate (bps).
    pub bwe_p50_bps: Option<u64>,
    /// Maximum observed target bitrate (bps).
    pub bwe_max_bps: Option<u64>,
    /// Minimum observed RTT (microseconds).
    pub rtt_min_us: Option<u64>,
    /// Median (p50) observed RTT (microseconds).
    pub rtt_p50_us: Option<u64>,
    /// Maximum observed RTT (microseconds).
    pub rtt_max_us: Option<u64>,
    /// Total ECN-CE marks summed across BWE samples.
    pub total_ecn_ce: u64,
    /// Chronological state transitions from [`FlightRecord::StateMarker`] records.
    pub state_transitions: Vec<StateTransition>,
    /// Automatically detected anomalies in chronological order.
    pub anomalies: Vec<FlightAnomaly>,
}

impl fmt::Display for FlightSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "# rtci flight trace summary (RTCIFLT1)")?;
        if let Some(h) = &self.header {
            writeln!(
                f,
                "session: role={} seed={} profile={:?} created_unix_ms={}",
                h.role, h.seed, h.profile, h.created_unix_ms
            )?;
        }
        writeln!(
            f,
            "records: {} total ({} pinned, {} evicted) scrubbed={} duration={:.3}s",
            self.total_records,
            self.pinned_records,
            self.evicted_records,
            self.scrubbed,
            self.duration_us as f64 / 1_000_000.0
        )?;
        writeln!(
            f,
            "datagrams: inbound={} ({} B) outbound={} ({} B) api_calls={}",
            self.inbound_datagrams,
            self.inbound_bytes,
            self.outbound_datagrams,
            self.outbound_bytes,
            self.api_calls
        )?;
        if self.bwe_samples > 0 {
            writeln!(
                f,
                "bwe ({} samples): min={} p50={} max={} bps | rtt: min={} p50={} max={} us | ecn_ce={}",
                self.bwe_samples,
                self.bwe_min_bps.unwrap_or(0),
                self.bwe_p50_bps.unwrap_or(0),
                self.bwe_max_bps.unwrap_or(0),
                self.rtt_min_us.unwrap_or(0),
                self.rtt_p50_us.unwrap_or(0),
                self.rtt_max_us.unwrap_or(0),
                self.total_ecn_ce
            )?;
        }
        if !self.state_transitions.is_empty() {
            writeln!(f, "state transitions ({}):", self.state_transitions.len())?;
            for st in &self.state_transitions {
                let secs = st.ts_us / 1_000_000;
                let micros = st.ts_us % 1_000_000;
                writeln!(f, "  {secs:>6}.{micros:06} {}: {}", st.category, st.detail)?;
            }
        }
        if !self.anomalies.is_empty() {
            writeln!(f, "anomalies ({}):", self.anomalies.len())?;
            for a in &self.anomalies {
                writeln!(f, "  ! {a}")?;
            }
        } else {
            writeln!(f, "anomalies: none detected")?;
        }
        Ok(())
    }
}

/// Options controlling [`FlightReplayer::replay_into_peer_connection`].
#[derive(Debug, Clone)]
pub struct ReplayOptions {
    /// Optional mapping from recorded opaque `src_id` / `dst_id` values to concrete socket
    /// addresses for inbound datagrams. Unmapped ids fall back to deterministic RFC 5737
    /// documentation addresses (`192.0.2.1` / `198.51.100.1`).
    pub endpoints: HashMap<u32, SocketAddr>,
    /// Stop replaying on the first error returned by [`RTCPeerConnection`]. When `false`,
    /// errors are recorded in [`ReplayReport::errors`] and replay continues.
    pub stop_on_error: bool,
    /// Optional cap on the number of recorded events replayed.
    pub max_events: Option<usize>,
    /// When `true` (default), if replaying `SetLocalDescription` with the recorded SDP is
    /// rejected because the fresh replay `RTCPeerConnection` generated different ephemeral
    /// credentials/fingerprint in the preceding `CreateOffer`/`CreateAnswer`, fall back to
    /// applying the description returned by that `CreateOffer`/`CreateAnswer`.
    pub adapt_local_description: bool,
}

impl Default for ReplayOptions {
    fn default() -> Self {
        Self {
            endpoints: HashMap::new(),
            stop_on_error: false,
            max_events: None,
            adapt_local_description: true,
        }
    }
}

/// An error encountered while replaying one record into an [`RTCPeerConnection`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayStepError {
    /// Index of the step in chronological playback order.
    pub step_index: usize,
    /// Timestamp of the record in microseconds.
    pub ts_us: u64,
    /// Human-readable description of the error.
    pub message: String,
}

/// Outcome of replaying a [`FlightTrace`] into an [`RTCPeerConnection`].
#[derive(Debug)]
pub struct ReplayReport {
    /// Total recorded events processed during replay.
    pub events_replayed: usize,
    /// API calls fed into the connection.
    pub api_calls_replayed: usize,
    /// Inbound datagrams fed into `handle_read`.
    pub inbound_datagrams_replayed: usize,
    /// Timer ticks fired via `handle_timeout`.
    pub timeouts_handled: usize,
    /// Outbound datagrams drained from `poll_write`.
    pub outbound_datagrams_emitted: usize,
    /// All [`RTCPeerConnectionEvent`]s emitted by the connection during replay.
    pub emitted_events: Vec<(u64, RTCPeerConnectionEvent)>,
    /// Final signaling state of the peer connection after replay.
    pub final_signaling_state: RTCSignalingState,
    /// Final ICE connection state of the peer connection after replay.
    pub final_ice_connection_state: RTCIceConnectionState,
    /// Final aggregate peer connection state after replay.
    pub final_connection_state: RTCPeerConnectionState,
    /// Any per-step errors encountered during replay.
    pub errors: Vec<ReplayStepError>,
}

/// Deterministic offline replayer and analyzer for `.rtciflt` flight traces.
#[derive(Debug, Clone)]
pub struct FlightReplayer {
    trace: FlightTrace,
    /// Indices into `trace.records` sorted stably in chronological order (`SessionHeader` first,
    /// then ascending `ts_us`).
    order: Vec<usize>,
    cursor: usize,
}

impl FlightReplayer {
    /// Builds a replayer for `trace` with chronological playback order.
    pub fn new(trace: FlightTrace) -> Self {
        let mut order: Vec<usize> = (0..trace.records.len()).collect();
        order.sort_by_key(|&idx| {
            let rec = &trace.records[idx];
            let is_header = !matches!(rec, FlightRecord::SessionHeader(_));
            (is_header, rec.ts_us(), idx)
        });
        Self {
            trace,
            order,
            cursor: 0,
        }
    }

    /// Decodes a binary `.rtciflt` buffer and constructs a replayer.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, FlightRecorderError> {
        Ok(Self::new(FlightTrace::decode(bytes)?))
    }

    /// Returns the underlying [`FlightTrace`].
    pub fn trace(&self) -> &FlightTrace {
        &self.trace
    }

    /// Advances the deterministic playback cursor and returns the next chronological record.
    pub fn next_event(&mut self) -> Option<&FlightRecord> {
        let idx = *self.order.get(self.cursor)?;
        self.cursor += 1;
        self.trace.records.get(idx)
    }

    /// Peeks at the next chronological record without advancing the cursor.
    pub fn peek_event(&self) -> Option<&FlightRecord> {
        let idx = *self.order.get(self.cursor)?;
        self.trace.records.get(idx)
    }

    /// Resets playback to the beginning of the trace.
    pub fn reset(&mut self) {
        self.cursor = 0;
    }

    /// Current playback cursor index.
    pub fn position(&self) -> usize {
        self.cursor
    }

    /// Number of chronological records remaining from the current cursor.
    pub fn remaining(&self) -> usize {
        self.order.len().saturating_sub(self.cursor)
    }

    /// Returns all chronological records whose timestamp falls within `window` (e.g.
    /// `start_us..end_us` or `start_us..=end_us`).
    pub fn events_in_window(&self, window: impl RangeBounds<u64>) -> Vec<&FlightRecord> {
        self.order
            .iter()
            .filter_map(|&idx| {
                let rec = &self.trace.records[idx];
                if in_bounds(rec.ts_us(), &window) {
                    Some(rec)
                } else {
                    None
                }
            })
            .collect()
    }

    /// Computes aggregate statistics, BWE/RTT percentiles, state transitions, and automatic
    /// anomaly detection over the trace.
    pub fn summary(&self) -> FlightSummary {
        const PROLONGED_GAP_US: u64 = 2_000_000;
        const HIGH_LOSS_Q8: u8 = 26; // ~10%
        const ECN_BURST_THRESHOLD: u32 = 10;

        let mut duration_us = 0u64;
        let mut inbound_datagrams = 0u64;
        let mut inbound_bytes = 0u64;
        let mut outbound_datagrams = 0u64;
        let mut outbound_bytes = 0u64;
        let mut api_calls = 0u64;
        let mut bwe_bps = Vec::new();
        let mut rtt_us_samples = Vec::new();
        let mut total_ecn_ce = 0u64;
        let mut state_transitions = Vec::new();
        let mut anomalies = Vec::new();

        if self.trace.evicted_records > 0 {
            anomalies.push(FlightAnomaly {
                ts_us: 0,
                kind: FlightAnomalyKind::EvictedRecords {
                    count: self.trace.evicted_records,
                },
            });
        }

        let mut last_in_ts: Option<u64> = None;
        let mut last_out_ts: Option<u64> = None;
        let mut prev_bwe_bps: Option<u64> = None;

        for &idx in &self.order {
            let rec = &self.trace.records[idx];
            duration_us = duration_us.max(rec.ts_us());
            match rec {
                FlightRecord::SessionHeader(_) => {}
                FlightRecord::InboundDatagram { ts_us, bytes, .. } => {
                    inbound_datagrams += 1;
                    inbound_bytes += bytes.len() as u64;
                    if let Some(prev) = last_in_ts {
                        let gap = ts_us.saturating_sub(prev);
                        if gap >= PROLONGED_GAP_US {
                            anomalies.push(FlightAnomaly {
                                ts_us: *ts_us,
                                kind: FlightAnomalyKind::ProlongedPacketGap {
                                    gap_us: gap,
                                    inbound: true,
                                },
                            });
                        }
                    }
                    last_in_ts = Some(*ts_us);
                }
                FlightRecord::OutboundDatagram { ts_us, len, .. } => {
                    outbound_datagrams += 1;
                    outbound_bytes += u64::from(*len);
                    if let Some(prev) = last_out_ts {
                        let gap = ts_us.saturating_sub(prev);
                        if gap >= PROLONGED_GAP_US {
                            anomalies.push(FlightAnomaly {
                                ts_us: *ts_us,
                                kind: FlightAnomalyKind::ProlongedPacketGap {
                                    gap_us: gap,
                                    inbound: false,
                                },
                            });
                        }
                    }
                    last_out_ts = Some(*ts_us);
                }
                FlightRecord::ApiCall { .. } => {
                    api_calls += 1;
                }
                FlightRecord::BweSample {
                    ts_us,
                    target_bps,
                    rtt_us,
                    loss_fraction_q8,
                    ecn_ce_count,
                } => {
                    bwe_bps.push(*target_bps);
                    rtt_us_samples.push(*rtt_us);
                    total_ecn_ce += u64::from(*ecn_ce_count);

                    if let Some(prev) = prev_bwe_bps
                        && prev > 0
                        && *target_bps < prev
                    {
                        let drop_pct = (((prev - *target_bps) as u128 * 100) / prev as u128) as u8;
                        if drop_pct >= 50 {
                            anomalies.push(FlightAnomaly {
                                ts_us: *ts_us,
                                kind: FlightAnomalyKind::BweCollapse {
                                    from_bps: prev,
                                    to_bps: *target_bps,
                                    drop_percent: drop_pct,
                                },
                            });
                        }
                    }
                    prev_bwe_bps = Some(*target_bps);

                    if *loss_fraction_q8 >= HIGH_LOSS_Q8 {
                        anomalies.push(FlightAnomaly {
                            ts_us: *ts_us,
                            kind: FlightAnomalyKind::HighPacketLoss {
                                loss_fraction_q8: *loss_fraction_q8,
                            },
                        });
                    }
                    if *ecn_ce_count >= ECN_BURST_THRESHOLD {
                        anomalies.push(FlightAnomaly {
                            ts_us: *ts_us,
                            kind: FlightAnomalyKind::EcnCongestionBurst {
                                ce_count: *ecn_ce_count,
                            },
                        });
                    }
                }
                FlightRecord::StateMarker {
                    ts_us,
                    category,
                    detail,
                } => {
                    state_transitions.push(StateTransition {
                        ts_us: *ts_us,
                        category: category.clone(),
                        detail: detail.clone(),
                    });
                    let cat_lower = category.to_ascii_lowercase();
                    let detail_lower = detail.to_ascii_lowercase();
                    if (cat_lower.contains("ice") || cat_lower.contains("connection"))
                        && (detail_lower.contains("disconnected")
                            || detail_lower.contains("failed"))
                    {
                        anomalies.push(FlightAnomaly {
                            ts_us: *ts_us,
                            kind: FlightAnomalyKind::IceDisconnect {
                                category: category.clone(),
                                detail: detail.clone(),
                            },
                        });
                    }
                }
            }
        }

        let (bwe_min_bps, bwe_p50_bps, bwe_max_bps) = min_p50_max(&mut bwe_bps);
        let (rtt_min_us, rtt_p50_us, rtt_max_us) = min_p50_max(&mut rtt_us_samples);

        FlightSummary {
            header: self.trace.header().cloned(),
            total_records: self.trace.records.len(),
            pinned_records: self.trace.pinned_count,
            evicted_records: self.trace.evicted_records,
            scrubbed: self.trace.scrubbed,
            duration_us,
            inbound_datagrams,
            inbound_bytes,
            outbound_datagrams,
            outbound_bytes,
            api_calls,
            bwe_samples: bwe_bps.len() as u64,
            bwe_min_bps,
            bwe_p50_bps,
            bwe_max_bps,
            rtt_min_us,
            rtt_p50_us,
            rtt_max_us,
            total_ecn_ce,
            state_transitions,
            anomalies,
        }
    }

    /// Replays recorded API calls and inbound datagrams into `pc` at their exact recorded
    /// microsecond offsets relative to `start`, advancing sans-I/O protocol timers
    /// deterministically between events.
    pub fn replay_into_peer_connection(
        &self,
        pc: &mut RTCPeerConnection,
        start: Instant,
        options: &ReplayOptions,
    ) -> ReplayReport {
        let mut events_replayed = 0usize;
        let mut api_calls_replayed = 0usize;
        let mut inbound_datagrams_replayed = 0usize;
        let mut timeouts_handled = 0usize;
        let mut outbound_datagrams_emitted = 0usize;
        let mut emitted_events = Vec::new();
        let mut errors = Vec::new();
        let mut last_created_offer = false;
        let mut last_created_answer = false;
        let mut last_created_desc: Option<RTCSessionDescription> = None;
        let mut current_time = start;

        for (step_index, &idx) in self.order.iter().enumerate() {
            if let Some(max) = options.max_events
                && events_replayed >= max
            {
                break;
            }
            let rec = &self.trace.records[idx];
            let ts_us = rec.ts_us();
            let event_time = start + Duration::from_micros(ts_us);

            // Advance any protocol deadlines due up to `event_time` in deterministic order.
            const MAX_TIMERS_PER_STEP: usize = 64;
            let mut timers_here = 0usize;
            while timers_here < MAX_TIMERS_PER_STEP {
                let Some(deadline) = pc.poll_timeout() else {
                    break;
                };
                if deadline > event_time {
                    break;
                }
                let tick = if deadline < current_time {
                    current_time
                } else {
                    deadline
                };
                current_time = tick;
                timers_here += 1;
                timeouts_handled += 1;
                if let Err(err) = pc.handle_timeout(tick) {
                    errors.push(ReplayStepError {
                        step_index,
                        ts_us: tick.saturating_duration_since(start).as_micros() as u64,
                        message: format!("handle_timeout: {err}"),
                    });
                    if options.stop_on_error {
                        return finish_replay(
                            pc,
                            events_replayed,
                            api_calls_replayed,
                            inbound_datagrams_replayed,
                            timeouts_handled,
                            outbound_datagrams_emitted,
                            emitted_events,
                            errors,
                        );
                    }
                    break;
                }
                drain_pc(
                    pc,
                    tick.saturating_duration_since(start).as_micros() as u64,
                    &mut emitted_events,
                    &mut outbound_datagrams_emitted,
                );
            }

            if event_time > current_time {
                current_time = event_time;
            }

            let step_result: Result<(), String> = match rec {
                FlightRecord::SessionHeader(_)
                | FlightRecord::OutboundDatagram { .. }
                | FlightRecord::BweSample { .. }
                | FlightRecord::StateMarker { .. } => Ok(()),
                FlightRecord::InboundDatagram {
                    src_id,
                    dst_id,
                    ecn,
                    bytes,
                    ..
                } => {
                    inbound_datagrams_replayed += 1;
                    let local_addr = options
                        .endpoints
                        .get(dst_id)
                        .copied()
                        .unwrap_or_else(|| default_local_addr(*dst_id));
                    let peer_addr = options
                        .endpoints
                        .get(src_id)
                        .copied()
                        .unwrap_or_else(|| default_peer_addr(*src_id));
                    let msg = TaggedBytesMut {
                        now: event_time,
                        transport: TransportContext {
                            local_addr,
                            peer_addr,
                            transport_protocol: TransportProtocol::UDP,
                            ecn: *ecn,
                        },
                        message: BytesMut::from(bytes.as_slice()),
                    };
                    pc.handle_read(msg)
                        .map_err(|e| format!("handle_read({} bytes): {e}", bytes.len()))
                }
                FlightRecord::ApiCall { kind, .. } => {
                    api_calls_replayed += 1;
                    match kind {
                        ApiCallKind::CreateOffer => {
                            last_created_offer = true;
                            last_created_answer = false;
                            match pc.create_offer(None) {
                                Ok(desc) => {
                                    last_created_desc = Some(desc);
                                    Ok(())
                                }
                                Err(e) => Err(format!("create_offer: {e}")),
                            }
                        }
                        ApiCallKind::CreateAnswer => {
                            last_created_answer = true;
                            last_created_offer = false;
                            match pc.create_answer(None) {
                                Ok(desc) => {
                                    last_created_desc = Some(desc);
                                    Ok(())
                                }
                                Err(e) => Err(format!("create_answer: {e}")),
                            }
                        }
                        ApiCallKind::SetLocalDescription(sdp) => {
                            let sdp_type = infer_local_sdp_type(
                                pc.signaling_state(),
                                last_created_offer,
                                last_created_answer,
                                sdp,
                            );
                            last_created_offer = false;
                            last_created_answer = false;
                            let fallback = last_created_desc.take();
                            let primary =
                                build_session_description(sdp_type, sdp).and_then(|desc| {
                                    pc.set_local_description(event_time, desc)
                                        .map_err(|e| e.to_string())
                                });
                            match primary {
                                Ok(()) => Ok(()),
                                Err(primary_err) => {
                                    if options.adapt_local_description
                                        && let Some(local_desc) = fallback
                                    {
                                        pc.set_local_description(event_time, local_desc)
                                            .map_err(|e| format!("set_local_description: {e}"))
                                    } else {
                                        Err(format!("set_local_description: {primary_err}"))
                                    }
                                }
                            }
                        }
                        ApiCallKind::SetRemoteDescription(sdp) => {
                            let sdp_type = infer_remote_sdp_type(pc.signaling_state(), sdp);
                            build_session_description(sdp_type, sdp)
                                .and_then(|desc| {
                                    pc.set_remote_description(event_time, desc)
                                        .map_err(|e| e.to_string())
                                })
                                .map_err(|e| format!("set_remote_description: {e}"))
                        }
                        ApiCallKind::AddIceCandidate(cand) => {
                            let init = RTCIceCandidateInit {
                                candidate: cand.clone(),
                                ..Default::default()
                            };
                            pc.add_remote_candidate(init)
                                .map_err(|e| format!("add_remote_candidate: {e}"))
                        }
                        ApiCallKind::RestartIce => {
                            pc.restart_ice();
                            Ok(())
                        }
                        ApiCallKind::DataChannelSend { label, len } => {
                            let channel_id = pc.data_channel_ids().into_iter().find(|&id| {
                                pc.data_channel(id)
                                    .is_some_and(|dc| dc.label() == label.as_str())
                            });
                            if let Some(id) = channel_id {
                                if let Some(mut dc) = pc.data_channel(id) {
                                    let payload = BytesMut::from(vec![0u8; *len].as_slice());
                                    dc.send(event_time, payload)
                                        .map_err(|e| format!("data_channel.send: {e}"))
                                } else {
                                    Ok(())
                                }
                            } else {
                                Ok(())
                            }
                        }
                        ApiCallKind::Close => pc.close().map_err(|e| format!("close: {e}")),
                    }
                }
            };

            events_replayed += 1;
            drain_pc(
                pc,
                ts_us,
                &mut emitted_events,
                &mut outbound_datagrams_emitted,
            );

            if let Err(message) = step_result {
                errors.push(ReplayStepError {
                    step_index,
                    ts_us,
                    message,
                });
                if options.stop_on_error {
                    break;
                }
            }
        }

        finish_replay(
            pc,
            events_replayed,
            api_calls_replayed,
            inbound_datagrams_replayed,
            timeouts_handled,
            outbound_datagrams_emitted,
            emitted_events,
            errors,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn finish_replay(
    pc: &RTCPeerConnection,
    events_replayed: usize,
    api_calls_replayed: usize,
    inbound_datagrams_replayed: usize,
    timeouts_handled: usize,
    outbound_datagrams_emitted: usize,
    emitted_events: Vec<(u64, RTCPeerConnectionEvent)>,
    errors: Vec<ReplayStepError>,
) -> ReplayReport {
    ReplayReport {
        events_replayed,
        api_calls_replayed,
        inbound_datagrams_replayed,
        timeouts_handled,
        outbound_datagrams_emitted,
        emitted_events,
        final_signaling_state: pc.signaling_state(),
        final_ice_connection_state: pc.ice_connection_state(),
        final_connection_state: pc.connection_state(),
        errors,
    }
}

fn drain_pc(
    pc: &mut RTCPeerConnection,
    ts_us: u64,
    emitted_events: &mut Vec<(u64, RTCPeerConnectionEvent)>,
    outbound_datagrams_emitted: &mut usize,
) {
    while pc.poll_write().is_some() {
        *outbound_datagrams_emitted += 1;
    }
    while let Some(ev) = pc.poll_event() {
        emitted_events.push((ts_us, ev));
    }
    while pc.poll_read().is_some() {}
}

fn infer_local_sdp_type(
    state: RTCSignalingState,
    last_created_offer: bool,
    last_created_answer: bool,
    sdp: &str,
) -> RTCSdpType {
    if sdp.is_empty() {
        return RTCSdpType::Rollback;
    }
    if last_created_answer {
        return RTCSdpType::Answer;
    }
    if last_created_offer {
        return RTCSdpType::Offer;
    }
    match state {
        RTCSignalingState::HaveRemoteOffer | RTCSignalingState::HaveLocalPranswer => {
            RTCSdpType::Answer
        }
        _ => RTCSdpType::Offer,
    }
}

fn infer_remote_sdp_type(state: RTCSignalingState, sdp: &str) -> RTCSdpType {
    if sdp.is_empty() {
        return RTCSdpType::Rollback;
    }
    match state {
        RTCSignalingState::HaveLocalOffer | RTCSignalingState::HaveRemotePranswer => {
            RTCSdpType::Answer
        }
        _ => RTCSdpType::Offer,
    }
}

fn build_session_description(
    sdp_type: RTCSdpType,
    sdp: &str,
) -> Result<RTCSessionDescription, String> {
    match sdp_type {
        RTCSdpType::Offer => {
            RTCSessionDescription::offer(sdp.to_owned()).map_err(|e| e.to_string())
        }
        RTCSdpType::Answer => {
            RTCSessionDescription::answer(sdp.to_owned()).map_err(|e| e.to_string())
        }
        RTCSdpType::Pranswer => {
            RTCSessionDescription::pranswer(sdp.to_owned()).map_err(|e| e.to_string())
        }
        RTCSdpType::Rollback => RTCSessionDescription::rollback(if sdp.is_empty() {
            None
        } else {
            Some(sdp.to_owned())
        })
        .map_err(|e| e.to_string()),
        _ => RTCSessionDescription::offer(sdp.to_owned()).map_err(|e| e.to_string()),
    }
}

fn default_local_addr(id: u32) -> SocketAddr {
    let port = 5000u16.saturating_add((id % 50_000) as u16);
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), port)
}

fn default_peer_addr(id: u32) -> SocketAddr {
    let port = 6000u16.saturating_add((id % 50_000) as u16);
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1)), port)
}

fn in_bounds(value: u64, bounds: &impl RangeBounds<u64>) -> bool {
    let start_ok = match bounds.start_bound() {
        Bound::Included(&s) => value >= s,
        Bound::Excluded(&s) => value > s,
        Bound::Unbounded => true,
    };
    let end_ok = match bounds.end_bound() {
        Bound::Included(&e) => value <= e,
        Bound::Excluded(&e) => value < e,
        Bound::Unbounded => true,
    };
    start_ok && end_ok
}

fn min_p50_max(values: &mut [u64]) -> (Option<u64>, Option<u64>, Option<u64>) {
    if values.is_empty() {
        return (None, None, None);
    }
    values.sort_unstable();
    let min = values[0];
    let max = values[values.len() - 1];
    let p50 = values[values.len() / 2];
    (Some(min), Some(p50), Some(max))
}

fn encode_ecn(ecn: Option<EcnCodepoint>) -> u8 {
    match ecn {
        None => 0,
        Some(EcnCodepoint::Ect1) => 0b01,
        Some(EcnCodepoint::Ect0) => 0b10,
        Some(EcnCodepoint::Ce) => 0b11,
    }
}

fn decode_ecn(bits: u8) -> Result<Option<EcnCodepoint>, FlightRecorderError> {
    match bits {
        0 => Ok(None),
        0b01 => Ok(Some(EcnCodepoint::Ect1)),
        0b10 => Ok(Some(EcnCodepoint::Ect0)),
        0b11 => Ok(Some(EcnCodepoint::Ce)),
        _ => Err(FlightRecorderError::Malformed("ecn codepoint")),
    }
}

fn varint_len(mut value: u64) -> usize {
    let mut n = 1usize;
    while value >= 0x80 {
        value >>= 7;
        n += 1;
    }
    n
}

fn put_varint(out: &mut Vec<u8>, mut value: u64) {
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

fn put_str(out: &mut Vec<u8>, value: &str) {
    put_varint(out, value.len() as u64);
    out.extend_from_slice(value.as_bytes());
}

fn put_bytes(out: &mut Vec<u8>, value: &[u8]) {
    put_varint(out, value.len() as u64);
    out.extend_from_slice(value);
}

fn get_slice<'a>(input: &mut &'a [u8], n: usize) -> Result<&'a [u8], FlightRecorderError> {
    if input.len() < n {
        return Err(FlightRecorderError::Truncated);
    }
    let (head, rest) = input.split_at(n);
    *input = rest;
    Ok(head)
}

fn get_u8(input: &mut &[u8]) -> Result<u8, FlightRecorderError> {
    Ok(get_slice(input, 1)?[0])
}

fn get_u64(input: &mut &[u8]) -> Result<u64, FlightRecorderError> {
    let mut buf = [0u8; 8];
    buf.copy_from_slice(get_slice(input, 8)?);
    Ok(u64::from_be_bytes(buf))
}

fn get_varint(input: &mut &[u8]) -> Result<u64, FlightRecorderError> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = get_u8(input)?;
        let bits = u64::from(byte & 0x7f);
        if shift == 63 && bits > 1 {
            return Err(FlightRecorderError::Malformed("varint overflow"));
        }
        value |= bits << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err(FlightRecorderError::Malformed("varint too long"))
}

fn get_str(input: &mut &[u8]) -> Result<String, FlightRecorderError> {
    let len = usize::try_from(get_varint(input)?)
        .map_err(|_| FlightRecorderError::Malformed("string length"))?;
    let bytes = get_slice(input, len)?;
    String::from_utf8(bytes.to_vec())
        .map_err(|_| FlightRecorderError::Malformed("string not utf-8"))
}

fn get_bytes_vec(input: &mut &[u8]) -> Result<Vec<u8>, FlightRecorderError> {
    let len = usize::try_from(get_varint(input)?)
        .map_err(|_| FlightRecorderError::Malformed("byte slice length"))?;
    Ok(get_slice(input, len)?.to_vec())
}

/// Pure-Rust IEEE 802.3 CRC-32 (`0xEDB88320`) used for trace integrity verification.
fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffff_u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peer_connection::RTCPeerConnectionBuilder;
    use crate::peer_connection::configuration::media_engine::MediaEngine;

    #[test]
    fn ring_buffer_bounds_memory_and_preserves_pinned_header_and_sdp() {
        let mut recorder = FlightRecorder::with_header(
            FlightRecorderConfig::new(2048),
            SessionHeader {
                seed: 42,
                role: FlightRole::Offerer,
                created_unix_ms: 1_765_100_000_000,
                profile: "chrome".to_owned(),
            },
        );
        recorder.record_api_call(100, ApiCallKind::CreateOffer);
        recorder.record_api_call(
            150,
            ApiCallKind::SetLocalDescription(
                "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\n".to_owned(),
            ),
        );
        recorder.record_api_call(
            200,
            ApiCallKind::SetRemoteDescription(
                "v=0\r\no=- 3 4 IN IP4 127.0.0.1\r\ns=-\r\n".to_owned(),
            ),
        );

        let pinned_before = recorder.pinned_len();
        assert_eq!(pinned_before, 4);

        // Stream 200 datagrams (~24 KiB total) through a 2 KiB ring buffer.
        for i in 0..200u64 {
            let payload = vec![(i & 0xff) as u8; 100];
            recorder.record_inbound_datagram(
                1_000 + i * 20_000,
                1,
                2,
                Some(EcnCodepoint::Ect1),
                &payload,
            );
            assert!(
                recorder.used_bytes() <= recorder.max_bytes(),
                "used {} exceeded max {} at iteration {i}",
                recorder.used_bytes(),
                recorder.max_bytes()
            );
        }

        assert!(recorder.evicted_records() > 150);
        assert_eq!(recorder.pinned_len(), pinned_before);

        let trace = recorder.snapshot();
        assert_eq!(trace.pinned_records().len(), 4);
        assert_eq!(trace.header().unwrap().seed, 42);
        assert!(matches!(
            &trace.pinned_records()[2],
            FlightRecord::ApiCall {
                kind: ApiCallKind::SetLocalDescription(s),
                ..
            } if s.starts_with("v=0")
        ));
        // Rolling buffer should retain only the newest datagrams.
        let oldest_rolling = trace.rolling_records().first().unwrap().ts_us();
        let newest_rolling = trace.rolling_records().last().unwrap().ts_us();
        assert!(oldest_rolling > 1_000, "old datagrams must be evicted");
        assert_eq!(newest_rolling, 1_000 + 199 * 20_000);
    }

    #[test]
    fn payload_scrubbing_preserves_rtp_stun_dtls_rtcp_headers_and_zeroes_media() {
        // 1. RTP packet with 1 CSRC + 1-word (4-byte) header extension + secret media payload.
        let mut rtp = vec![
            0x91, 0x60, 0x00, 0x2a, // V=2, P=0, X=1, CC=1, PT=96, seq=42
            0x00, 0x01, 0x5f, 0x90, // timestamp
            0xde, 0xad, 0xbe, 0xef, // SSRC
            0x11, 0x22, 0x33, 0x44, // CSRC[0]
            0xbe, 0xde, 0x00, 0x01, // ext profile 0xBEDE, length = 1 word (4 bytes)
            0x10, 0xaa, 0xbb, 0x00, // extension data (e.g. TWCC)
            b'S', b'E', b'C', b'R', b'E', b'T', b'!', // media payload
        ];
        let rtp_orig = rtp.clone();
        scrub_datagram_payload(&mut rtp);
        assert_eq!(rtp.len(), rtp_orig.len());
        assert_eq!(&rtp[..24], &rtp_orig[..24], "RTP header + CSRC + ext kept");
        assert!(rtp[24..].iter().all(|&b| b == 0), "media payload zeroed");

        // 2. STUN binding request: 20-byte header preserved, USERNAME attribute zeroed.
        let mut stun = vec![
            0x00, 0x01, 0x00, 0x0c, // Binding Request, len 12
            0x21, 0x12, 0xa4, 0x42, // magic cookie
            1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, // txn id
            0x00, 0x06, 0x00, 0x08, b'u', b's', b'e', b'r', b'n', b'a', b'm', b'e',
        ];
        let stun_orig = stun.clone();
        scrub_datagram_payload(&mut stun);
        assert_eq!(&stun[..20], &stun_orig[..20], "STUN 20B header intact");
        assert!(stun[20..].iter().all(|&b| b == 0), "STUN attrs zeroed");

        // 3. DTLS 1.2 application data record: 13-byte record header intact, ciphertext zeroed.
        let mut dtls = vec![
            23, 0xfe, 0xfd, // ApplicationData, DTLS 1.2
            0x00, 0x01, // epoch 1
            0x00, 0x00, 0x00, 0x00, 0x00, 0x07, // seq 7
            0x00, 0x08, // length 8
            0xca, 0xfe, 0xba, 0xbe, 0x01, 0x02, 0x03, 0x04,
        ];
        let dtls_orig = dtls.clone();
        scrub_datagram_payload(&mut dtls);
        assert_eq!(&dtls[..13], &dtls_orig[..13], "DTLS 13B header intact");
        assert!(dtls[13..].iter().all(|&b| b == 0), "DTLS body zeroed");

        // 4. RTCP Sender Report (PT=200): 8-byte header intact, report body zeroed.
        let mut rtcp = vec![
            0x80, 200, 0x00, 0x03, // V=2, RC=0, PT=200, len=3 words (16 bytes total)
            0xde, 0xad, 0xbe, 0xef, // sender SSRC
            0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x11, 0x22,
        ];
        let rtcp_orig = rtcp.clone();
        scrub_datagram_payload(&mut rtcp);
        assert_eq!(&rtcp[..8], &rtcp_orig[..8], "RTCP 8B header intact");
        assert!(rtcp[8..].iter().all(|&b| b == 0), "RTCP body zeroed");

        // 5. TURN ChannelData wrapping an RTP packet: 4B channel header + 12B RTP header intact.
        let mut channel_data = vec![
            0x40, 0x00, 0x00, 0x10, // channel 0x4000, len 16
            0x80, 0x60, 0x00, 0x01, 0x00, 0x00, 0x00, 0xa0, 0x11, 0x22, 0x33, 0x44, // 12B RTP
            b'D', b'A', b'T', b'A', // media payload
        ];
        let cd_orig = channel_data.clone();
        scrub_datagram_payload(&mut channel_data);
        assert_eq!(&channel_data[..16], &cd_orig[..16]);
        assert!(channel_data[16..].iter().all(|&b| b == 0));

        // 6. DTLS 1.3 short header (S=1, L=1 -> 5-byte header): header intact, ciphertext zeroed.
        let mut dtls13 = vec![0x2c, 0x00, 0x05, 0x00, 0x04, 0xde, 0xad, 0xbe, 0xef];
        let dtls13_orig = dtls13.clone();
        scrub_datagram_payload(&mut dtls13);
        assert_eq!(&dtls13[..5], &dtls13_orig[..5]);
        assert!(dtls13[5..].iter().all(|&b| b == 0));

        // 7. Plaintext SCTP packet: 12B common header + 4B chunk header intact, user data zeroed.
        let mut sctp = vec![
            0x13, 0x88, 0x13, 0x88, // ports 5000 -> 5000
            0x11, 0x22, 0x33, 0x44, // verification tag
            0x55, 0x66, 0x77, 0x88, // checksum
            0x00, 0x03, 0x00, 0x14, // DATA chunk header
            b'h', b'i', b'!', b'!', // user payload
        ];
        let sctp_orig = sctp.clone();
        scrub_datagram_payload(&mut sctp);
        assert_eq!(&sctp[..16], &sctp_orig[..16]);
        assert!(sctp[16..].iter().all(|&b| b == 0));

        // Verify FlightRecorder applies scrubbing automatically when enabled.
        let mut rec =
            FlightRecorder::new(FlightRecorderConfig::new(8192).with_scrub_payloads(true));
        rec.record_inbound_datagram(10, 1, 2, None, &rtp_orig);
        let trace = rec.snapshot();
        assert!(trace.scrubbed());
        match &trace.records()[0] {
            FlightRecord::InboundDatagram { bytes, .. } => {
                assert_eq!(&bytes[..24], &rtp_orig[..24]);
                assert!(bytes[24..].iter().all(|&b| b == 0));
            }
            other => panic!("unexpected record: {other:?}"),
        }
    }

    #[test]
    fn binary_encode_decode_round_trip_and_corruption_rejection() {
        let mut rec = FlightRecorder::with_header(
            FlightRecorderConfig::new(64 * 1024),
            SessionHeader {
                seed: 0xdead_beef_cafe_babe,
                role: FlightRole::Answerer,
                created_unix_ms: 1_765_100_000_123,
                profile: "strict-rfc".to_owned(),
            },
        );
        rec.record_api_call(10, ApiCallKind::CreateOffer);
        rec.record_api_call(20, ApiCallKind::SetLocalDescription("v=0\r\n".to_owned()));
        rec.record_api_call(30, ApiCallKind::SetRemoteDescription("v=0\r\n".to_owned()));
        rec.record_api_call(40, ApiCallKind::AddIceCandidate("candidate:1".to_owned()));
        rec.record_api_call(50, ApiCallKind::RestartIce);
        rec.record_api_call(
            60,
            ApiCallKind::DataChannelSend {
                label: "chat".to_owned(),
                len: 512,
            },
        );
        rec.record_inbound_datagram(70, 10, 20, Some(EcnCodepoint::Ce), b"\x80\x60hello");
        rec.record_outbound_datagram(80, 20, 10, Some(EcnCodepoint::Ect0), b"\x80\x60world");
        rec.record_bwe_sample(90, 2_500_000, 18_500, 4, 2);
        rec.record_state_marker(100, "connection", "connected");
        rec.record_api_call(110, ApiCallKind::Close);

        let expected = rec.snapshot();
        let encoded = FlightRecordFormat::V1.encode(&expected);
        assert_eq!(&encoded[..8], &FLIGHT_RECORD_MAGIC);

        let decoded = FlightRecordFormat::V1.decode(&encoded).unwrap();
        assert_eq!(decoded, expected);

        // Bad magic rejected.
        let mut bad_magic = encoded.clone();
        bad_magic[7] = b'9';
        assert_eq!(
            FlightTrace::decode(&bad_magic).unwrap_err(),
            FlightRecorderError::NotAFlightTrace
        );

        // Unsupported version rejected.
        let mut bad_ver = encoded.clone();
        bad_ver[9] = 99;
        assert_eq!(
            FlightTrace::decode(&bad_ver).unwrap_err(),
            FlightRecorderError::UnsupportedVersion(99)
        );

        // Single-bit payload flip rejected by CRC-32.
        let mut flipped = encoded.clone();
        let mid = flipped.len() / 2;
        flipped[mid] ^= 0x01;
        assert!(matches!(
            FlightTrace::decode(&flipped).unwrap_err(),
            FlightRecorderError::ChecksumMismatch { .. }
        ));

        // Truncated trace rejected.
        assert_eq!(
            FlightTrace::decode(&encoded[..20]).unwrap_err(),
            FlightRecorderError::Truncated
        );
    }

    #[test]
    fn replayer_summary_window_and_anomaly_detection() {
        let mut rec = FlightRecorder::with_header(
            FlightRecorderConfig::new(64 * 1024),
            SessionHeader {
                seed: 7,
                role: FlightRole::Offerer,
                created_unix_ms: 1_765_100_000_000,
                profile: "chrome".to_owned(),
            },
        );
        rec.record_inbound_datagram(
            100_000,
            1,
            2,
            None,
            &[0x80, 96, 0, 1, 0, 0, 0, 0, 1, 2, 3, 4],
        );
        // 3.0s gap triggers ProlongedPacketGap.
        rec.record_inbound_datagram(
            3_100_000,
            1,
            2,
            None,
            &[0x80, 96, 0, 2, 0, 0, 0, 0, 1, 2, 3, 4],
        );
        rec.record_bwe_sample(1_000_000, 3_000_000, 20_000, 2, 0);
        // 75% collapse + high loss + ECN burst.
        rec.record_bwe_sample(2_000_000, 750_000, 120_000, 40, 15);
        rec.record_bwe_sample(3_000_000, 1_500_000, 45_000, 5, 1);
        rec.record_state_marker(3_200_000, "ice", "disconnected");

        let encoded = rec.encode();
        let mut replayer = FlightReplayer::from_bytes(&encoded).unwrap();

        // Step-by-step playback is chronological.
        let mut prev_ts = 0;
        let mut count = 0;
        while let Some(ev) = replayer.next_event() {
            assert!(ev.ts_us() >= prev_ts);
            prev_ts = ev.ts_us();
            count += 1;
        }
        assert_eq!(count, 7);
        assert_eq!(replayer.remaining(), 0);
        replayer.reset();
        assert_eq!(replayer.position(), 0);

        // Window query.
        let win = replayer.events_in_window(1_000_000..=3_000_000);
        assert_eq!(win.len(), 3);

        // Summary metrics & anomaly detection.
        let summary = replayer.summary();
        assert_eq!(summary.inbound_datagrams, 2);
        assert_eq!(summary.bwe_samples, 3);
        assert_eq!(summary.bwe_min_bps, Some(750_000));
        assert_eq!(summary.bwe_p50_bps, Some(1_500_000));
        assert_eq!(summary.bwe_max_bps, Some(3_000_000));
        assert_eq!(summary.rtt_min_us, Some(20_000));
        assert_eq!(summary.rtt_p50_us, Some(45_000));
        assert_eq!(summary.rtt_max_us, Some(120_000));
        assert_eq!(summary.total_ecn_ce, 16);
        assert_eq!(summary.state_transitions.len(), 1);
        assert!(summary.anomalies.iter().any(|a| matches!(
            a.kind,
            FlightAnomalyKind::BweCollapse {
                from_bps: 3_000_000,
                to_bps: 750_000,
                drop_percent: 75
            }
        )));
        assert!(summary.anomalies.iter().any(|a| matches!(
            a.kind,
            FlightAnomalyKind::ProlongedPacketGap {
                gap_us: 3_000_000,
                inbound: true
            }
        )));
        assert!(summary.anomalies.iter().any(|a| matches!(
            a.kind,
            FlightAnomalyKind::HighPacketLoss {
                loss_fraction_q8: 40
            }
        )));
        assert!(summary.anomalies.iter().any(|a| matches!(
            a.kind,
            FlightAnomalyKind::EcnCongestionBurst { ce_count: 15 }
        )));
        assert!(summary.anomalies.iter().any(|a| matches!(
            &a.kind,
            FlightAnomalyKind::IceDisconnect { detail, .. } if detail == "disconnected"
        )));
        assert!(summary.to_string().contains("BWE collapse"));
    }

    #[test]
    fn replay_into_peer_connection_reproduces_signaling_transitions_deterministically() {
        let start = Instant::now();
        let make_pc = |at: Instant| -> RTCPeerConnection {
            let mut m = MediaEngine::default();
            m.register_default_codecs().unwrap();
            RTCPeerConnectionBuilder::new()
                .with_media_engine(m)
                .build(at)
                .unwrap()
        };

        // Record a real offer/answer signaling session on live PeerConnections.
        let mut offerer = make_pc(start);
        offerer.create_data_channel("telemetry", None).unwrap();
        let offer = offerer.create_offer(None).unwrap();
        offerer
            .set_local_description(start + Duration::from_millis(10), offer.clone())
            .unwrap();

        let mut answerer = make_pc(start);
        answerer
            .set_remote_description(start + Duration::from_millis(20), offer.clone())
            .unwrap();
        let answer = answerer.create_answer(None).unwrap();

        let mut recorder = FlightRecorder::with_header(
            FlightRecorderConfig::new(64 * 1024),
            SessionHeader {
                seed: 99,
                role: FlightRole::Answerer,
                created_unix_ms: 1_765_100_000_000,
                profile: "rfc".to_owned(),
            },
        );
        recorder.record_api_call(20_000, ApiCallKind::SetRemoteDescription(offer.sdp.clone()));
        recorder.record_api_call(30_000, ApiCallKind::CreateAnswer);
        recorder.record_api_call(40_000, ApiCallKind::SetLocalDescription(answer.sdp.clone()));
        // Also record a STUN-shaped inbound datagram at +50ms before closing at +100ms.
        let stun_probe = [
            0x00, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12,
        ];
        recorder.record_inbound_datagram(50_000, 1, 2, Some(EcnCodepoint::Ect1), &stun_probe);
        recorder.record_api_call(100_000, ApiCallKind::Close);

        let bytes = recorder.encode();
        let replayer = FlightReplayer::from_bytes(&bytes).unwrap();

        // Replay deterministically into a fresh PeerConnection.
        let replay_start = Instant::now();
        let mut fresh_answerer = make_pc(replay_start);
        let report = replayer.replay_into_peer_connection(
            &mut fresh_answerer,
            replay_start,
            &ReplayOptions::default(),
        );

        assert!(
            report.errors.is_empty(),
            "replay errors: {:?}",
            report.errors
        );
        assert_eq!(report.api_calls_replayed, 4);
        assert_eq!(report.inbound_datagrams_replayed, 1);
        assert_eq!(report.final_signaling_state, RTCSignalingState::Closed);
        assert_eq!(
            report.final_connection_state,
            RTCPeerConnectionState::Closed
        );
        assert!(report.emitted_events.iter().any(|(_, e)| matches!(
            e,
            RTCPeerConnectionEvent::OnSignalingStateChangeEvent(RTCSignalingState::HaveRemoteOffer)
        )));
        assert!(report.emitted_events.iter().any(|(_, e)| matches!(
            e,
            RTCPeerConnectionEvent::OnSignalingStateChangeEvent(RTCSignalingState::Stable)
        )));
    }

    #[test]
    fn b8_regression_session_header_strictly_respects_max_bytes_budget() {
        let header = SessionHeader {
            seed: 42,
            role: FlightRole::Offerer,
            created_unix_ms: 1_765_100_000_000,
            profile: "a-very-long-profile-name-exceeding-tiny-budget".to_owned(),
        };

        // 1. max_bytes == 0 or smaller than SessionHeader: must NEVER violate used_bytes <= max_bytes.
        for budget in [0usize, 1, 8, 16, 32] {
            let rec =
                FlightRecorder::with_header(FlightRecorderConfig::new(budget), header.clone());
            assert!(
                rec.used_bytes() <= budget,
                "budget={budget}, used={}",
                rec.used_bytes()
            );
            assert_eq!(rec.pinned_len(), 0);
            assert_eq!(rec.evicted_records(), 1);
            assert!(rec.evicted_bytes() > budget as u64);
        }

        // 2. Pinned signaling fills budget first, then SessionHeader arrives or grows ->
        //    must evict excess pinned/rolling records so used_bytes <= max_bytes ALWAYS holds.
        let mut rec = FlightRecorder::new(FlightRecorderConfig::new(80));
        rec.record_api_call(10, ApiCallKind::CreateOffer);
        rec.record_api_call(
            20,
            ApiCallKind::SetLocalDescription("v=0\r\ns=pinned-sdp-body-padding".to_owned()),
        );
        assert!(rec.used_bytes() <= 80);

        rec.record_header(SessionHeader {
            seed: 1,
            role: FlightRole::Sfu,
            created_unix_ms: 100,
            profile: "medium-profile-string-1234567890".to_owned(),
        });
        assert!(rec.used_bytes() <= 80);
        assert!(matches!(
            rec.snapshot().records().first(),
            Some(FlightRecord::SessionHeader(_))
        ));

        // Growing an existing SessionHeader beyond remaining pinned space must also stay bounded.
        rec.record_header(SessionHeader {
            seed: 2,
            role: FlightRole::Sfu,
            created_unix_ms: 200,
            profile: "x".repeat(50),
        });
        assert!(rec.used_bytes() <= 80);
        assert_eq!(
            rec.pinned_bytes(),
            rec.snapshot()
                .pinned_records()
                .iter()
                .map(FlightRecord::encoded_size)
                .sum::<usize>()
        );
    }

    #[test]
    fn b8_randomized_flight_recorder_budget_and_accounting_invariants() {
        let mut seed: u64 = 0xB8_F116_4700_1234;
        let mut next_u64 = || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            seed
        };

        let budgets = [0usize, 12, 32, 64, 128, 512, 2048];
        let mut total_steps = 0usize;

        for &budget in &budgets {
            let mut rec = FlightRecorder::new(
                FlightRecorderConfig::new(budget)
                    .with_scrub_payloads((next_u64() & 1) == 1)
                    .with_max_header_prefix(32),
            );
            let mut ts_us = 0u64;

            for _ in 0..800 {
                total_steps += 1;
                ts_us += (next_u64() % 5_000) + 1;
                match next_u64() % 7 {
                    0 => {
                        let plen = (next_u64() % 64) as usize;
                        rec.record_header(SessionHeader {
                            seed: next_u64(),
                            role: FlightRole::Offerer,
                            created_unix_ms: ts_us,
                            profile: "p".repeat(plen),
                        });
                    }
                    1 => {
                        let sdp_len = (next_u64() % 96) as usize;
                        rec.record_api_call(
                            ts_us,
                            ApiCallKind::SetLocalDescription("v".repeat(sdp_len)),
                        );
                    }
                    2 => {
                        rec.record_api_call(ts_us, ApiCallKind::CreateOffer);
                    }
                    3 => {
                        let len = (next_u64() % 180) as usize;
                        let payload = vec![0x80u8; len];
                        rec.record_inbound_datagram(ts_us, 1, 2, None, &payload);
                    }
                    4 => {
                        let len = (next_u64() % 180) as usize;
                        let payload = vec![0x80u8; len];
                        rec.record_outbound_datagram(
                            ts_us,
                            2,
                            1,
                            Some(EcnCodepoint::Ect1),
                            &payload,
                        );
                    }
                    5 => {
                        rec.record_bwe_sample(ts_us, 1_000_000, 20_000, 5, 1);
                    }
                    _ => {
                        rec.record_state_marker(ts_us, "ice", "connected");
                    }
                }

                // Exact byte accounting & hard upper bound verified after EVERY step!
                assert!(
                    rec.used_bytes() <= budget,
                    "budget={budget}, used={}",
                    rec.used_bytes()
                );
                assert_eq!(rec.used_bytes(), rec.pinned_bytes() + rec.rolling_bytes());
                let snap = rec.snapshot();
                let exact_pinned: usize = snap
                    .pinned_records()
                    .iter()
                    .map(FlightRecord::encoded_size)
                    .sum();
                let exact_rolling: usize = snap
                    .rolling_records()
                    .iter()
                    .map(FlightRecord::encoded_size)
                    .sum();
                assert_eq!(rec.pinned_bytes(), exact_pinned);
                assert_eq!(rec.rolling_bytes(), exact_rolling);
                assert_eq!(rec.pinned_len(), snap.pinned_records().len());
                assert_eq!(rec.rolling_len(), snap.rolling_records().len());
            }

            // Encode/decode roundtrip must succeed cleanly on final snapshot.
            let encoded = rec.encode();
            let decoded = FlightTrace::decode(&encoded).unwrap();
            assert_eq!(decoded, rec.snapshot());
        }

        assert!(total_steps >= 5_000);
    }
}
