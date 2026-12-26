//! Sans-I/O SRT (Secure Reliable Transport) egress sender with MPEG-TS muxing, NAK/ARQ
//! retransmission, AES-128/256-CTR encryption (`KMREQ`/`KMRSP`), and TLPKTDROP (`DROPREQ`).
//!
//! [`SrtSender`] implements the SRT caller handshake (Induction v4 -> Conclusion v5 with
//! `SRT_CMD_HSREQ`, optional `SRT_CMD_KMREQ`, and optional `SRT_CMD_SID`), packetizes video
//! and audio frames through [`MpegTsMuxer`] into `<= 1316`-byte (7 × 188-byte) SRT data
//! packets, retains sent packets in a sequence-numbered ARQ send buffer for NAK retransmission,
//! and drops stale unacknowledged packets via TLPKTDROP (`SRT_CTRL_DROPREQ`) once their TSBPD
//! latency window expires.

use std::collections::{BTreeMap, VecDeque};

use bytes::{BufMut, Bytes, BytesMut};

use crate::IngestCodec;
use crate::error::{IngestError, Result};
use crate::mpegts::{MpegTsMuxer, TS_PACKET_SIZE};
use crate::srt::{
    SEQ_MASK, SRT_CMD_HSREQ, SRT_CMD_KMREQ, SRT_CMD_KMRSP, SRT_CMD_SID, SRT_CTRL_ACK,
    SRT_CTRL_ACKACK, SRT_CTRL_DROPREQ, SRT_CTRL_HANDSHAKE, SRT_CTRL_KEEPALIVE, SRT_CTRL_NAK,
    SRT_CTRL_SHUTDOWN, SRT_HANDSHAKE_TYPE_CONCLUSION, SRT_HANDSHAKE_TYPE_INDUCTION, SRT_MAGIC,
    SrtControlPacket, SrtDataPacket, SrtHandshake, SrtHandshakeExtension, SrtPacket,
    decode_nak_loss_list, encode_srt_stream_id, seq_distance,
};
use crate::srt_crypto::{SRT_KM_SALT_LEN, SrtCipherContext, SrtKeyLength};

/// Maximum MPEG-TS payload bytes per SRT live data packet (7 × 188 = 1316 bytes).
pub const SRT_LIVE_MAX_PAYLOAD_SIZE: usize = 7 * TS_PACKET_SIZE;

/// Local SRT version advertised in `SRT_CMD_HSREQ` (`1.5.0`).
const SRT_SENDER_VERSION: u32 = 0x0001_0500;

/// Local SRT flags advertised in `SRT_CMD_HSREQ` (TSBPD send/recv + TLPKTDROP + periodic NAK + crypt).
const SRT_SENDER_FLAGS: u32 = 0x0000_003F;

/// Lifecycle state of an [`SrtSender`] caller session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SrtSenderState {
    /// Initial state before [`SrtSender::start`] has been called.
    Init,
    /// SRT v4 Induction handshake sent; waiting for Induction response with SYN cookie.
    InductionSent,
    /// SRT v5 Conclusion handshake sent; waiting for Conclusion response.
    ConclusionSent,
    /// Handshake completed; actively sending data packets and handling ACK/NAK/TLPKTDROP.
    Connected,
    /// Session shut down cleanly.
    Closed,
}

impl SrtSenderState {
    const fn name(self) -> &'static str {
        match self {
            Self::Init => "Init",
            Self::InductionSent => "InductionSent",
            Self::ConclusionSent => "ConclusionSent",
            Self::Connected => "Connected",
            Self::Closed => "Closed",
        }
    }
}

/// Configuration for [`SrtSender`].
#[derive(Debug, Clone)]
pub struct SrtSenderConfig {
    /// Optional SRT Stream ID sent in `SRT_CMD_SID` (e.g. `"#!::r=live/cam1,m=publish"`).
    pub stream_id: Option<String>,
    /// Local SRT socket identifier.
    pub local_socket_id: u32,
    /// Initial 31-bit packet sequence number.
    pub initial_seq: u32,
    /// Maximum transmission unit (typically `1500`).
    pub mtu: u32,
    /// TSBPD latency in milliseconds (also controls TLPKTDROP stale-packet timeout).
    pub latency_ms: u16,
    /// Enable Too-Late Packet Drop (`TLPKTDROP`) for stale unacknowledged packets.
    pub tlpktdrop: bool,
    /// Maximum number of unacknowledged packets retained in the ARQ send buffer.
    pub send_buffer_capacity: usize,
    /// Optional passphrase for AES-128/192/256-CTR encryption (`KMREQ`/`KMRSP`).
    pub passphrase: Option<String>,
    /// AES key size when `passphrase` is configured.
    pub key_length: SrtKeyLength,
    /// Deterministic 16-byte KM salt (caller-supplied for reproducible sans-I/O operation).
    pub km_salt: [u8; SRT_KM_SALT_LEN],
    /// Optional caller-supplied raw Stream Encryption Key (must match `key_length` if set).
    pub km_sek: Option<Vec<u8>>,
    /// Optional video codec for the integrated [`MpegTsMuxer`].
    pub video_codec: Option<IngestCodec>,
    /// Optional audio codec for the integrated [`MpegTsMuxer`].
    pub audio_codec: Option<IngestCodec>,
}

