//! Sans-I/O SRT (Secure Reliable Transport) ingest receiver bridged to MPEG-TS -> WebRTC RTP.
//!
//! Implements SRT wire packet parsing & serialization (`F=0` Data packets and `F=1` Control
//! packets), the two-step Induction + Conclusion handshake, `SRT_CMD_SID` stream ID extension
//! decoding, Keepalive / ACK / Shutdown control handling, bounded in-order data packet delivery,
//! and integrated [`MpegTsDemuxer`] feeding into [`IngestEvent::RtpPacket`]s.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use bytes::{BufMut, Bytes, BytesMut};

use crate::IngestEvent;
use crate::error::{IngestError, Result};
use crate::mpegts::MpegTsDemuxer;
use crate::srt_crypto::{SrtCipherContext, SrtKeyLength};

/// Fixed SRT packet header size in bytes.
pub const SRT_HEADER_SIZE: usize = 16;

/// Fixed SRT Handshake CIF size in bytes (excluding variable-length extensions).
pub const SRT_HANDSHAKE_FIXED_SIZE: usize = 48;

/// SRT Induction response magic value placed in `extension_field` (`0x4A17`).
pub const SRT_MAGIC: u16 = 0x4A17;

/// Handshake type: Induction (`1`).
pub const SRT_HANDSHAKE_TYPE_INDUCTION: u32 = 1;

/// Handshake type: Conclusion (`-1` / `0xFFFF_FFFF`).
pub const SRT_HANDSHAKE_TYPE_CONCLUSION: u32 = 0xFFFF_FFFF;

/// Control packet type: Handshake (`0x0000`).
pub const SRT_CTRL_HANDSHAKE: u16 = 0x0000;
/// Control packet type: Keepalive (`0x0001`).
pub const SRT_CTRL_KEEPALIVE: u16 = 0x0001;
/// Control packet type: ACK (`0x0002`).
pub const SRT_CTRL_ACK: u16 = 0x0002;
/// Control packet type: NAK (`0x0003`).
pub const SRT_CTRL_NAK: u16 = 0x0003;
/// Control packet type: Shutdown (`0x0005`).
pub const SRT_CTRL_SHUTDOWN: u16 = 0x0005;
/// Control packet type: ACKACK (`0x0006`).
pub const SRT_CTRL_ACKACK: u16 = 0x0006;
/// Control packet type: Drop Request (`0x0007`, TLPKTDROP).
pub const SRT_CTRL_DROPREQ: u16 = 0x0007;

/// Handshake extension type: SRT Handshake Request (`HSREQ`).
pub const SRT_CMD_HSREQ: u16 = 1;
/// Handshake extension type: SRT Handshake Response (`HSRSP`).
pub const SRT_CMD_HSRSP: u16 = 2;
/// Handshake extension type: Key Material Request (`KMREQ`).
pub const SRT_CMD_KMREQ: u16 = 3;
/// Handshake extension type: Key Material Response (`KMRSP`).
pub const SRT_CMD_KMRSP: u16 = 4;
/// Handshake extension type: Stream ID (`SRT_CMD_SID`).
pub const SRT_CMD_SID: u16 = 5;

/// SRT 31-bit sequence number bitmask.
pub(crate) const SEQ_MASK: u32 = 0x7FFF_FFFF;

/// Maximum expanded sequence numbers accepted from a single untrusted NAK CIF.
const MAX_NAK_EXPANDED_SEQS: usize = 2048;

/// Maximum out-of-order data packets buffered while waiting for a missing sequence number.
const MAX_REORDER_PACKETS: usize = 1024;

/// SRT version advertised in `SRT_CMD_HSRSP` (`1.5.0`).
const SRT_LOCAL_VERSION: u32 = 0x0001_0500;

/// SRT capability flags advertised in `SRT_CMD_HSRSP` (TSBPD send/recv + TLPKTDROP + periodic NAK).
const SRT_LOCAL_FLAGS: u32 = 0x0000_003F;

/// SRT Data Packet (`F = 0`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SrtDataPacket {
    /// 31-bit packet sequence number.
    pub sequence_number: u32,
    /// 2-bit packet position flag (`0b11` solo, `0b10` first, `0b00` middle, `0b01` last).
    pub position: u8,
    /// In-order delivery flag (`O`).
    pub order: bool,
    /// 2-bit key-based encryption flag (`KK`).
    pub encryption: u8,
    /// Retransmitted packet flag (`R`).
    pub retransmitted: bool,
    /// 26-bit message number.
    pub message_number: u32,
    /// 32-bit microsecond timestamp.
    pub timestamp: u32,
    /// 32-bit destination SRT socket identifier.
    pub dest_socket_id: u32,
    /// Data payload bytes (typically MPEG-TS packets).
    pub payload: Bytes,
}

/// SRT Control Packet (`F = 1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SrtControlPacket {
    /// 15-bit control type (e.g. [`SRT_CTRL_HANDSHAKE`], [`SRT_CTRL_ACK`]).
    pub control_type: u16,
    /// 16-bit subtype.
    pub subtype: u16,
    /// 32-bit type-specific information (e.g. ACK sequence number).
    pub type_specific_info: u32,
    /// 32-bit microsecond timestamp.
    pub timestamp: u32,
    /// 32-bit destination SRT socket identifier.
    pub dest_socket_id: u32,
    /// Control Information Field (CIF) payload.
    pub cif: Bytes,
}

/// Parsed SRT wire packet (Data or Control).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SrtPacket {
    /// Data packet (`F = 0`).
    Data(SrtDataPacket),
    /// Control packet (`F = 1`).
    Control(SrtControlPacket),
}

impl SrtPacket {
    /// Parses a raw UDP datagram into an [`SrtPacket`].
    pub fn parse(raw: &[u8]) -> Result<Self> {
        if raw.len() < SRT_HEADER_SIZE {
            return Err(IngestError::BufferTooShort {
                expected: SRT_HEADER_SIZE,
                actual: raw.len(),
            });
        }

        let is_control = (raw[0] & 0x80) != 0;
        let timestamp = u32::from_be_bytes([raw[8], raw[9], raw[10], raw[11]]);
        let dest_socket_id = u32::from_be_bytes([raw[12], raw[13], raw[14], raw[15]]);
        let body = Bytes::copy_from_slice(&raw[SRT_HEADER_SIZE..]);

        if is_control {
            let control_type = u16::from_be_bytes([raw[0] & 0x7F, raw[1]]);
            let subtype = u16::from_be_bytes([raw[2], raw[3]]);
            let type_specific_info = u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]);
            Ok(Self::Control(SrtControlPacket {
                control_type,
                subtype,
                type_specific_info,
                timestamp,
                dest_socket_id,
                cif: body,
            }))
        } else {
            let sequence_number = u32::from_be_bytes([raw[0] & 0x7F, raw[1], raw[2], raw[3]]);
            let w1 = u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]);
            let position = ((w1 >> 30) & 0x03) as u8;
            let order = ((w1 >> 29) & 0x01) != 0;
            let encryption = ((w1 >> 27) & 0x03) as u8;
            let retransmitted = ((w1 >> 26) & 0x01) != 0;
            let message_number = w1 & 0x03FF_FFFF;

            Ok(Self::Data(SrtDataPacket {
                sequence_number,
                position,
                order,
                encryption,
                retransmitted,
                message_number,
                timestamp,
                dest_socket_id,
                payload: body,
            }))
        }
    }

    /// Serializes this [`SrtPacket`] into wire bytes ready for UDP transmission.
    pub fn serialize(&self) -> Bytes {
        match self {
            Self::Data(d) => {
                let mut out = BytesMut::with_capacity(SRT_HEADER_SIZE + d.payload.len());
                out.put_u32(d.sequence_number & SEQ_MASK);
                let w1 = (u32::from(d.position & 0x03) << 30)
                    | (u32::from(d.order) << 29)
                    | (u32::from(d.encryption & 0x03) << 27)
                    | (u32::from(d.retransmitted) << 26)
                    | (d.message_number & 0x03FF_FFFF);
                out.put_u32(w1);
                out.put_u32(d.timestamp);
                out.put_u32(d.dest_socket_id);
                out.extend_from_slice(&d.payload);
                out.freeze()
            }
            Self::Control(c) => {
                let mut out = BytesMut::with_capacity(SRT_HEADER_SIZE + c.cif.len());
                out.put_u16(0x8000 | (c.control_type & 0x7FFF));
                out.put_u16(c.subtype);
                out.put_u32(c.type_specific_info);
                out.put_u32(c.timestamp);
                out.put_u32(c.dest_socket_id);
                out.extend_from_slice(&c.cif);
                out.freeze()
            }
        }
    }
}