impl Default for SrtSenderConfig {
    fn default() -> Self {
        Self {
            stream_id: None,
            local_socket_id: 0x5352_5410,
            initial_seq: 1,
            mtu: 1500,
            latency_ms: 120,
            tlpktdrop: true,
            send_buffer_capacity: 2048,
            passphrase: None,
            key_length: SrtKeyLength::Aes128,
            km_salt: [
                0xA1, 0xB2, 0xC3, 0xD4, 0xE5, 0xF6, 0x07, 0x18, 0x29, 0x3A, 0x4B, 0x5C, 0x6D, 0x7E,
                0x8F, 0x90,
            ],
            km_sek: None,
            video_codec: Some(IngestCodec::H264),
            audio_codec: Some(IngestCodec::Opus),
        }
    }
}

impl SrtSenderConfig {
    /// Creates a new [`SrtSenderConfig`] with default H.264 + Opus MPEG-TS muxing and 120 ms latency.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the SRT Stream ID (`SRT_CMD_SID`).
    #[must_use]
    pub fn with_stream_id(mut self, sid: impl Into<String>) -> Self {
        self.stream_id = Some(sid.into());
        self
    }

    /// Sets the TSBPD latency in milliseconds (and TLPKTDROP window).
    #[must_use]
    pub fn with_latency_ms(mut self, latency_ms: u16) -> Self {
        self.latency_ms = latency_ms;
        self
    }

    /// Configures AES-128/192/256-CTR encryption with `passphrase` and `key_length`.
    #[must_use]
    pub fn with_encryption(
        mut self,
        passphrase: impl Into<String>,
        key_length: SrtKeyLength,
    ) -> Self {
        self.passphrase = Some(passphrase.into());
        self.key_length = key_length;
        self
    }

    /// Configures custom deterministic KM salt and SEK material.
    #[must_use]
    pub fn with_km_material(mut self, salt: [u8; SRT_KM_SALT_LEN], sek: Vec<u8>) -> Self {
        self.km_salt = salt;
        self.km_sek = Some(sek);
        self
    }

    /// Configures video and audio codecs for the internal [`MpegTsMuxer`].
    #[must_use]
    pub fn with_codecs(mut self, video: Option<IngestCodec>, audio: Option<IngestCodec>) -> Self {
        self.video_codec = video;
        self.audio_codec = audio;
        self
    }
}

#[derive(Debug, Clone)]
struct SentPacketEntry {
    sent_us: u64,
    packet: SrtDataPacket,
}

#[derive(Debug)]
enum SenderCryptoMode {
    Plaintext,
    Encrypted(Box<SrtCipherContext>),
}

#[derive(Debug)]
struct SrtSenderConnected {
    peer_socket_id: u32,
    next_seq: u32,
    next_msg_num: u32,
    last_acked_seq: u32,
    crypto: SenderCryptoMode,
    send_buf: BTreeMap<u32, SentPacketEntry>,
}

#[derive(Debug)]
enum SrtSenderPhase {
    Init {
        initial_seq: u32,
        crypto: SenderCryptoMode,
    },
    InductionSent {
        initial_seq: u32,
        crypto: SenderCryptoMode,
    },
    ConclusionSent {
        peer_socket_id: u32,
        initial_seq: u32,
        crypto: SenderCryptoMode,
    },
    Connected(Box<SrtSenderConnected>),
    Closed,
}

impl SrtSenderPhase {
    const fn state(&self) -> SrtSenderState {
        match self {
            Self::Init { .. } => SrtSenderState::Init,
            Self::InductionSent { .. } => SrtSenderState::InductionSent,
            Self::ConclusionSent { .. } => SrtSenderState::ConclusionSent,
            Self::Connected(_) => SrtSenderState::Connected,
            Self::Closed => SrtSenderState::Closed,
        }
    }
}

/// Sans-I/O SRT egress sender with MPEG-TS muxing, ARQ NAK retransmission, AES-CTR encryption,
/// and TLPKTDROP.
#[derive(Debug)]
pub struct SrtSender {
    config: SrtSenderConfig,
    phase: SrtSenderPhase,
    muxer: Option<MpegTsMuxer>,
    transmit_queue: VecDeque<Bytes>,
    retransmitted_packets: u64,
    dropped_too_late_packets: u64,
}