/// Variable-length extension block carried in an SRT v5 Conclusion handshake CIF.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SrtHandshakeExtension {
    /// Extension type identifier (e.g. [`SRT_CMD_HSREQ`], [`SRT_CMD_HSRSP`], [`SRT_CMD_SID`]).
    pub ext_type: u16,
    /// Raw extension payload bytes (always a multiple of 4 bytes on the wire).
    pub data: Bytes,
}

/// Parsed SRT Handshake Control Information Field (CIF).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SrtHandshake {
    /// Handshake version (`4` for Induction request, `5` for Induction response & Conclusion).
    pub version: u32,
    /// Encryption cipher key size field (`0` = none, `2` = AES-128, `3` = AES-192, `4` = AES-256).
    pub encryption_field: u16,
    /// Extension bitmask or [`SRT_MAGIC`] (`0x4A17`) during Induction response.
    pub extension_field: u16,
    /// Initial packet sequence number (31-bit).
    pub initial_packet_seq_num: u32,
    /// Maximum transmission unit (typically 1500).
    pub max_transmission_unit: u32,
    /// Maximum flow window size in packets (typically 8192).
    pub max_flow_window_size: u32,
    /// Handshake phase ([`SRT_HANDSHAKE_TYPE_INDUCTION`] or [`SRT_HANDSHAKE_TYPE_CONCLUSION`]).
    pub handshake_type: u32,
    /// Sender's SRT socket ID.
    pub srt_socket_id: u32,
    /// SYN cookie used to protect against spoofed handshakes.
    pub syn_cookie: u32,
    /// Peer IP address field (16 bytes).
    pub peer_ip: [u8; 16],
    /// Trailing SRT v5 handshake extension blocks.
    pub extensions: Vec<SrtHandshakeExtension>,
}

impl SrtHandshake {
    /// Parses an SRT Handshake CIF (48 fixed bytes + optional 32-bit-aligned extension blocks).
    pub fn parse(cif: &[u8]) -> Result<Self> {
        if cif.len() < SRT_HANDSHAKE_FIXED_SIZE {
            return Err(IngestError::BufferTooShort {
                expected: SRT_HANDSHAKE_FIXED_SIZE,
                actual: cif.len(),
            });
        }

        let version = u32::from_be_bytes([cif[0], cif[1], cif[2], cif[3]]);
        let encryption_field = u16::from_be_bytes([cif[4], cif[5]]);
        let extension_field = u16::from_be_bytes([cif[6], cif[7]]);
        let initial_packet_seq_num = u32::from_be_bytes([cif[8], cif[9], cif[10], cif[11]]);
        let max_transmission_unit = u32::from_be_bytes([cif[12], cif[13], cif[14], cif[15]]);
        let max_flow_window_size = u32::from_be_bytes([cif[16], cif[17], cif[18], cif[19]]);
        let handshake_type = u32::from_be_bytes([cif[20], cif[21], cif[22], cif[23]]);
        let srt_socket_id = u32::from_be_bytes([cif[24], cif[25], cif[26], cif[27]]);
        let syn_cookie = u32::from_be_bytes([cif[28], cif[29], cif[30], cif[31]]);
        let mut peer_ip = [0u8; 16];
        peer_ip.copy_from_slice(&cif[32..48]);

        let mut extensions = Vec::new();
        let mut pos = SRT_HANDSHAKE_FIXED_SIZE;
        while pos < cif.len() {
            if cif.len() - pos < 4 {
                return Err(IngestError::SrtMalformedPacket {
                    reason: "truncated SRT handshake extension header",
                });
            }
            let ext_type = u16::from_be_bytes([cif[pos], cif[pos + 1]]);
            let len_words = usize::from(u16::from_be_bytes([cif[pos + 2], cif[pos + 3]]));
            let byte_len = len_words * 4;
            pos += 4;
            if cif.len() - pos < byte_len {
                return Err(IngestError::SrtMalformedPacket {
                    reason: "SRT handshake extension length exceeds CIF",
                });
            }
            extensions.push(SrtHandshakeExtension {
                ext_type,
                data: Bytes::copy_from_slice(&cif[pos..pos + byte_len]),
            });
            pos += byte_len;
        }

        Ok(Self {
            version,
            encryption_field,
            extension_field,
            initial_packet_seq_num,
            max_transmission_unit,
            max_flow_window_size,
            handshake_type,
            srt_socket_id,
            syn_cookie,
            peer_ip,
            extensions,
        })
    }

    /// Serializes this handshake CIF and its extension blocks into wire bytes.
    pub fn serialize(&self) -> Bytes {
        let ext_bytes: usize = self
            .extensions
            .iter()
            .map(|e| 4 + e.data.len().div_ceil(4) * 4)
            .sum();
        let mut out = BytesMut::with_capacity(SRT_HANDSHAKE_FIXED_SIZE + ext_bytes);
        out.put_u32(self.version);
        out.put_u16(self.encryption_field);
        out.put_u16(self.extension_field);
        out.put_u32(self.initial_packet_seq_num);
        out.put_u32(self.max_transmission_unit);
        out.put_u32(self.max_flow_window_size);
        out.put_u32(self.handshake_type);
        out.put_u32(self.srt_socket_id);
        out.put_u32(self.syn_cookie);
        out.extend_from_slice(&self.peer_ip);

        for ext in &self.extensions {
            let padded_len = ext.data.len().div_ceil(4) * 4;
            out.put_u16(ext.ext_type);
            out.put_u16((padded_len / 4) as u16);
            out.extend_from_slice(&ext.data);
            for _ in ext.data.len()..padded_len {
                out.put_u8(0);
            }
        }

        out.freeze()
    }
}

/// Encodes an SRT Stream ID string into `SRT_CMD_SID` wire bytes.
///
/// Per the SRT specification, the Stream ID is NUL-padded to a 32-bit word boundary and each
/// 4-byte word is written in reversed (little-endian 32-bit word) byte order.
pub fn encode_srt_stream_id(sid: &str) -> Bytes {
    let raw = sid.as_bytes();
    let padded_len = raw.len().div_ceil(4) * 4;
    let mut padded = vec![0u8; padded_len];
    padded[..raw.len()].copy_from_slice(raw);

    let mut out = BytesMut::with_capacity(padded_len);
    for word in padded.as_chunks::<4>().0 {
        out.extend_from_slice(&[word[3], word[2], word[1], word[0]]);
    }
    out.freeze()
}