impl SrtSender {
    /// Creates a new [`SrtSender`] from `config`.
    ///
    /// # Errors
    ///
    /// Returns an error if encryption passphrase/SEK parameters or MPEG-TS codec selection are invalid.
    pub fn new(config: SrtSenderConfig) -> Result<Self> {
        let crypto = if let Some(ref pass) = config.passphrase {
            // Validate passphrase length early via KEK derivation.
            let _ = crate::srt_crypto::derive_srt_kek(pass, &config.km_salt, config.key_length)?;
            let sek = match &config.km_sek {
                Some(k) => {
                    if k.len() != config.key_length.byte_len() {
                        return Err(IngestError::SrtCrypto {
                            reason: "configured km_sek length does not match key_length",
                        });
                    }
                    k.clone()
                }
                None => derive_deterministic_sek(
                    &config.km_salt,
                    config.local_socket_id,
                    config.key_length,
                ),
            };
            SenderCryptoMode::Encrypted(Box::new(SrtCipherContext::new(1, config.km_salt, &sek)?))
        } else {
            SenderCryptoMode::Plaintext
        };

        let muxer = if config.video_codec.is_some() || config.audio_codec.is_some() {
            Some(MpegTsMuxer::new(config.video_codec, config.audio_codec)?)
        } else {
            None
        };

        let initial_seq = config.initial_seq & SEQ_MASK;
        Ok(Self {
            config,
            phase: SrtSenderPhase::Init {
                initial_seq,
                crypto,
            },
            muxer,
            transmit_queue: VecDeque::new(),
            retransmitted_packets: 0,
            dropped_too_late_packets: 0,
        })
    }

    /// Returns the current [`SrtSenderState`].
    #[must_use]
    pub const fn state(&self) -> SrtSenderState {
        self.phase.state()
    }

    /// Returns the number of packets currently buffered awaiting ACK (or TLPKTDROP).
    #[must_use]
    pub fn buffered_packet_count(&self) -> usize {
        match &self.phase {
            SrtSenderPhase::Connected(c) => c.send_buf.len(),
            _ => 0,
        }
    }

    /// Returns total retransmitted data packets triggered by peer `SRT_CTRL_NAK` messages.
    #[must_use]
    pub const fn retransmitted_packets(&self) -> u64 {
        self.retransmitted_packets
    }

    /// Returns total stale packets dropped from the send buffer by TLPKTDROP.
    #[must_use]
    pub const fn dropped_too_late_packets(&self) -> u64 {
        self.dropped_too_late_packets
    }

    /// Initiates the SRT caller handshake by queueing an SRT v4 Induction handshake packet.
    pub fn start(&mut self, now_us: u64) -> Result<()> {
        if !matches!(self.phase, SrtSenderPhase::Init { .. }) {
            return Err(IngestError::InvalidState {
                expected: "Init",
                actual: self.state().name(),
            });
        }
        let SrtSenderPhase::Init {
            initial_seq,
            crypto,
        } = std::mem::replace(&mut self.phase, SrtSenderPhase::Closed)
        else {
            unreachable!("checked above");
        };

        let ind = SrtPacket::Control(SrtControlPacket {
            control_type: SRT_CTRL_HANDSHAKE,
            subtype: 0,
            type_specific_info: 0,
            timestamp: (now_us & 0xFFFF_FFFF) as u32,
            dest_socket_id: 0,
            cif: SrtHandshake {
                version: 4,
                encryption_field: 0,
                extension_field: 0x0002,
                initial_packet_seq_num: initial_seq,
                max_transmission_unit: self.config.mtu,
                max_flow_window_size: 8192,
                handshake_type: SRT_HANDSHAKE_TYPE_INDUCTION,
                srt_socket_id: self.config.local_socket_id,
                syn_cookie: 0,
                peer_ip: [0; 16],
                extensions: Vec::new(),
            }
            .serialize(),
        });
        self.transmit_queue.push_back(ind.serialize());
        self.phase = SrtSenderPhase::InductionSent {
            initial_seq,
            crypto,
        };
        Ok(())
    }

    /// Feeds an incoming UDP datagram from the SRT listener/receiver at `now_us` (microseconds).
    pub fn feed_datagram(&mut self, datagram: &[u8], now_us: u64) -> Result<()> {
        if matches!(self.phase, SrtSenderPhase::Closed) {
            return Ok(());
        }
        let packet = SrtPacket::parse(datagram)?;
        match packet {
            SrtPacket::Control(ctrl) => self.handle_control(ctrl, now_us),
            SrtPacket::Data(_) => Ok(()),
        }
    }

    /// Sends raw payload bytes (typically MPEG-TS packets), chunking into `<= 1316`-byte
    /// SRT data packets, encrypting with AES-CTR if enabled, and buffering for ARQ/NAK.
    ///
    /// Returns the assigned 31-bit SRT sequence numbers.
    pub fn send_raw_payload(&mut self, payload: &[u8], now_us: u64) -> Result<Vec<u32>> {
        let SrtSenderPhase::Connected(ref mut conn) = self.phase else {
            return Err(IngestError::InvalidState {
                expected: "Connected",
                actual: self.state().name(),
            });
        };
        let peer_id = conn.peer_socket_id;

        let mut seqs = Vec::new();
        let ts32 = (now_us & 0xFFFF_FFFF) as u32;
        for chunk in payload.chunks(SRT_LIVE_MAX_PAYLOAD_SIZE) {
            let seq = conn.next_seq;
            conn.next_seq = (conn.next_seq + 1) & SEQ_MASK;
            let msg_num = conn.next_msg_num;
            conn.next_msg_num = (conn.next_msg_num.wrapping_add(1) & 0x03FF_FFFF).max(1);

            let (enc_flag, wire_payload) = match &conn.crypto {
                SenderCryptoMode::Encrypted(cipher) => {
                    let mut encrypted = chunk.to_vec();
                    cipher.apply_ctr(seq, &mut encrypted);
                    (cipher.key_flag(), Bytes::from(encrypted))
                }
                SenderCryptoMode::Plaintext => (0u8, Bytes::copy_from_slice(chunk)),
            };

            let data_pkt = SrtDataPacket {
                sequence_number: seq,
                position: 0b11, // solo live packet
                order: true,
                encryption: enc_flag,
                retransmitted: false,
                message_number: msg_num,
                timestamp: ts32,
                dest_socket_id: peer_id,
                payload: wire_payload,
            };

            let wire = SrtPacket::Data(data_pkt.clone()).serialize();
            self.transmit_queue.push_back(wire);

            // Evict oldest buffered entry if send buffer reaches capacity.
            while conn.send_buf.len() >= self.config.send_buffer_capacity {
                if let Some((&oldest_seq, _)) = conn.send_buf.iter().next() {
                    conn.send_buf.remove(&oldest_seq);
                } else {
                    break;
                }
            }
            conn.send_buf.insert(
                seq,
                SentPacketEntry {
                    sent_us: now_us,
                    packet: data_pkt,
                },
            );
            seqs.push(seq);
        }

        Ok(seqs)
    }

    /// Muxes a video frame (Annex-B H.264/H.265) into MPEG-TS and sends it as SRT data packets.
    pub fn send_video(
        &mut self,
        pts_90k: u64,
        dts_90k: Option<u64>,
        is_keyframe: bool,
        annex_b: &[u8],
        now_us: u64,
    ) -> Result<Vec<u32>> {
        let Some(ref mut muxer) = self.muxer else {
            return Err(IngestError::MpegTsMalformedPacket {
                reason: "SrtSender has no MPEG-TS muxer configured",
            });
        };
        let ts = muxer.write_video(pts_90k, dts_90k, is_keyframe, annex_b)?;
        self.send_raw_payload(&ts, now_us)
    }

    /// Muxes an audio frame (Opus or AAC) into MPEG-TS and sends it as SRT data packets.
    pub fn send_audio(&mut self, pts_90k: u64, payload: &[u8], now_us: u64) -> Result<Vec<u32>> {
        let Some(ref mut muxer) = self.muxer else {
            return Err(IngestError::MpegTsMalformedPacket {
                reason: "SrtSender has no MPEG-TS muxer configured",
            });
        };
        let ts = muxer.write_audio(pts_90k, payload)?;
        self.send_raw_payload(&ts, now_us)
    }

    /// Advances deterministic sender timers at `now_us` (microseconds), enforcing TLPKTDROP:
    /// drops any unacknowledged packets older than `latency_ms` and emits an `SRT_CTRL_DROPREQ`
    /// informing the receiver to skip those lost sequence numbers.
    ///
    /// Returns the number of packets dropped on this tick.
    pub fn handle_timeout(&mut self, now_us: u64) -> u64 {
        if !self.config.tlpktdrop {
            return 0;
        }
        let SrtSenderPhase::Connected(ref mut conn) = self.phase else {
            return 0;
        };
        let ttl_us = u64::from(self.config.latency_ms) * 1_000;
        let stale: Vec<u32> = conn
            .send_buf
            .iter()
            .filter(|(_, entry)| now_us.saturating_sub(entry.sent_us) > ttl_us)
            .map(|(&seq, _)| seq)
            .collect();

        if stale.is_empty() {
            return 0;
        }

        let first_seq = stale[0];
        let last_seq = *stale.last().unwrap_or(&first_seq);
        let msg_num = conn
            .send_buf
            .get(&first_seq)
            .map_or(0, |e| e.packet.message_number);
        for &seq in &stale {
            conn.send_buf.remove(&seq);
        }

        let dropped = stale.len() as u64;
        self.dropped_too_late_packets = self.dropped_too_late_packets.saturating_add(dropped);

        let mut cif = BytesMut::with_capacity(8);
        cif.put_u32(first_seq & SEQ_MASK);
        cif.put_u32(last_seq & SEQ_MASK);
        let drop_req = SrtPacket::Control(SrtControlPacket {
            control_type: SRT_CTRL_DROPREQ,
            subtype: 0,
            type_specific_info: msg_num,
            timestamp: (now_us & 0xFFFF_FFFF) as u32,
            dest_socket_id: conn.peer_socket_id,
            cif: cif.freeze(),
        });
        self.transmit_queue.push_back(drop_req.serialize());

        dropped
    }