/// Decodes an `SRT_CMD_SID` extension payload back into a UTF-8 Stream ID string.
pub fn decode_srt_stream_id(ext_data: &[u8]) -> Result<String> {
    if !ext_data.len().is_multiple_of(4) {
        return Err(IngestError::SrtMalformedPacket {
            reason: "SRT_CMD_SID payload length is not a multiple of 4 bytes",
        });
    }
    let mut decoded = Vec::with_capacity(ext_data.len());
    for word in ext_data.as_chunks::<4>().0 {
        decoded.extend_from_slice(&[word[3], word[2], word[1], word[0]]);
    }
    while decoded.last() == Some(&0) {
        decoded.pop();
    }
    let s = std::str::from_utf8(&decoded)?.to_string();
    Ok(s)
}

/// Parses an SRT Stream ID into `(app, stream_key)` for [`IngestEvent::StreamPublished`].
///
/// Supports standard SRT Access Control syntax (`#!::r=live/mykey,m=publish`) as well as
/// plain `app/stream_key` or single-token stream keys.
pub fn parse_stream_id_resource(sid: &str) -> (String, String) {
    let resource = if let Some(rest) = sid.strip_prefix("#!::") {
        rest.split(',')
            .find_map(|pair| pair.strip_prefix("r="))
            .unwrap_or(rest)
    } else {
        sid
    };

    if let Some((app, key)) = resource.split_once('/') {
        (app.to_string(), key.to_string())
    } else {
        ("srt".to_string(), resource.to_string())
    }
}

/// Connection state of an [`SrtIngest`] receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SrtState {
    /// Listening for an initial SRT v4 Induction handshake.
    Listening,
    /// Sent Induction response with SYN cookie; awaiting SRT v5 Conclusion handshake.
    InductionSent,
    /// Handshake complete; receiving ordered SRT Data packets and control traffic.
    Connected,
    /// Peer sent Shutdown; session closed.
    Closed,
}

/// Encodes a list of lost 31-bit SRT packet sequence numbers into an SRT NAK Control
/// Information Field (`draft-sharabayko-srt` §3.2.4), compacting contiguous runs into
/// `[0x8000_0000 | first, last]` range pairs.
pub fn encode_nak_loss_list(seqs: &[u32]) -> Bytes {
    if seqs.is_empty() {
        return Bytes::new();
    }
    let mut out = BytesMut::with_capacity(seqs.len() * 4);
    let mut i = 0usize;
    while i < seqs.len() {
        let start = seqs[i] & SEQ_MASK;
        let mut end = start;
        while i + 1 < seqs.len() && ((end + 1) & SEQ_MASK) == (seqs[i + 1] & SEQ_MASK) {
            i += 1;
            end = seqs[i] & SEQ_MASK;
        }
        if start == end {
            out.put_u32(start);
        } else {
            out.put_u32(0x8000_0000 | start);
            out.put_u32(end);
        }
        i += 1;
    }
    out.freeze()
}

/// Decodes an SRT NAK Control Information Field back into individual lost 31-bit packet
/// sequence numbers (expanding contiguous `[first..=last]` range pairs safely up to a
/// bounded cap).
pub fn decode_nak_loss_list(cif: &[u8]) -> Result<Vec<u32>> {
    if !cif.len().is_multiple_of(4) {
        return Err(IngestError::SrtMalformedPacket {
            reason: "SRT NAK CIF length is not a multiple of 4 bytes",
        });
    }
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < cif.len() {
        let w = u32::from_be_bytes([cif[pos], cif[pos + 1], cif[pos + 2], cif[pos + 3]]);
        pos += 4;
        if (w & 0x8000_0000) != 0 {
            if pos + 4 > cif.len() {
                return Err(IngestError::SrtMalformedPacket {
                    reason: "truncated SRT NAK sequence range",
                });
            }
            let first = w & SEQ_MASK;
            let last =
                u32::from_be_bytes([cif[pos], cif[pos + 1], cif[pos + 2], cif[pos + 3]]) & SEQ_MASK;
            pos += 4;
            let span = seq_distance(first, last);
            if span < 0 {
                return Err(IngestError::SrtMalformedPacket {
                    reason: "invalid descending SRT NAK sequence range",
                });
            }
            let mut cur = first;
            for _ in 0..=(span as usize) {
                if out.len() >= MAX_NAK_EXPANDED_SEQS {
                    break;
                }
                out.push(cur);
                cur = (cur + 1) & SEQ_MASK;
            }
        } else {
            if out.len() < MAX_NAK_EXPANDED_SEQS {
                out.push(w & SEQ_MASK);
            }
        }
    }
    Ok(out)
}

/// Buffered SRT packet waiting in the reorder / TSBPD playout queue.
#[derive(Debug, Clone)]
struct BufferedRecvPacket {
    timestamp: u32,
    payload: Bytes,
}

/// Sans-I/O SRT ingest receiver with integrated MPEG-TS -> WebRTC RTP demuxing, optional
/// AES-128/256-CTR decryption (KMREQ/KMRSP), NAK loss reporting, DROPREQ, and TSBPD playout.
#[derive(Debug)]
pub struct SrtIngest {
    state: SrtState,
    local_socket_id: u32,
    peer_socket_id: Option<u32>,
    syn_cookie: u32,
    stream_id: Option<String>,
    passphrase: Option<String>,
    expected_key_length: Option<SrtKeyLength>,
    cipher: Option<SrtCipherContext>,
    next_expected_seq: u32,
    highest_received_seq: Option<u32>,
    ack_seq_num: u32,
    reorder_buf: BTreeMap<u32, BufferedRecvPacket>,
    loss_list: BTreeSet<u32>,
    nak_on_gap: bool,
    tsbpd_latency_us: Option<u64>,
    tsbpd_base_local_us: Option<u64>,
    tsbpd_base_pkt_ts: Option<u32>,
    dropped_too_late: u64,
    mpegts: MpegTsDemuxer,
    transmit_queue: VecDeque<Bytes>,
    events: VecDeque<IngestEvent>,
}

impl Default for SrtIngest {
    fn default() -> Self {
        Self::new()
    }
}

impl SrtIngest {
    /// Creates a new SRT ingest receiver in the [`SrtState::Listening`] state.
    pub fn new() -> Self {
        Self {
            state: SrtState::Listening,
            local_socket_id: 0x5352_5401,
            peer_socket_id: None,
            syn_cookie: 0xC00B_1E55,
            stream_id: None,
            passphrase: None,
            expected_key_length: None,
            cipher: None,
            next_expected_seq: 0,
            highest_received_seq: None,
            ack_seq_num: 1,
            reorder_buf: BTreeMap::new(),
            loss_list: BTreeSet::new(),
            nak_on_gap: false,
            tsbpd_latency_us: None,
            tsbpd_base_local_us: None,
            tsbpd_base_pkt_ts: None,
            dropped_too_late: 0,
            mpegts: MpegTsDemuxer::new(),
            transmit_queue: VecDeque::new(),
            events: VecDeque::new(),
        }
    }

    /// Configures the RTP MTU used by the internal MPEG-TS packetizer.
    pub fn with_mtu(mut self, mtu: usize) -> Result<Self> {
        self.mpegts = self.mpegts.with_mtu(mtu)?;
        Ok(self)
    }

    /// Configures a custom local SRT socket ID.
    pub fn with_socket_id(mut self, socket_id: u32) -> Self {
        self.local_socket_id = socket_id;
        self
    }