    /// Queues an `SRT_CTRL_SHUTDOWN` packet and transitions to [`SrtSenderState::Closed`].
    pub fn shutdown(&mut self, now_us: u64) {
        let peer_id = match &self.phase {
            SrtSenderPhase::ConclusionSent { peer_socket_id, .. } => Some(*peer_socket_id),
            SrtSenderPhase::Connected(c) => Some(c.peer_socket_id),
            SrtSenderPhase::Init { .. }
            | SrtSenderPhase::InductionSent { .. }
            | SrtSenderPhase::Closed => None,
        };
        if let Some(peer_id) = peer_id {
            let pkt = SrtPacket::Control(SrtControlPacket {
                control_type: SRT_CTRL_SHUTDOWN,
                subtype: 0,
                type_specific_info: 0,
                timestamp: (now_us & 0xFFFF_FFFF) as u32,
                dest_socket_id: peer_id,
                cif: Bytes::new(),
            });
            self.transmit_queue.push_back(pkt.serialize());
        }
        self.phase = SrtSenderPhase::Closed;
    }

    /// Returns the next outbound SRT UDP datagram ready to transmit.
    pub fn poll_transmit(&mut self) -> Option<Bytes> {
        self.transmit_queue.pop_front()
    }

    fn handle_control(&mut self, ctrl: SrtControlPacket, now_us: u64) -> Result<()> {
        match ctrl.control_type {
            SRT_CTRL_HANDSHAKE => self.handle_handshake(&ctrl, now_us),
            SRT_CTRL_ACK => self.handle_ack(&ctrl, now_us),
            SRT_CTRL_NAK => self.handle_nak(&ctrl),
            SRT_CTRL_SHUTDOWN => {
                self.phase = SrtSenderPhase::Closed;
                Ok(())
            }
            SRT_CTRL_KEEPALIVE | SRT_CTRL_ACKACK | SRT_CTRL_DROPREQ => Ok(()),
            _ => Ok(()),
        }
    }