    /// Enables AES-128/192/256-CTR decryption using `passphrase` during `KMREQ`/`KMRSP` handshake.
    ///
    /// When `expected_key_length` is `Some`, handshakes proposing a different key length are rejected.
    pub fn with_passphrase(
        mut self,
        passphrase: impl Into<String>,
        expected_key_length: Option<SrtKeyLength>,
    ) -> Self {
        self.passphrase = Some(passphrase.into());
        self.expected_key_length = expected_key_length;
        self
    }

    /// Enables or disables immediate `SRT_CTRL_NAK` packet emission when an out-of-order gap is detected.
    pub fn with_nak_on_gap(mut self, enabled: bool) -> Self {
        self.nak_on_gap = enabled;
        self
    }

    /// Enables TSBPD (Time-Stamp Based Packet Delivery) playout scheduling with `latency_ms`
    /// receiver latency (and automatic NAK emission on packet loss gaps).
    ///
    /// Call [`Self::feed_datagram_at`] and [`Self::handle_timeout`] with monotonic caller
    /// timestamps in microseconds to schedule playout and trigger receiver-side TLPKTDROP.
    pub fn with_tsbpd_latency_ms(mut self, latency_ms: u32) -> Self {
        self.tsbpd_latency_us = Some(u64::from(latency_ms) * 1_000);
        self.nak_on_gap = true;
        self
    }

    /// Returns the current list of missing sequence numbers awaiting retransmission.
    #[must_use]
    pub fn loss_list(&self) -> Vec<u32> {
        self.loss_list.iter().copied().collect()
    }

    /// Returns the number of missing packets skipped via `DROPREQ` or TSBPD TLPKTDROP.
    #[must_use]
    pub const fn dropped_too_late_packets(&self) -> u64 {
        self.dropped_too_late
    }

    /// Returns `true` if AES-CTR payload encryption was negotiated during handshake.
    #[must_use]
    pub const fn is_encrypted(&self) -> bool {
        self.cipher.is_some()
    }

    /// Returns the current SRT connection state.
    pub fn state(&self) -> SrtState {
        self.state
    }

    /// Returns the Stream ID extracted from `SRT_CMD_SID` during Conclusion, if any.
    pub fn stream_id(&self) -> Option<&str> {
        self.stream_id.as_deref()
    }

    /// Returns the local SRT socket identifier.
    pub fn local_socket_id(&self) -> u32 {
        self.local_socket_id
    }

    /// Returns the peer's SRT socket identifier once learned during handshake.
    pub fn peer_socket_id(&self) -> Option<u32> {
        self.peer_socket_id
    }

    /// Returns the SYN cookie issued in the Induction response.
    pub fn syn_cookie(&self) -> u32 {
        self.syn_cookie
    }

    /// Returns the next in-order SRT data packet sequence number expected.
    pub fn next_expected_seq(&self) -> u32 {
        self.next_expected_seq
    }

    /// Feeds one incoming UDP datagram into the SRT ingest receiver.
    pub fn feed_datagram(&mut self, datagram: &[u8]) -> Result<()> {
        self.feed_datagram_at(datagram, 0)
    }

    /// Feeds one incoming UDP datagram with a caller-supplied monotonic timestamp `now_us`
    /// (in microseconds) for deterministic TSBPD playout scheduling.
    pub fn feed_datagram_at(&mut self, datagram: &[u8], now_us: u64) -> Result<()> {
        if self.state == SrtState::Closed {
            return Ok(());
        }

        let packet = SrtPacket::parse(datagram)?;
        match packet {
            SrtPacket::Control(ctrl) => self.handle_control(ctrl),
            SrtPacket::Data(data) => self.handle_data(data, now_us),
        }
    }

    /// Advances deterministic receiver timers at `now_us` (microseconds):
    ///
    /// 1. Emits an `SRT_CTRL_NAK` packet if any sequence numbers remain in the loss list.
    /// 2. When TSBPD is enabled, delivers buffered packets whose playout deadline has arrived
    ///    and skips missing gaps whose TSBPD deadline has expired (receiver-side TLPKTDROP).
    pub fn handle_timeout(&mut self, now_us: u64) -> Result<()> {
        if self.state != SrtState::Connected {
            return Ok(());
        }
        if !self.loss_list.is_empty() {
            self.enqueue_nak((now_us & 0xFFFF_FFFF) as u32);
        }
        self.drain_tsbpd_ready(now_us)?;
        Ok(())
    }

    /// Returns the next outbound SRT UDP datagram ready to transmit.
    pub fn poll_transmit(&mut self) -> Option<Bytes> {
        self.transmit_queue.pop_front()
    }

    /// Returns the next [`IngestEvent`] emitted by the receiver.
    pub fn poll_event(&mut self) -> Option<IngestEvent> {
        self.events.pop_front()
    }

    /// Flushes any buffered PES packets inside the MPEG-TS demuxer.
    pub fn flush(&mut self) -> Result<()> {
        self.mpegts.flush()?;
        self.drain_mpegts_events();
        Ok(())
    }

    fn handle_control(&mut self, ctrl: SrtControlPacket) -> Result<()> {
        match ctrl.control_type {
            SRT_CTRL_HANDSHAKE => self.handle_handshake(&ctrl),
            SRT_CTRL_KEEPALIVE => {
                if let Some(peer_id) = self.peer_socket_id {
                    let resp = SrtPacket::Control(SrtControlPacket {
                        control_type: SRT_CTRL_KEEPALIVE,
                        subtype: 0,
                        type_specific_info: 0,
                        timestamp: ctrl.timestamp,
                        dest_socket_id: peer_id,
                        cif: Bytes::new(),
                    });
                    self.transmit_queue.push_back(resp.serialize());
                }
                Ok(())
            }
            SRT_CTRL_ACK => {
                if let Some(peer_id) = self.peer_socket_id {
                    let resp = SrtPacket::Control(SrtControlPacket {
                        control_type: SRT_CTRL_ACKACK,
                        subtype: 0,
                        type_specific_info: ctrl.type_specific_info,
                        timestamp: ctrl.timestamp,
                        dest_socket_id: peer_id,
                        cif: Bytes::new(),
                    });
                    self.transmit_queue.push_back(resp.serialize());
                }
                Ok(())
            }
            SRT_CTRL_SHUTDOWN => {
                self.mpegts.flush()?;
                self.drain_mpegts_events();
                self.state = SrtState::Closed;
                self.events.push_back(IngestEvent::Closed);
                Ok(())
            }
            SRT_CTRL_DROPREQ => self.handle_dropreq(&ctrl),
            SRT_CTRL_NAK | SRT_CTRL_ACKACK => Ok(()),
            _ => Ok(()),
        }
    }

    fn handle_dropreq(&mut self, ctrl: &SrtControlPacket) -> Result<()> {
        if ctrl.cif.len() < 8 {
            return Err(IngestError::SrtMalformedPacket {
                reason: "SRT DROPREQ CIF shorter than 8 bytes",
            });
        }
        let first_seq =
            u32::from_be_bytes([ctrl.cif[0], ctrl.cif[1], ctrl.cif[2], ctrl.cif[3]]) & SEQ_MASK;
        let last_seq =
            u32::from_be_bytes([ctrl.cif[4], ctrl.cif[5], ctrl.cif[6], ctrl.cif[7]]) & SEQ_MASK;
        let advance_to = (last_seq + 1) & SEQ_MASK;

        if seq_distance(self.next_expected_seq, advance_to) > 0 {
            let skipped = seq_distance(self.next_expected_seq, advance_to) as u64;
            let mut s = first_seq;
            let span = seq_distance(first_seq, last_seq).max(0) as usize;
            for _ in 0..=span.min(MAX_REORDER_PACKETS) {
                self.loss_list.remove(&s);
                self.reorder_buf.remove(&s);
                s = (s + 1) & SEQ_MASK;
            }
            self.next_expected_seq = advance_to;
            self.dropped_too_late = self.dropped_too_late.saturating_add(skipped);
            self.loss_list
                .retain(|&seq| seq_distance(self.next_expected_seq, seq) >= 0);

            // Drain any contiguous buffered packets now unblocked (when TSBPD is off).
            if self.tsbpd_latency_us.is_none() {
                while let Some(buffered) = self.reorder_buf.remove(&self.next_expected_seq) {
                    self.deliver_payload(&buffered.payload)?;
                    self.next_expected_seq = (self.next_expected_seq + 1) & SEQ_MASK;
                }
            }
            self.send_ack(ctrl.timestamp);
        }
        Ok(())
    }

    fn handle_handshake(&mut self, ctrl: &SrtControlPacket) -> Result<()> {
        let hs = SrtHandshake::parse(&ctrl.cif)?;

        match hs.handshake_type {
            SRT_HANDSHAKE_TYPE_INDUCTION => {
                if hs.version != 4 && hs.version != 5 {
                    return Err(IngestError::SrtUnsupportedVersion {
                        version: hs.version,
                    });
                }
                self.peer_socket_id = Some(hs.srt_socket_id);
                // Mix peer socket ID into cookie deterministically for validation.
                self.syn_cookie = hs.srt_socket_id.wrapping_mul(0x9E37_79B1) ^ 0xA5A5_5A5A;

                let resp_hs = SrtHandshake {
                    version: 5,
                    encryption_field: 0,
                    extension_field: SRT_MAGIC,
                    initial_packet_seq_num: hs.initial_packet_seq_num,
                    max_transmission_unit: hs.max_transmission_unit.clamp(576, 1500),
                    max_flow_window_size: hs.max_flow_window_size.max(256),
                    handshake_type: SRT_HANDSHAKE_TYPE_INDUCTION,
                    srt_socket_id: self.local_socket_id,
                    syn_cookie: self.syn_cookie,
                    peer_ip: hs.peer_ip,
                    extensions: Vec::new(),
                };

                let pkt = SrtPacket::Control(SrtControlPacket {
                    control_type: SRT_CTRL_HANDSHAKE,
                    subtype: 0,
                    type_specific_info: 0,
                    timestamp: ctrl.timestamp,
                    dest_socket_id: hs.srt_socket_id,
                    cif: resp_hs.serialize(),
                });
                self.transmit_queue.push_back(pkt.serialize());
                self.state = SrtState::InductionSent;
                Ok(())
            }
            SRT_HANDSHAKE_TYPE_CONCLUSION => {
                if hs.version != 5 {
                    return Err(IngestError::SrtUnsupportedVersion {
                        version: hs.version,
                    });
                }
                if self.state != SrtState::InductionSent {
                    return Err(IngestError::SrtHandshakeRejected {
                        reason: "Conclusion received before Induction",
                    });
                }
                if hs.syn_cookie != self.syn_cookie {
                    return Err(IngestError::SrtHandshakeRejected {
                        reason: "SYN cookie mismatch in Conclusion handshake",
                    });
                }

                self.peer_socket_id = Some(hs.srt_socket_id);
                self.next_expected_seq = hs.initial_packet_seq_num & SEQ_MASK;
                self.highest_received_seq = None;
                self.loss_list.clear();

                // Extract SRT_CMD_SID and SRT_CMD_KMREQ extensions if provided by the caller.
                let mut kmrsp_data: Option<Bytes> = None;
                let mut enc_field_resp: u16 = 0;

                for ext in &hs.extensions {
                    match ext.ext_type {
                        SRT_CMD_SID => {
                            let sid = decode_srt_stream_id(&ext.data)?;
                            let (app, stream_key) = parse_stream_id_resource(&sid);
                            self.stream_id = Some(sid);
                            self.events
                                .push_back(IngestEvent::StreamPublished { app, stream_key });
                        }
                        SRT_CMD_KMREQ => {
                            let Some(pass) = self.passphrase.as_deref() else {
                                return Err(IngestError::SrtHandshakeRejected {
                                    reason: "peer sent KMREQ but receiver has no passphrase configured",
                                });
                            };
                            let ctx = SrtCipherContext::from_km_message(&ext.data, pass)?;
                            if let Some(expected_len) = self.expected_key_length
                                && ctx.key_length() != expected_len
                            {
                                return Err(IngestError::SrtHandshakeRejected {
                                    reason: "peer KMREQ AES key length does not match configured length",
                                });
                            }
                            enc_field_resp = ctx.key_length().handshake_field();
                            kmrsp_data = Some(ext.data.clone());
                            self.cipher = Some(ctx);
                        }
                        _ => {}
                    }
                }

                if self.passphrase.is_some() && self.cipher.is_none() {
                    return Err(IngestError::SrtHandshakeRejected {
                        reason: "receiver requires encryption but peer omitted KMREQ",
                    });
                }

                // Build HSRSP extension (12 bytes = 3 words): version, flags, recv/send latency.
                let latency_ms = self
                    .tsbpd_latency_us
                    .map_or(120u16, |us| (us / 1_000).min(u64::from(u16::MAX)) as u16);
                let mut hsrsp = BytesMut::with_capacity(12);
                hsrsp.put_u32(SRT_LOCAL_VERSION);
                hsrsp.put_u32(SRT_LOCAL_FLAGS);
                hsrsp.put_u16(latency_ms);
                hsrsp.put_u16(latency_ms);

                let mut resp_exts = vec![SrtHandshakeExtension {
                    ext_type: SRT_CMD_HSRSP,
                    data: hsrsp.freeze(),
                }];
                let mut ext_field = 0x0001u16; // HSRSP present
                if let Some(kmrsp) = kmrsp_data {
                    resp_exts.push(SrtHandshakeExtension {
                        ext_type: SRT_CMD_KMRSP,
                        data: kmrsp,
                    });
                    ext_field |= 0x0002; // KMRSP present
                }

                let resp_hs = SrtHandshake {
                    version: 5,
                    encryption_field: enc_field_resp,
                    extension_field: ext_field,
                    initial_packet_seq_num: hs.initial_packet_seq_num,
                    max_transmission_unit: hs.max_transmission_unit.clamp(576, 1500),
                    max_flow_window_size: hs.max_flow_window_size.max(256),
                    handshake_type: SRT_HANDSHAKE_TYPE_CONCLUSION,
                    srt_socket_id: self.local_socket_id,
                    syn_cookie: self.syn_cookie,
                    peer_ip: hs.peer_ip,
                    extensions: resp_exts,
                };

                let pkt = SrtPacket::Control(SrtControlPacket {
                    control_type: SRT_CTRL_HANDSHAKE,
                    subtype: 0,
                    type_specific_info: 0,
                    timestamp: ctrl.timestamp,
                    dest_socket_id: hs.srt_socket_id,
                    cif: resp_hs.serialize(),
                });
                self.transmit_queue.push_back(pkt.serialize());
                self.state = SrtState::Connected;
                Ok(())
            }
            _ => Err(IngestError::SrtHandshakeRejected {
                reason: "unsupported SRT handshake type",
            }),
        }
    }