    fn handle_handshake(&mut self, ctrl: &SrtControlPacket, now_us: u64) -> Result<()> {
        let hs = SrtHandshake::parse(&ctrl.cif)?;
        match &self.phase {
            SrtSenderPhase::InductionSent { .. } => {
                if hs.handshake_type != SRT_HANDSHAKE_TYPE_INDUCTION
                    || hs.extension_field != SRT_MAGIC
                {
                    return Err(IngestError::SrtHandshakeRejected {
                        reason: "invalid Induction response from SRT listener",
                    });
                }

                let SrtSenderPhase::InductionSent {
                    initial_seq,
                    crypto,
                } = std::mem::replace(&mut self.phase, SrtSenderPhase::Closed)
                else {
                    unreachable!("checked above");
                };

                let mut hsreq = BytesMut::with_capacity(12);
                hsreq.put_u32(SRT_SENDER_VERSION);
                hsreq.put_u32(SRT_SENDER_FLAGS);
                hsreq.put_u16(self.config.latency_ms);
                hsreq.put_u16(self.config.latency_ms);

                let mut extensions = vec![SrtHandshakeExtension {
                    ext_type: SRT_CMD_HSREQ,
                    data: hsreq.freeze(),
                }];
                let mut ext_mask = 0x0001u16; // HSREQ
                let mut enc_field = 0u16;

                if let (SenderCryptoMode::Encrypted(cipher), Some(pass)) =
                    (&crypto, &self.config.passphrase)
                {
                    let km = match cipher.build_km_message(pass) {
                        Ok(km) => km,
                        Err(err) => {
                            self.phase = SrtSenderPhase::InductionSent {
                                initial_seq,
                                crypto,
                            };
                            return Err(err);
                        }
                    };
                    extensions.push(SrtHandshakeExtension {
                        ext_type: SRT_CMD_KMREQ,
                        data: km,
                    });
                    ext_mask |= 0x0002; // KMREQ
                    enc_field = cipher.key_length().handshake_field();
                }

                if let Some(ref sid) = self.config.stream_id {
                    extensions.push(SrtHandshakeExtension {
                        ext_type: SRT_CMD_SID,
                        data: encode_srt_stream_id(sid),
                    });
                    ext_mask |= 0x0004; // CONFIG/SID
                }

                let conclusion = SrtPacket::Control(SrtControlPacket {
                    control_type: SRT_CTRL_HANDSHAKE,
                    subtype: 0,
                    type_specific_info: 0,
                    timestamp: (now_us & 0xFFFF_FFFF) as u32,
                    dest_socket_id: hs.srt_socket_id,
                    cif: SrtHandshake {
                        version: 5,
                        encryption_field: enc_field,
                        extension_field: ext_mask,
                        initial_packet_seq_num: initial_seq,
                        max_transmission_unit: self.config.mtu,
                        max_flow_window_size: 8192,
                        handshake_type: SRT_HANDSHAKE_TYPE_CONCLUSION,
                        srt_socket_id: self.config.local_socket_id,
                        syn_cookie: hs.syn_cookie,
                        peer_ip: hs.peer_ip,
                        extensions,
                    }
                    .serialize(),
                });
                self.transmit_queue.push_back(conclusion.serialize());
                self.phase = SrtSenderPhase::ConclusionSent {
                    peer_socket_id: hs.srt_socket_id,
                    initial_seq,
                    crypto,
                };
                Ok(())
            }
            SrtSenderPhase::ConclusionSent { crypto, .. } => {
                if hs.handshake_type != SRT_HANDSHAKE_TYPE_CONCLUSION {
                    return Err(IngestError::SrtHandshakeRejected {
                        reason: "expected Conclusion response from SRT listener",
                    });
                }
                if matches!(crypto, SenderCryptoMode::Encrypted(_))
                    && !hs.extensions.iter().any(|e| e.ext_type == SRT_CMD_KMRSP)
                {
                    return Err(IngestError::SrtHandshakeRejected {
                        reason: "SRT listener did not acknowledge encryption with KMRSP",
                    });
                }
                let SrtSenderPhase::ConclusionSent {
                    initial_seq,
                    crypto,
                    ..
                } = std::mem::replace(&mut self.phase, SrtSenderPhase::Closed)
                else {
                    unreachable!("checked above");
                };
                self.phase = SrtSenderPhase::Connected(Box::new(SrtSenderConnected {
                    peer_socket_id: hs.srt_socket_id,
                    next_seq: initial_seq,
                    next_msg_num: 1,
                    last_acked_seq: initial_seq,
                    crypto,
                    send_buf: BTreeMap::new(),
                }));
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn handle_ack(&mut self, ctrl: &SrtControlPacket, now_us: u64) -> Result<()> {
        let SrtSenderPhase::Connected(ref mut conn) = self.phase else {
            return Ok(());
        };
        if ctrl.cif.len() >= 4 {
            let acked_next_seq =
                u32::from_be_bytes([ctrl.cif[0], ctrl.cif[1], ctrl.cif[2], ctrl.cif[3]]) & SEQ_MASK;
            if seq_distance(conn.last_acked_seq, acked_next_seq) > 0 {
                conn.last_acked_seq = acked_next_seq;
                conn.send_buf
                    .retain(|&seq, _| seq_distance(acked_next_seq, seq) >= 0);
            }
        }
        let ackack = SrtPacket::Control(SrtControlPacket {
            control_type: SRT_CTRL_ACKACK,
            subtype: 0,
            type_specific_info: ctrl.type_specific_info,
            timestamp: (now_us & 0xFFFF_FFFF) as u32,
            dest_socket_id: conn.peer_socket_id,
            cif: Bytes::new(),
        });
        self.transmit_queue.push_back(ackack.serialize());
        Ok(())
    }

    fn handle_nak(&mut self, ctrl: &SrtControlPacket) -> Result<()> {
        let SrtSenderPhase::Connected(ref conn) = self.phase else {
            return Ok(());
        };
        let missing = decode_nak_loss_list(&ctrl.cif)?;
        for seq in missing {
            if let Some(entry) = conn.send_buf.get(&seq) {
                let mut retransmit = entry.packet.clone();
                retransmit.retransmitted = true;
                self.transmit_queue
                    .push_back(SrtPacket::Data(retransmit).serialize());
                self.retransmitted_packets = self.retransmitted_packets.saturating_add(1);
            }
        }
        Ok(())
    }
}

fn derive_deterministic_sek(
    salt: &[u8; SRT_KM_SALT_LEN],
    socket_id: u32,
    key_len: SrtKeyLength,
) -> Vec<u8> {
    let mut sek = vec![0u8; key_len.byte_len()];
    let sid = socket_id.to_be_bytes();
    for (i, b) in sek.iter_mut().enumerate() {
        *b = salt[i % SRT_KM_SALT_LEN]
            ^ sid[i % 4]
            ^ ((i as u8).wrapping_mul(0x5B).wrapping_add(0x3D));
    }
    sek
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::IngestEvent;
    use crate::srt::{SrtIngest, SrtState};

    fn handshake_loopback(sender: &mut SrtSender, receiver: &mut SrtIngest, now_us: u64) {
        sender.start(now_us).unwrap();
        for _ in 0..8 {
            let mut moved = false;
            while let Some(s2r) = sender.poll_transmit() {
                moved = true;
                receiver.feed_datagram_at(&s2r, now_us).unwrap();
            }
            while let Some(r2s) = receiver.poll_transmit() {
                moved = true;
                sender.feed_datagram(&r2s, now_us).unwrap();
            }
            if !moved {
                break;
            }
        }
        assert_eq!(sender.state(), SrtSenderState::Connected);
        assert_eq!(receiver.state(), SrtState::Connected);
    }

    #[test]
    fn srt_sender_receiver_encrypted_aes128_and_aes256_mpegts_loopback() {
        for key_len in [SrtKeyLength::Aes128, SrtKeyLength::Aes256] {
            let pass = "broadcast-live-secret-2026";
            let cfg = SrtSenderConfig::new()
                .with_stream_id("#!::r=live/encrypted,m=publish")
                .with_encryption(pass, key_len)
                .with_codecs(Some(IngestCodec::H264), Some(IngestCodec::Opus));
            let mut sender = SrtSender::new(cfg).unwrap();
            let mut receiver = SrtIngest::new()
                .with_passphrase(pass, Some(key_len))
                .with_nak_on_gap(true);

            handshake_loopback(&mut sender, &mut receiver, 1_000);
            assert!(receiver.is_encrypted());
            assert_eq!(
                receiver.poll_event(),
                Some(IngestEvent::StreamPublished {
                    app: "live".into(),
                    stream_key: "encrypted".into(),
                })
            );

            let annex_b = [
                0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xC0, 0x1F, // SPS
                0x00, 0x00, 0x00, 0x01, 0x68, 0xCE, 0x3C, 0x80, // PPS
                0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21, // IDR
            ];
            sender
                .send_video(360_000, None, true, &annex_b, 2_000)
                .unwrap();
            sender
                .send_audio(90_000, &[0xFC, 0xDE, 0xAD], 2_500)
                .unwrap();

            // Verify wire datagrams are actually encrypted (no plaintext 0x47 sync byte pattern).
            let mut wire_pkts = Vec::new();
            while let Some(d) = sender.poll_transmit() {
                let parsed = SrtPacket::parse(&d).unwrap();
                let SrtPacket::Data(dp) = parsed else {
                    panic!("expected data packet");
                };
                assert_eq!(dp.encryption, 1);
                assert_ne!(dp.payload[0], 0x47, "payload must be encrypted on the wire");
                wire_pkts.push(d);
            }
            for d in wire_pkts {
                receiver.feed_datagram_at(&d, 3_000).unwrap();
            }

            // Deliver ACK back to sender so send buffer clears.
            while let Some(ack) = receiver.poll_transmit() {
                sender.feed_datagram(&ack, 4_000).unwrap();
            }
            assert_eq!(sender.buffered_packet_count(), 0);

            sender.shutdown(5_000);
            while let Some(s) = sender.poll_transmit() {
                receiver.feed_datagram_at(&s, 5_000).unwrap();
            }
            assert_eq!(receiver.state(), SrtState::Closed);

            let events: Vec<_> = std::iter::from_fn(|| receiver.poll_event()).collect();
            let video_pkts = events
                .iter()
                .filter(|e| matches!(e, IngestEvent::RtpPacket { track_id: 0, packet } if packet.header.timestamp == 360_000))
                .count();
            assert_eq!(video_pkts, 3);
            let opus = events.iter().find_map(|e| match e {
                IngestEvent::RtpPacket {
                    track_id: 1,
                    packet,
                } => Some(packet),
                _ => None,
            });
            assert_eq!(opus.unwrap().payload.as_ref(), &[0xFC, 0xDE, 0xAD]);
        }
    }

    #[test]
    fn srt_packet_loss_nak_retransmission_and_tlpktdrop_and_tsbpd() {
        let cfg = SrtSenderConfig::new()
            .with_latency_ms(100)
            .with_codecs(Some(IngestCodec::H264), None);
        let mut sender = SrtSender::new(cfg).unwrap();
        let mut receiver = SrtIngest::new().with_tsbpd_latency_ms(100);

        handshake_loopback(&mut sender, &mut receiver, 0);

        // Send 3 MPEG-TS video frames -> 3 SRT data packets (seq 1, 2, 3).
        let idr1 = [
            0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xC0, 0x1F, 0x00, 0x00, 0x00, 0x01, 0x68, 0xCE,
            0x3C, 0x80, 0x00, 0x00, 0x00, 0x01, 0x65, 0x11, 0x22, 0x33,
        ];
        let p2 = [0x00, 0x00, 0x00, 0x01, 0x41, 0xAA, 0xBB];
        let p3 = [0x00, 0x00, 0x00, 0x01, 0x41, 0xCC, 0xDD];

        let s1 = sender
            .send_video(90_000, None, true, &idr1, 10_000)
            .unwrap();
        let s2 = sender.send_video(93_000, None, false, &p2, 20_000).unwrap();
        let s3 = sender.send_video(96_000, None, false, &p3, 30_000).unwrap();
        assert_eq!(s1, vec![1]);
        assert_eq!(s2, vec![2]);
        assert_eq!(s3, vec![3]);

        let pkt1 = sender.poll_transmit().unwrap();
        let _pkt2_lost = sender.poll_transmit().unwrap(); // Simulate network loss of seq 2!
        let pkt3 = sender.poll_transmit().unwrap();

        // Deliver pkt1 and pkt3 (skipping pkt2) -> receiver records seq 2 in loss_list and emits NAK!
        receiver.feed_datagram_at(&pkt1, 10_000).unwrap();
        receiver.feed_datagram_at(&pkt3, 30_000).unwrap();
        assert_eq!(receiver.loss_list(), vec![2]);

        // TSBPD holds playout until base(10_000) + latency(100_000) = 110_000 us!
        assert!(receiver.poll_event().is_none());

        // Forward receiver's ACK/NAK back to sender -> sender retransmits seq 2 with R=1!
        let mut saw_nak = false;
        while let Some(ctrl) = receiver.poll_transmit() {
            if let SrtPacket::Control(c) = SrtPacket::parse(&ctrl).unwrap()
                && c.control_type == SRT_CTRL_NAK
            {
                saw_nak = true;
            }
            sender.feed_datagram(&ctrl, 40_000).unwrap();
        }
        assert!(saw_nak, "receiver must emit NAK for missing seq 2");
        assert_eq!(sender.retransmitted_packets(), 1);

        // Deliver retransmitted pkt2 to receiver -> loss_list clears!
        while let Some(d) = sender.poll_transmit() {
            if let SrtPacket::Data(dp) = SrtPacket::parse(&d).unwrap() {
                assert_eq!(dp.sequence_number, 2);
                assert!(dp.retransmitted);
            }
            receiver.feed_datagram_at(&d, 50_000).unwrap();
        }
        assert!(receiver.loss_list().is_empty());

        // Advance TSBPD clock past 130_000 us -> all 3 packets play out in exact order!
        receiver.handle_timeout(140_000).unwrap();
        receiver.flush().unwrap();
        let events: Vec<_> = std::iter::from_fn(|| receiver.poll_event()).collect();
        let ts_list: Vec<u32> = events
            .iter()
            .filter_map(|e| match e {
                IngestEvent::RtpPacket { packet, .. } => Some(packet.header.timestamp),
                _ => None,
            })
            .collect();
        assert!(ts_list.contains(&90_000));
        assert!(ts_list.contains(&93_000));
        assert!(ts_list.contains(&96_000));

        // Now test TLPKTDROP: send seq 4 at t=200_000 (lost permanently), then seq 5 at t=210_000.
        let _ = sender
            .send_video(99_000, None, false, &p2, 200_000)
            .unwrap();
        let _ = sender
            .send_video(102_000, None, false, &p3, 210_000)
            .unwrap();
        let _pkt4_lost = sender.poll_transmit().unwrap();
        let pkt5 = sender.poll_transmit().unwrap();
        receiver.feed_datagram_at(&pkt5, 210_000).unwrap();

        // At t=350_000 (> 200_000 + 100_000), sender TLPKTDROP drops stale unacked packets & sends DROPREQ!
        let dropped = sender.handle_timeout(350_000);
        assert!(dropped >= 1);
        assert!(sender.dropped_too_late_packets() >= 1);
        let mut saw_dropreq = false;
        while let Some(d) = sender.poll_transmit() {
            if let SrtPacket::Control(c) = SrtPacket::parse(&d).unwrap()
                && c.control_type == SRT_CTRL_DROPREQ
            {
                saw_dropreq = true;
            }
            receiver.feed_datagram_at(&d, 350_000).unwrap();
        }
        assert!(saw_dropreq, "sender TLPKTDROP must emit SRT_CTRL_DROPREQ");
        assert!(receiver.dropped_too_late_packets() >= 1);
        assert!(receiver.loss_list().is_empty());
    }
}