    fn handle_data(&mut self, data: SrtDataPacket, now_us: u64) -> Result<()> {
        if self.state != SrtState::Connected {
            return Err(IngestError::InvalidState {
                expected: "Connected",
                actual: match self.state {
                    SrtState::Listening => "Listening",
                    SrtState::InductionSent => "InductionSent",
                    SrtState::Connected => "Connected",
                    SrtState::Closed => "Closed",
                },
            });
        }

        let seq = data.sequence_number & SEQ_MASK;
        let payload = if data.encryption != 0 {
            let Some(ref cipher) = self.cipher else {
                return Err(IngestError::SrtCrypto {
                    reason: "received encrypted SRT data packet without negotiated key",
                });
            };
            let mut plain = data.payload.to_vec();
            cipher.apply_ctr(seq, &mut plain);
            Bytes::from(plain)
        } else if self.cipher.is_some() {
            return Err(IngestError::SrtCrypto {
                reason: "received plaintext SRT data packet on encrypted session",
            });
        } else {
            data.payload
        };

        if self.tsbpd_base_local_us.is_none() {
            self.tsbpd_base_local_us = Some(now_us);
            self.tsbpd_base_pkt_ts = Some(data.timestamp);
        }

        // Update loss_list for newly observed sequence gaps.
        self.loss_list.remove(&seq);
        let mut newly_lost = Vec::new();
        let gap_start = match self.highest_received_seq {
            Some(prev_high) if seq_distance(prev_high, seq) > 1 => Some((prev_high + 1) & SEQ_MASK),
            None if seq_distance(self.next_expected_seq, seq) > 0 => Some(self.next_expected_seq),
            _ => None,
        };
        if let Some(mut s) = gap_start {
            let gap_len = seq_distance(s, seq).clamp(0, MAX_REORDER_PACKETS as i32) as usize;
            for _ in 0..gap_len {
                if self.loss_list.insert(s) {
                    newly_lost.push(s);
                }
                s = (s + 1) & SEQ_MASK;
            }
        }
        if self
            .highest_received_seq
            .is_none_or(|prev| seq_distance(prev, seq) > 0)
        {
            self.highest_received_seq = Some(seq);
        }

        if self.nak_on_gap && !newly_lost.is_empty() {
            self.enqueue_nak_for(&newly_lost, data.timestamp);
        }

        let dist = seq_distance(self.next_expected_seq, seq);

        if self.tsbpd_latency_us.is_some() {
            // Buffer into TSBPD playout queue and drain any packets whose playout time arrived.
            if dist >= 0
                && (dist as usize) <= MAX_REORDER_PACKETS
                && self.reorder_buf.len() < MAX_REORDER_PACKETS
            {
                self.reorder_buf.entry(seq).or_insert(BufferedRecvPacket {
                    timestamp: data.timestamp,
                    payload,
                });
            }
            self.drain_tsbpd_ready(now_us)?;
            if dist == 0 {
                self.send_ack(data.timestamp);
            }
            return Ok(());
        }

        if dist == 0 {
            self.deliver_payload(&payload)?;
            self.next_expected_seq = (self.next_expected_seq + 1) & SEQ_MASK;

            // Drain any contiguous out-of-order packets now unblocked.
            while let Some(buffered) = self.reorder_buf.remove(&self.next_expected_seq) {
                self.deliver_payload(&buffered.payload)?;
                self.next_expected_seq = (self.next_expected_seq + 1) & SEQ_MASK;
            }

            self.send_ack(data.timestamp);
        } else if dist > 0
            && (dist as usize) <= MAX_REORDER_PACKETS
            && self.reorder_buf.len() < MAX_REORDER_PACKETS
        {
            self.reorder_buf.entry(seq).or_insert(BufferedRecvPacket {
                timestamp: data.timestamp,
                payload,
            });
        }
        // Duplicate or already-delivered sequence numbers (dist < 0) are ignored.

        Ok(())
    }

    fn drain_tsbpd_ready(&mut self, now_us: u64) -> Result<()> {
        let (Some(latency_us), Some(base_local), Some(base_pkt_ts)) = (
            self.tsbpd_latency_us,
            self.tsbpd_base_local_us,
            self.tsbpd_base_pkt_ts,
        ) else {
            return Ok(());
        };

        loop {
            if let Some(pkt) = self.reorder_buf.get(&self.next_expected_seq) {
                let pkt_rel_us = u64::from(pkt.timestamp.wrapping_sub(base_pkt_ts));
                let playout_us = base_local
                    .saturating_add(pkt_rel_us)
                    .saturating_add(latency_us);
                if now_us >= playout_us {
                    let pkt = self.reorder_buf.remove(&self.next_expected_seq).unwrap();
                    self.deliver_payload(&pkt.payload)?;
                    self.next_expected_seq = (self.next_expected_seq + 1) & SEQ_MASK;
                    continue;
                }
                break;
            }

            // Missing `next_expected_seq`: check if the earliest buffered future packet is already
            // past its TSBPD playout deadline — if so, drop the missing gap (TLPKTDROP)!
            let next_future = self
                .reorder_buf
                .iter()
                .filter(|&(&seq, _)| seq_distance(self.next_expected_seq, seq) > 0)
                .min_by_key(|&(&seq, _)| seq_distance(self.next_expected_seq, seq))
                .map(|(&seq, pkt)| (seq, pkt.timestamp));

            if let Some((future_seq, future_ts)) = next_future {
                let rel_us = u64::from(future_ts.wrapping_sub(base_pkt_ts));
                let playout_us = base_local.saturating_add(rel_us).saturating_add(latency_us);
                if now_us >= playout_us {
                    let skipped = seq_distance(self.next_expected_seq, future_seq) as u64;
                    let mut s = self.next_expected_seq;
                    for _ in 0..skipped.min(MAX_REORDER_PACKETS as u64) {
                        self.loss_list.remove(&s);
                        s = (s + 1) & SEQ_MASK;
                    }
                    self.dropped_too_late = self.dropped_too_late.saturating_add(skipped);
                    self.next_expected_seq = future_seq;
                    continue;
                }
            }
            break;
        }
        Ok(())
    }

    fn enqueue_nak(&mut self, timestamp: u32) {
        let seqs: Vec<u32> = self.loss_list.iter().copied().collect();
        self.enqueue_nak_for(&seqs, timestamp);
    }

    fn enqueue_nak_for(&mut self, seqs: &[u32], timestamp: u32) {
        let Some(peer_id) = self.peer_socket_id else {
            return;
        };
        if seqs.is_empty() {
            return;
        }
        let nak = SrtPacket::Control(SrtControlPacket {
            control_type: SRT_CTRL_NAK,
            subtype: 0,
            type_specific_info: 0,
            timestamp,
            dest_socket_id: peer_id,
            cif: encode_nak_loss_list(seqs),
        });
        self.transmit_queue.push_back(nak.serialize());
    }

    fn deliver_payload(&mut self, payload: &[u8]) -> Result<()> {
        self.mpegts.feed(payload)?;
        self.drain_mpegts_events();
        Ok(())
    }

    fn drain_mpegts_events(&mut self) {
        while let Some(ev) = self.mpegts.poll_event() {
            self.events.push_back(ev);
        }
    }

    fn send_ack(&mut self, timestamp: u32) {
        let Some(peer_id) = self.peer_socket_id else {
            return;
        };
        let ack_num = self.ack_seq_num;
        self.ack_seq_num = self.ack_seq_num.wrapping_add(1).max(1);

        // Full ACK CIF: last ACK packet sequence number (next expected seq).
        let mut cif = BytesMut::with_capacity(4);
        cif.put_u32(self.next_expected_seq);

        let ack = SrtPacket::Control(SrtControlPacket {
            control_type: SRT_CTRL_ACK,
            subtype: 0,
            type_specific_info: ack_num,
            timestamp,
            dest_socket_id: peer_id,
            cif: cif.freeze(),
        });
        self.transmit_queue.push_back(ack.serialize());
    }
}

/// Signed modular distance `target - base` in 31-bit SRT sequence number space.
pub(crate) fn seq_distance(base: u32, target: u32) -> i32 {
    let diff = target.wrapping_sub(base) & SEQ_MASK;
    if diff & 0x4000_0000 != 0 {
        (diff | 0x8000_0000) as i32
    } else {
        diff as i32
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::IngestCodec;
    use crate::mpegts::STREAM_TYPE_H264;
    use crate::mpegts::test_helpers::{build_pat_packet, build_pes_ts_packets, build_pmt_packet};

    #[test]
    fn srt_stream_id_encode_decode_roundtrip() {
        let sid = "#!::r=live/camera_01,m=publish";
        let wire = encode_srt_stream_id(sid);
        assert_eq!(wire.len() % 4, 0);
        assert_eq!(decode_srt_stream_id(&wire).unwrap(), sid);
        assert_eq!(
            parse_stream_id_resource(sid),
            ("live".to_string(), "camera_01".to_string())
        );
    }

    #[test]
    fn full_srt_handshake_ordered_mpegts_h264_to_rtp_exact_90khz_pts() {
        let mut ingest = SrtIngest::new();
        assert_eq!(ingest.state(), SrtState::Listening);

        let caller_socket_id = 0x1122_3344;
        let initial_seq = 1000u32;

        // 1. Caller sends Induction handshake (version 4).
        let induction = SrtPacket::Control(SrtControlPacket {
            control_type: SRT_CTRL_HANDSHAKE,
            subtype: 0,
            type_specific_info: 0,
            timestamp: 100,
            dest_socket_id: 0,
            cif: SrtHandshake {
                version: 4,
                encryption_field: 0,
                extension_field: 0x0002,
                initial_packet_seq_num: initial_seq,
                max_transmission_unit: 1500,
                max_flow_window_size: 8192,
                handshake_type: SRT_HANDSHAKE_TYPE_INDUCTION,
                srt_socket_id: caller_socket_id,
                syn_cookie: 0,
                peer_ip: [0; 16],
                extensions: Vec::new(),
            }
            .serialize(),
        });
        ingest.feed_datagram(&induction.serialize()).unwrap();
        assert_eq!(ingest.state(), SrtState::InductionSent);

        // Parse listener's Induction response to extract SYN cookie & listener socket ID.
        let ind_resp_bytes = ingest.poll_transmit().unwrap();
        let SrtPacket::Control(ind_ctrl) = SrtPacket::parse(&ind_resp_bytes).unwrap() else {
            panic!("expected Control packet");
        };
        assert_eq!(ind_ctrl.dest_socket_id, caller_socket_id);
        let ind_hs = SrtHandshake::parse(&ind_ctrl.cif).unwrap();
        assert_eq!(ind_hs.version, 5);
        assert_eq!(ind_hs.extension_field, SRT_MAGIC);
        let cookie = ind_hs.syn_cookie;
        let listener_socket_id = ind_hs.srt_socket_id;

        // 2. Caller sends Conclusion handshake (version 5) carrying SRT_CMD_SID.
        let sid = "#!::r=broadcast/studio1,m=publish";
        let conclusion = SrtPacket::Control(SrtControlPacket {
            control_type: SRT_CTRL_HANDSHAKE,
            subtype: 0,
            type_specific_info: 0,
            timestamp: 200,
            dest_socket_id: listener_socket_id,
            cif: SrtHandshake {
                version: 5,
                encryption_field: 0,
                extension_field: 0x0005, // HSREQ + CONFIG/SID
                initial_packet_seq_num: initial_seq,
                max_transmission_unit: 1500,
                max_flow_window_size: 8192,
                handshake_type: SRT_HANDSHAKE_TYPE_CONCLUSION,
                srt_socket_id: caller_socket_id,
                syn_cookie: cookie,
                peer_ip: [0; 16],
                extensions: vec![SrtHandshakeExtension {
                    ext_type: SRT_CMD_SID,
                    data: encode_srt_stream_id(sid),
                }],
            }
            .serialize(),
        });
        ingest.feed_datagram(&conclusion.serialize()).unwrap();
        assert_eq!(ingest.state(), SrtState::Connected);
        assert_eq!(ingest.stream_id(), Some(sid));

        // Verify Conclusion response carries SRT_CMD_HSRSP.
        let conc_resp_bytes = ingest.poll_transmit().unwrap();
        let SrtPacket::Control(conc_ctrl) = SrtPacket::parse(&conc_resp_bytes).unwrap() else {
            panic!("expected Control packet");
        };
        let conc_hs = SrtHandshake::parse(&conc_ctrl.cif).unwrap();
        assert_eq!(conc_hs.handshake_type, SRT_HANDSHAKE_TYPE_CONCLUSION);
        assert!(
            conc_hs
                .extensions
                .iter()
                .any(|e| e.ext_type == SRT_CMD_HSRSP)
        );

        assert_eq!(
            ingest.poll_event(),
            Some(IngestEvent::StreamPublished {
                app: "broadcast".into(),
                stream_key: "studio1".into(),
            })
        );

        // 3. Build MPEG-TS PAT + PMT (H.264) + PES H.264 IDR at exact 90 kHz PTS = 450_000.
        let pmt_pid = 0x0100;
        let video_pid = 0x0101;
        let mut ts_part1 = Vec::new();
        ts_part1.extend_from_slice(&build_pat_packet(pmt_pid));
        ts_part1.extend_from_slice(&build_pmt_packet(
            pmt_pid,
            &[(STREAM_TYPE_H264, video_pid, &[])],
        ));

        let annex_b = [
            0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xC0, 0x1F, // SPS
            0x00, 0x00, 0x00, 0x01, 0x68, 0xCE, 0x3C, 0x80, // PPS
            0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21, 0x99, // IDR
        ];
        let ts_part2 = build_pes_ts_packets(video_pid, 0xE0, 450_000, None, &annex_b);

        let pkt_seq_0 = SrtPacket::Data(SrtDataPacket {
            sequence_number: initial_seq,
            position: 0b11,
            order: true,
            encryption: 0,
            retransmitted: false,
            message_number: 1,
            timestamp: 300,
            dest_socket_id: listener_socket_id,
            payload: Bytes::from(ts_part1),
        });
        let pkt_seq_1 = SrtPacket::Data(SrtDataPacket {
            sequence_number: initial_seq + 1,
            position: 0b11,
            order: true,
            encryption: 0,
            retransmitted: false,
            message_number: 2,
            timestamp: 400,
            dest_socket_id: listener_socket_id,
            payload: Bytes::from(ts_part2),
        });

        // Deliver packet seq+1 BEFORE seq to verify in-order reassembly!
        ingest.feed_datagram(&pkt_seq_1.serialize()).unwrap();
        assert_eq!(ingest.next_expected_seq(), initial_seq);
        ingest.feed_datagram(&pkt_seq_0.serialize()).unwrap();
        assert_eq!(ingest.next_expected_seq(), initial_seq + 2);

        // Verify ACK was generated acknowledging seq + 2.
        let ack_bytes = ingest.poll_transmit().unwrap();
        let SrtPacket::Control(ack_ctrl) = SrtPacket::parse(&ack_bytes).unwrap() else {
            panic!("expected ACK Control packet");
        };
        assert_eq!(ack_ctrl.control_type, SRT_CTRL_ACK);
        assert_eq!(
            u32::from_be_bytes([
                ack_ctrl.cif[0],
                ack_ctrl.cif[1],
                ack_ctrl.cif[2],
                ack_ctrl.cif[3]
            ]),
            initial_seq + 2
        );

        // Verify Keepalive echo.
        let ka = SrtPacket::Control(SrtControlPacket {
            control_type: SRT_CTRL_KEEPALIVE,
            subtype: 0,
            type_specific_info: 0,
            timestamp: 500,
            dest_socket_id: listener_socket_id,
            cif: Bytes::new(),
        });
        ingest.feed_datagram(&ka.serialize()).unwrap();
        let ka_resp = SrtPacket::parse(&ingest.poll_transmit().unwrap()).unwrap();
        assert!(matches!(
            ka_resp,
            SrtPacket::Control(c) if c.control_type == SRT_CTRL_KEEPALIVE
        ));

        // Send Shutdown to flush PES & emit Closed.
        let shutdown = SrtPacket::Control(SrtControlPacket {
            control_type: SRT_CTRL_SHUTDOWN,
            subtype: 0,
            type_specific_info: 0,
            timestamp: 600,
            dest_socket_id: listener_socket_id,
            cif: Bytes::new(),
        });
        ingest.feed_datagram(&shutdown.serialize()).unwrap();
        assert_eq!(ingest.state(), SrtState::Closed);

        let events: Vec<_> = std::iter::from_fn(|| ingest.poll_event()).collect();
        assert!(events.iter().any(|e| matches!(
            e,
            IngestEvent::TrackDiscovered(t) if t.codec == IngestCodec::H264 && t.clock_rate == 90_000
        )));

        let rtp_pkts: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                IngestEvent::RtpPacket {
                    track_id: 0,
                    packet,
                } => Some(packet),
                _ => None,
            })
            .collect();
        assert_eq!(rtp_pkts.len(), 3); // SPS, PPS, IDR
        for p in &rtp_pkts {
            assert_eq!(p.header.timestamp, 450_000);
        }
        assert!(rtp_pkts[2].header.marker);
        assert_eq!(events.last(), Some(&IngestEvent::Closed));
    }

    #[test]
    fn rejects_truncated_srt_datagram_and_bad_cookie() {
        let mut ingest = SrtIngest::new();
        assert!(matches!(
            ingest.feed_datagram(&[0x80, 0x00, 0x00]),
            Err(IngestError::BufferTooShort { .. })
        ));

        // Conclusion without Induction must be rejected.
        let bad_conc = SrtPacket::Control(SrtControlPacket {
            control_type: SRT_CTRL_HANDSHAKE,
            subtype: 0,
            type_specific_info: 0,
            timestamp: 0,
            dest_socket_id: 0,
            cif: SrtHandshake {
                version: 5,
                encryption_field: 0,
                extension_field: 0,
                initial_packet_seq_num: 1,
                max_transmission_unit: 1500,
                max_flow_window_size: 8192,
                handshake_type: SRT_HANDSHAKE_TYPE_CONCLUSION,
                srt_socket_id: 7,
                syn_cookie: 0xDEAD,
                peer_ip: [0; 16],
                extensions: Vec::new(),
            }
            .serialize(),
        });
        assert!(matches!(
            ingest.feed_datagram(&bad_conc.serialize()),
            Err(IngestError::SrtHandshakeRejected { .. })
        ));
    }

    #[test]
    fn handles_31bit_sequence_wraparound_and_ackack() {
        let mut ingest = SrtIngest::new();
        let caller_id = 0x5566_7788;
        let wrap_seq = SEQ_MASK; // 0x7FFF_FFFF -> wraps to 0

        let ind = SrtPacket::Control(SrtControlPacket {
            control_type: SRT_CTRL_HANDSHAKE,
            subtype: 0,
            type_specific_info: 0,
            timestamp: 1,
            dest_socket_id: 0,
            cif: SrtHandshake {
                version: 4,
                encryption_field: 0,
                extension_field: 0x0002,
                initial_packet_seq_num: wrap_seq,
                max_transmission_unit: 1500,
                max_flow_window_size: 8192,
                handshake_type: SRT_HANDSHAKE_TYPE_INDUCTION,
                srt_socket_id: caller_id,
                syn_cookie: 0,
                peer_ip: [0; 16],
                extensions: Vec::new(),
            }
            .serialize(),
        });
        ingest.feed_datagram(&ind.serialize()).unwrap();
        let SrtPacket::Control(ind_resp) =
            SrtPacket::parse(&ingest.poll_transmit().unwrap()).unwrap()
        else {
            panic!("expected control");
        };
        let ind_hs = SrtHandshake::parse(&ind_resp.cif).unwrap();

        let conc = SrtPacket::Control(SrtControlPacket {
            control_type: SRT_CTRL_HANDSHAKE,
            subtype: 0,
            type_specific_info: 0,
            timestamp: 2,
            dest_socket_id: ind_hs.srt_socket_id,
            cif: SrtHandshake {
                version: 5,
                encryption_field: 0,
                extension_field: 0x0001,
                initial_packet_seq_num: wrap_seq,
                max_transmission_unit: 1500,
                max_flow_window_size: 8192,
                handshake_type: SRT_HANDSHAKE_TYPE_CONCLUSION,
                srt_socket_id: caller_id,
                syn_cookie: ind_hs.syn_cookie,
                peer_ip: [0; 16],
                extensions: Vec::new(),
            }
            .serialize(),
        });
        ingest.feed_datagram(&conc.serialize()).unwrap();
        let _ = ingest.poll_transmit();

        // Deliver seq 0 (wrapped) first, then seq 0x7FFF_FFFF.
        let p_wrapped = SrtPacket::Data(SrtDataPacket {
            sequence_number: 0,
            position: 0b11,
            order: true,
            encryption: 0,
            retransmitted: false,
            message_number: 2,
            timestamp: 10,
            dest_socket_id: ind_hs.srt_socket_id,
            payload: Bytes::new(),
        });
        let p_max = SrtPacket::Data(SrtDataPacket {
            sequence_number: wrap_seq,
            position: 0b11,
            order: true,
            encryption: 0,
            retransmitted: false,
            message_number: 1,
            timestamp: 9,
            dest_socket_id: ind_hs.srt_socket_id,
            payload: Bytes::new(),
        });
        ingest.feed_datagram(&p_wrapped.serialize()).unwrap();
        assert_eq!(ingest.next_expected_seq(), wrap_seq);
        ingest.feed_datagram(&p_max.serialize()).unwrap();
        assert_eq!(ingest.next_expected_seq(), 1);
        let _ = ingest.poll_transmit(); // ACK

        // ACK from caller triggers ACKACK echoing type_specific_info.
        let ack = SrtPacket::Control(SrtControlPacket {
            control_type: SRT_CTRL_ACK,
            subtype: 0,
            type_specific_info: 77,
            timestamp: 20,
            dest_socket_id: ind_hs.srt_socket_id,
            cif: Bytes::new(),
        });
        ingest.feed_datagram(&ack.serialize()).unwrap();
        let SrtPacket::Control(ackack) =
            SrtPacket::parse(&ingest.poll_transmit().unwrap()).unwrap()
        else {
            panic!("expected ACKACK");
        };
        assert_eq!(ackack.control_type, SRT_CTRL_ACKACK);
        assert_eq!(ackack.type_specific_info, 77);
    }
}
